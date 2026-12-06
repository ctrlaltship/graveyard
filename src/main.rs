//! Command-line entry point: parse, dispatch, and print. The work is in the library.

use clap::{Parser, Subcommand};
use graveyard::install::Change;
use graveyard::lifecycle::{Binding, Phase};
use graveyard::runtime::Resumed;
use graveyard::sessions::{Agent, Store, default_state_dir};
use graveyard::{
    Error, Result, acpee, enroll, files, hook, install, invalid, native, runtime, runtime_env,
    terminal, ui, watch,
};
use serde_json::json;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    version,
    about = "A Ghostty and Rex sidebar for the coding agents you coordinate. Run it with no arguments."
)]
struct Cli {
    /// Use another state directory.
    #[arg(long, global = true, hide = true)]
    state_dir: Option<PathBuf>,
    /// Preview a sample sidebar. Changes nothing.
    #[arg(long)]
    demo: bool,
    /// Print one frame and exit.
    #[arg(long, hide = true)]
    once: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Install or refresh the agent hooks and the background watcher.
    Setup {
        /// Show what would change and change nothing.
        #[arg(long)]
        dry_run: bool,
        #[arg(long, hide = true)]
        no_launch: bool,
    },
    /// Remove what setup installed. Saved sessions are kept.
    Uninstall {
        #[arg(long, hide = true)]
        no_launch: bool,
    },
    /// List coordinators and whether each can be resumed. Exits 1 if one needs attention.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Resume coordinators that failed or were interrupted.
    Retry {
        /// One session key. Without it, every failed session is retried.
        key: Option<String>,
    },
    /// Check the installation. Exits 1 if something is broken.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    #[command(hide = true)]
    Watch {
        #[arg(long)]
        once: bool,
    },
    #[command(hide = true)]
    Hook {
        #[arg(value_parser = clap::value_parser!(Agent))]
        agent: Agent,
        /// Return capture failures to the caller, for diagnosis.
        #[arg(long, conflicts_with = "quiet")]
        strict: bool,
        /// Report nothing to the agent. Failures go to `status`.
        #[arg(long)]
        quiet: bool,
    },
    #[command(hide = true)]
    PtyHost {
        #[arg(long)]
        id: String,
        #[arg(long)]
        cwd: PathBuf,
        #[arg(long, default_value = "")]
        label: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
    },
    #[command(hide = true)]
    Attach {
        #[arg(long)]
        pty: String,
        #[arg(long)]
        slot: Option<String>,
        #[arg(long)]
        sidebar: Option<uuid::Uuid>,
    },
}

/// One line of `doctor`.
struct Check {
    name: &'static str,
    ok: bool,
    /// A failed check that does not make the installation unusable.
    advisory: bool,
    detail: String,
}

impl Check {
    fn pass(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: true,
            advisory: false,
            detail: detail.into(),
        }
    }

    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: false,
            advisory: false,
            detail: detail.into(),
        }
    }

    fn warn(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: false,
            advisory: true,
            detail: detail.into(),
        }
    }
}

fn watcher_alive(store: &Store) -> bool {
    store
        .health_status()
        .ok()
        .and_then(|health| health.get("watcher.process").cloned())
        .is_some_and(|key| native::alive(&key))
}

fn doctor(store: &Store) -> Vec<Check> {
    let mut checks = vec![
        Check::pass(
            "graveyard",
            format!(
                "{} on {} {}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ),
        ),
        Check::pass("state", store.directory.display().to_string()),
    ];
    checks.push(match terminal::provider_version() {
        Ok(version) => Check::pass("terminal", version),
        Err(error) => Check::fail("terminal", error.to_string()),
    });
    let state = &store.directory;
    let current = runtime_env::home()
        .and_then(|home| install::installation_current(&home, state, &std::env::current_exe()?))
        .unwrap_or(false);
    checks.push(if state.join("setup-pending.json").is_file() {
        Check::fail("setup", "a setup was interrupted. Run graveyard setup.")
    } else if current {
        Check::pass("setup", "installed for this version")
    } else if state.join("install.json").is_file() {
        Check::warn(
            "setup",
            "installed by another version. Run graveyard setup.",
        )
    } else {
        Check::fail("setup", "not installed. Run graveyard, or graveyard setup.")
    });
    checks.push(if watcher_alive(store) {
        Check::pass("watcher", "running")
    } else {
        Check::fail(
            "watcher",
            "not running. Opening graveyard restarts it; graveyard setup repairs it.",
        )
    });
    checks.push(match acpee::find() {
        Some(path) => Check::pass("acpee", path.display().to_string()),
        None if acpee::outdated() => Check::warn(
            "acpee",
            "installed, but older than 0.1.1. Press n in the sidebar to upgrade.",
        ),
        None => Check::warn(
            "acpee",
            "not installed. Press n in the sidebar to install it.",
        ),
    });
    let found: Vec<&str> = Agent::ALL
        .into_iter()
        .filter(|agent| files::find_program(agent.name()).is_some())
        .map(Agent::name)
        .collect();
    checks.push(if found.is_empty() {
        Check::warn(
            "agents",
            "none of claude, codex, agy, opencode, grok is on PATH",
        )
    } else {
        Check::pass("agents", found.join(" "))
    });
    checks
}

fn print_doctor(checks: &[Check], as_json: bool, out: &mut impl Write) -> Result<i32> {
    let broken = checks.iter().any(|check| !check.ok && !check.advisory);
    if as_json {
        let rows: Vec<_> = checks
            .iter()
            .map(|check| {
                json!({
                    "check": check.name,
                    "status": if check.ok { "ok" } else if check.advisory { "warn" } else { "fail" },
                    "detail": check.detail,
                })
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&rows)?)?;
    } else {
        for check in checks {
            let mark = if check.ok {
                "ok  "
            } else if check.advisory {
                "warn"
            } else {
                "FAIL"
            };
            writeln!(out, "{mark}  {:<9} {}", check.name, check.detail)?;
        }
    }
    Ok(i32::from(broken))
}

fn enrolled_bindings(store: &Store) -> Result<Vec<Binding>> {
    Ok(store
        .bindings()?
        .into_iter()
        .filter(|binding| enroll::is_enrolled(&store.directory, &binding.session.terminal_key))
        .collect())
}

fn status(store: &Store, as_json: bool, out: &mut impl Write) -> Result<i32> {
    let (bindings, unreadable) = store.bindings_checked()?;
    let bindings: Vec<Binding> = bindings
        .into_iter()
        .filter(|binding| enroll::is_enrolled(&store.directory, &binding.session.terminal_key))
        .collect();
    let mut health = store.health_status()?;
    let alive = watcher_alive(store);
    health.insert("watcher.alive".into(), alive.to_string());
    let needs_attention = bindings
        .iter()
        .any(|binding| binding.phase == Phase::Attention);
    if as_json {
        let sessions: Vec<_> = bindings
            .iter()
            .map(|binding| {
                let key = &binding.session.terminal_key;
                json!({
                    "key": key,
                    "agent": binding.session.agent,
                    "session_id": binding.session.session_id,
                    "cwd": binding.session.cwd,
                    "cwd_exists": binding.session.cwd.is_dir(),
                    "phase": binding.phase,
                    "reason": binding.reason,
                    "options": binding.options,
                    "resume_argv": binding.session.argv(),
                    "running": runtime::live_pty(&store.directory, key).is_some(),
                })
            })
            .collect();
        writeln!(
            out,
            "{}",
            serde_json::to_string_pretty(
                &json!({"sessions": sessions, "health": health, "unreadable": unreadable})
            )?
        )?;
    } else {
        if bindings.is_empty() {
            writeln!(out, "No coordinators yet. Run graveyard and press n.")?;
        }
        for binding in &bindings {
            let key = &binding.session.terminal_key;
            let running = if runtime::live_pty(&store.directory, key).is_some() {
                "running"
            } else {
                "stopped"
            };
            writeln!(
                out,
                "{:<9} {:<8} {:<7} {}  {}",
                binding.phase.as_str(),
                binding.session.agent.name(),
                running,
                key,
                binding.session.cwd.display(),
            )?;
            writeln!(out, "          conversation {}", binding.session.session_id)?;
            if !binding.reason.is_empty() && binding.phase != Phase::Active {
                writeln!(out, "          {}", binding.reason)?;
            }
        }
        for (key, reason) in &unreadable {
            writeln!(out, "unreadable {key}: {reason}")?;
        }
        if !alive {
            writeln!(
                out,
                "watcher is not running. Opening graveyard restarts it; graveyard setup repairs it."
            )?;
        }
        for (key, value) in &health {
            let routine = matches!(value.as_str(), "captured" | "running")
                || matches!(
                    key.as_str(),
                    "watcher.process" | "watcher.alive" | "watcher.last_pass"
                );
            if !routine {
                writeln!(out, "{key}: {value}")?;
            }
        }
    }
    Ok(i32::from(
        needs_attention || !alive || !unreadable.is_empty(),
    ))
}

fn retry(store: &Store, key: Option<&str>, out: &mut impl Write) -> Result<i32> {
    let targets: Vec<Binding> = enrolled_bindings(store)?
        .into_iter()
        .filter(|binding| match key {
            Some(key) => binding
                .session
                .terminal_key
                .eq_ignore_ascii_case(key.trim()),
            None => {
                binding.phase == Phase::Attention
                    || runtime::resume::is_resumable(&store.directory, binding)
            }
        })
        .collect();
    if targets.is_empty() {
        writeln!(
            out,
            "{}",
            if key.is_some() {
                "That key is not a Graveyard session."
            } else {
                "Nothing to retry."
            }
        )?;
        return Ok(i32::from(key.is_some()));
    }
    let acpee = acpee::find().ok_or_else(|| {
        invalid(
            "acpee 0.1.1 or newer is required to resume. Run graveyard and press n to install it.",
        )
    })?;
    let exe = std::env::current_exe()?;
    let mut failed = false;
    for target in targets {
        let key = &target.session.terminal_key;
        let outcome = runtime::retry(store, &exe, &acpee, &runtime::Shell::login(), &target);
        match outcome {
            Ok(Resumed::Launched(_)) => writeln!(out, "resuming {key}")?,
            Ok(Resumed::Skipped(reason)) => {
                failed = true;
                writeln!(out, "skipped  {key}: {reason}")?;
            }
            Err(error) => {
                failed = true;
                writeln!(out, "failed   {key}: {error}")?;
            }
        }
    }
    watch::request_scan(&store.directory);
    Ok(i32::from(failed))
}

fn setup_options(store: &Store, dry_run: bool, launch: bool) -> Result<install::Options> {
    Ok(install::Options {
        home: runtime_env::home()?,
        state: store.directory.clone(),
        source: std::env::current_exe()?,
        dry_run,
        launch,
    })
}

fn print_plan(plan: &[install::Planned], out: &mut impl Write) -> Result<()> {
    for item in plan {
        if item.change != Change::Unchanged {
            writeln!(out, "  {:<7} {}", item.change.verb(), item.path.display())?;
        }
    }
    Ok(())
}

/// Makes sure setup has run before the sidebar opens. It runs by itself, the
/// first time and after every upgrade, and asks nothing. A failure here is a
/// notice, not a reason to keep the sidebar closed.
fn prepare(store: &Store) -> Option<(String, bool)> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let current = runtime_env::home().and_then(|home| {
        install::installation_current(&home, &store.directory, &std::env::current_exe()?)
    });
    if matches!(current, Ok(true)) {
        return None;
    }
    let first_time = !store.directory.join("install.json").is_file();
    match setup_options(store, false, true).and_then(|options| install::setup(&options)) {
        Ok(_) if first_time => Some(("setup is complete".into(), false)),
        Ok(_) => None,
        Err(error) => Some((format!("setup did not finish: {error}"), true)),
    }
}

fn run(cli: Cli, out: &mut impl Write) -> Result<i32> {
    let state_dir = match cli.state_dir {
        Some(path) => path,
        None => default_state_dir()?,
    };
    let store = Store::new(state_dir)?;
    if cli.command.is_some() && (cli.once || cli.demo) {
        return Err(invalid("run `graveyard --demo` on its own"));
    }
    let Some(command) = cli.command else {
        let options = ui::Options {
            demo: cli.demo,
            once: cli.once,
        };
        let interactive =
            !cli.once && !cli.demo && io::stdin().is_terminal() && io::stdout().is_terminal();
        if !interactive {
            ui::run(&store, &options, None, None, out)?;
            return Ok(0);
        }
        let terminals: Arc<dyn terminal::Terminals> = Arc::from(terminal::host()?);
        let notice = prepare(&store);
        ui::run(&store, &options, Some(terminals), notice, out)?;
        return Ok(0);
    };
    let code = match command {
        Commands::Setup { dry_run, no_launch } => {
            let plan = install::setup(&setup_options(&store, dry_run, !no_launch)?)?;
            if plan.iter().all(|item| item.change == Change::Unchanged) {
                writeln!(out, "Already set up. Nothing to change.")?;
            } else {
                writeln!(
                    out,
                    "{}",
                    if dry_run {
                        "Setup would:"
                    } else {
                        "Setup did:"
                    }
                )?;
                print_plan(&plan, out)?;
            }
            0
        }
        Commands::Uninstall { no_launch } => {
            let removed = install::uninstall(&store.directory, !no_launch)?;
            for path in &removed {
                writeln!(out, "  removed {}", path.display())?;
            }
            writeln!(
                out,
                "{} Saved sessions are kept in {}.",
                if removed.is_empty() {
                    "Nothing was installed."
                } else {
                    "Uninstalled."
                },
                store.directory.display()
            )?;
            0
        }
        Commands::Status { json } => status(&store, json, out)?,
        Commands::Retry { key } => retry(&store, key.as_deref(), out)?,
        Commands::Doctor { json } => print_doctor(&doctor(&store), json, out)?,
        Commands::Watch { once } => {
            watch::watch(&store, once)?;
            0
        }
        Commands::Hook {
            agent,
            strict,
            quiet,
        } => {
            let mode = if strict {
                hook::Mode::Strict
            } else if quiet {
                hook::Mode::Quiet
            } else {
                hook::Mode::Normal
            };
            hook::run(&store, agent, io::stdin().lock(), mode)?;
            0
        }
        Commands::PtyHost {
            id,
            cwd,
            label,
            cmd,
        } => {
            runtime::run_host(&store.directory, &id, &cwd, &label, &cmd)?;
            0
        }
        Commands::Attach { pty, slot, sidebar } => {
            runtime::run_attach(&store.directory, &pty, slot.as_deref(), sidebar)?;
            0
        }
    };
    out.flush()?;
    Ok(code)
}

fn is_broken_pipe(error: &Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe)
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    match run(cli, &mut io::stdout().lock()) {
        Ok(code) => std::process::ExitCode::from(code.clamp(0, 255) as u8),
        Err(error) if is_broken_pipe(&error) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr().lock(), "graveyard: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
