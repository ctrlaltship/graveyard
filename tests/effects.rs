//! Sidebar effects, run against a recording stand-in for the terminal and real
//! session hosts in a temporary state directory. Nothing here talks to a real
//! terminal. Process inspection has a macOS implementation only.
#![cfg(target_os = "macos")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{Sandbox, test_shell, wait_for};
use graveyard::lifecycle::Phase;
use graveyard::runtime;
use graveyard::sessions::Agent;
use graveyard::terminal::{Grid, Surface, Terminals};
use graveyard::ui::effects::{self, Context};
use graveyard::ui::model::Status;
use graveyard::ui::state::{Effect, GridLayout, LaunchRequest};
use graveyard::{Result, enroll, invalid};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;
/// Records what the sidebar asks of the terminal and answers with made-up panes.
#[derive(Default)]
struct RecordingTerminal {
    surfaces: Mutex<Vec<Surface>>,
    calls: Mutex<Vec<String>>,
    grids: Mutex<Vec<Grid>>,
    fail: Mutex<Option<String>>,
    /// When set, a resize moves the simulated sidebar by this many points a column.
    points_per_column: Mutex<Option<f64>>,
}

/// The simulated sidebar width, for the one test that sizes it.
static SIDEBAR_WIDTH: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

impl RecordingTerminal {
    fn with_panes(panes: &[(u128, &str)]) -> Arc<Self> {
        let terminal = Self::default();
        *terminal.surfaces.lock().unwrap() = panes
            .iter()
            .map(|(id, tty)| Surface {
                id: Uuid::from_u128(*id),
                tty: (*tty).into(),
            })
            .collect();
        Arc::new(terminal)
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn check(&self) -> Result<()> {
        match self.fail.lock().unwrap().as_ref() {
            Some(message) => Err(invalid(message.clone())),
            None => Ok(()),
        }
    }
}

impl Terminals for RecordingTerminal {
    fn inventory(&self) -> Result<Vec<Surface>> {
        self.check()?;
        Ok(self.surfaces.lock().unwrap().clone())
    }

    fn focus(&self, id: Uuid) -> Result<()> {
        self.check()?;
        self.calls.lock().unwrap().push(format!("focus {id}"));
        Ok(())
    }

    fn close(&self, id: Uuid) -> Result<()> {
        self.check()?;
        self.calls.lock().unwrap().push(format!("close {id}"));
        Ok(())
    }

    fn set_title(&self, id: Uuid, title: &str) -> Result<()> {
        self.check()?;
        self.calls
            .lock()
            .unwrap()
            .push(format!("title {id} {title}"));
        Ok(())
    }

    fn apply_grid(&self, grid: &Grid) -> Result<Vec<Uuid>> {
        self.check()?;
        self.grids.lock().unwrap().push(grid.clone());
        Ok((0..grid.cells.len())
            .map(|index| Uuid::from_u128(9_000 + index as u128))
            .collect())
    }

    fn fit_sidebar(
        &self,
        sidebar: Uuid,
        _neighbor: Uuid,
        width: graveyard::terminal::sizing::Width,
    ) {
        graveyard::terminal::sizing::fit_in_points(width, |points| self.resize(sidebar, points));
    }
}

impl RecordingTerminal {
    fn resize(&self, id: Uuid, points: i32) -> Result<()> {
        self.check()?;
        self.calls
            .lock()
            .unwrap()
            .push(format!("resize {id} {points}"));
        if let Some(per_column) = *self.points_per_column.lock().unwrap() {
            let columns = (f64::from(points) / per_column).round() as i32;
            SIDEBAR_WIDTH.fetch_add(columns, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(())
    }
}

const SIDEBAR: u128 = 500;
const SIDEBAR_TTY: &str = "/dev/ttys500";

fn context(sandbox: &Sandbox, terminal: &Arc<RecordingTerminal>) -> Context {
    let mut context = Context::new(
        graveyard::sessions::Store::new(sandbox.state().to_path_buf()).unwrap(),
        sandbox.exe().to_path_buf(),
        terminal.clone(),
        Some(SIDEBAR_TTY.into()),
    );
    context.shell = test_shell();
    context.find_acpee = || Some(PathBuf::from("/nonexistent/acpee"));
    context.install_acpee = || Err(invalid("the test never installs acpee"));
    // No acpee is run: a closed coordinator is retired as if none were installed.
    context.retire_acpee = |dir| graveyard::acpee::retire_with(None, dir);
    context.preview_acpee = |_| None;
    // Tests do not run in a terminal whose width means anything.
    context.width = || None;
    context
}

fn sleeper(sandbox: &Sandbox, index: u8) -> String {
    let key = Uuid::from_u128(0xc0de_0000 + u128::from(index)).to_string();
    enroll::enroll(sandbox.state(), &key).unwrap();
    runtime::spawn_host(
        sandbox.exe(),
        sandbox.state(),
        &key,
        &sandbox.workspace,
        &format!("job-{index}"),
        Some("sleep 60"),
    )
    .unwrap();
    key
}

/// Writes the record a viewport client would write for a pane on `tty`.
fn viewport(sandbox: &Sandbox, slot: &str, key: &str, tty: &str) {
    let dir = sandbox.state().join("viewports");
    std::fs::create_dir_all(&dir).unwrap();
    let me = graveyard::native::brief(std::process::id()).unwrap();
    std::fs::write(
        dir.join(format!("{slot}.json")),
        serde_json::json!({
            "slot_id": slot,
            "pty_id": key,
            "attach_pid": me.pid,
            "attach_key": me.key(),
            "viewport_tty": tty,
            "updated_at": graveyard::activity::now(),
        })
        .to_string(),
    )
    .unwrap();
}

fn shown(sandbox: &Sandbox) -> Vec<(String, String)> {
    runtime::list_live_viewports(sandbox.state())
        .into_iter()
        .map(|viewport| (viewport.slot_id, viewport.pty_id))
        .collect()
}

#[test]
fn launching_starts_a_session_and_builds_the_grid_beside_the_sidebar() {
    let sandbox = Sandbox::new();
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY), (7, "/dev/ttys007")]);
    let ctx = context(&sandbox, &terminal);
    let outcome = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::Launch(LaunchRequest {
            agent: Agent::Claude,
            cwd: sandbox.workspace.clone(),
        }),
    );
    assert_eq!(outcome.message, None, "{outcome:?}");
    let key = outcome.select.expect("the new coordinator is selected");
    assert!(enroll::is_enrolled(sandbox.state(), &key));
    assert!(runtime::live_pty(sandbox.state(), &key).is_some());
    let grids = terminal.grids.lock().unwrap().clone();
    assert_eq!(grids.len(), 1);
    assert_eq!(grids[0].sidebar, Uuid::from_u128(SIDEBAR));
    assert_eq!((grids[0].rows, grids[0].cols), (1, 1));
    assert_eq!(grids[0].cells.len(), 1);
    assert!(
        grids[0].cells[0]
            .command
            .windows(3)
            .any(|args| args == ["attach", "--pty", &key])
    );
    // The person's own pane in that tab is not Graveyard's to close.
    assert!(grids[0].stale.is_empty());
    assert!(terminal.calls().is_empty());
    // The stand-in agent reports in, and the session shows up in the sidebar's data.
    wait_for("the agent to be captured", Duration::from_secs(15), || {
        sandbox
            .store
            .binding(&key)
            .unwrap()
            .is_some_and(|b| b.phase == Phase::Active)
    });
    let snapshot = graveyard::ui::model::collect(&sandbox.store, &[], false);
    assert_eq!(snapshot.find(&key).unwrap().agent, Agent::Claude);
    assert!(snapshot.find(&key).unwrap().viewport.is_some());
}

#[test]
fn a_launch_without_acpee_asks_before_installing_anything() {
    let sandbox = Sandbox::new();
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
    let mut ctx = context(&sandbox, &terminal);
    ctx.find_acpee = || None;
    let request = LaunchRequest {
        agent: Agent::Codex,
        cwd: sandbox.workspace.clone(),
    };
    let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Launch(request.clone()));
    assert_eq!(outcome.needs_acpee, Some(request.clone()));
    assert!(enroll::list(sandbox.state()).is_empty());
    assert!(runtime::list_live_ptys(sandbox.state()).is_empty());
    // A failed install is reported and still starts nothing.
    let outcome = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::InstallThenLaunch(request),
    );
    assert!(outcome.error);
    assert!(outcome.message.unwrap().contains("never installs"));
    assert!(runtime::list_live_ptys(sandbox.state()).is_empty());
}

#[test]
fn nothing_is_arranged_until_the_sidebar_knows_its_own_pane() {
    let sandbox = Sandbox::new();
    // The inventory does not list the sidebar's terminal.
    let terminal = RecordingTerminal::with_panes(&[(7, "/dev/ttys007")]);
    let ctx = context(&sandbox, &terminal);
    let outcome = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::Launch(LaunchRequest {
            agent: Agent::Claude,
            cwd: sandbox.workspace.clone(),
        }),
    );
    // The session runs; no pane was guessed at, split, or closed.
    assert!(outcome.error);
    assert!(outcome.message.unwrap().contains("could not be shown"));
    let key = outcome.select.unwrap();
    assert!(runtime::live_pty(sandbox.state(), &key).is_some());
    assert!(terminal.grids.lock().unwrap().is_empty());
    assert!(terminal.calls().is_empty());
}

#[test]
fn rebuilding_the_grid_replaces_only_graveyards_own_panes() {
    let sandbox = Sandbox::new();
    let (a, b, c) = (
        sleeper(&sandbox, 1),
        sleeper(&sandbox, 2),
        sleeper(&sandbox, 3),
    );
    let terminal = RecordingTerminal::with_panes(&[
        (SIDEBAR, SIDEBAR_TTY),
        (7, "/dev/ttys007"),
        (11, "/dev/ttys011"),
    ]);
    viewport(&sandbox, "g0000000001-00", &a, "/dev/ttys011");
    let ctx = context(&sandbox, &terminal);
    let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Grid(GridLayout::TwoCols));
    // The interface already shows the new size; nothing has to be taken back.
    assert_eq!(outcome.layout, None);
    assert!(!outcome.error, "{outcome:?}");
    assert!(outcome.message.unwrap().contains("1 hidden"));
    let grid = terminal.grids.lock().unwrap()[0].clone();
    assert_eq!((grid.rows, grid.cols), (1, 2));
    // Only the pane that showed a coordinator is replaced. Pane 7 is the person's.
    assert_eq!(grid.stale, [Uuid::from_u128(11)]);
    // What was on screen keeps the first slot; launch order fills the rest.
    assert!(grid.cells[0].command.contains(&a));
    assert!(grid.cells[1].command.contains(&b));
    let now: Vec<String> = shown(&sandbox).into_iter().map(|(_, key)| key).collect();
    assert_eq!(now, [a, b]);
    assert!(runtime::live_pty(sandbox.state(), &c).is_some());
}

#[test]
fn showing_focuses_a_visible_coordinator_and_displaces_the_last_slot_when_full() {
    let sandbox = Sandbox::new();
    let (a, b) = (sleeper(&sandbox, 1), sleeper(&sandbox, 2));
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY), (11, "/dev/ttys011")]);
    viewport(&sandbox, "g0000000001-00", &a, "/dev/ttys011");
    let ctx = context(&sandbox, &terminal);
    let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Show(a.clone()));
    assert_eq!(outcome, effects::Outcome::default());
    assert_eq!(terminal.calls(), [format!("focus {}", Uuid::from_u128(11))]);
    // The 1×1 grid is full: b takes the slot and a keeps running, hidden.
    let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Show(b.clone()));
    assert!(
        outcome
            .message
            .unwrap()
            .contains("job-1 is hidden and still running")
    );
    assert_eq!(shown(&sandbox), [("g0000000001-00".to_owned(), b.clone())]);
    assert!(runtime::live_pty(sandbox.state(), &a).is_some());
    assert!(terminal.grids.lock().unwrap().is_empty());
    // Something that is not running cannot be shown, and says how to bring it back.
    let outcome = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::Show(Uuid::from_u128(1).to_string()),
    );
    assert!(outcome.error && outcome.message.unwrap().contains("r resumes"));
}

#[test]
fn placing_swaps_two_visible_coordinators_and_hiding_closes_one_pane() {
    let sandbox = Sandbox::new();
    let (a, b) = (sleeper(&sandbox, 1), sleeper(&sandbox, 2));
    let terminal = RecordingTerminal::with_panes(&[
        (SIDEBAR, SIDEBAR_TTY),
        (11, "/dev/ttys011"),
        (12, "/dev/ttys012"),
    ]);
    viewport(&sandbox, "g0000000001-00", &a, "/dev/ttys011");
    viewport(&sandbox, "g0000000001-01", &b, "/dev/ttys012");
    let ctx = context(&sandbox, &terminal);
    ctx.refresh_surfaces().unwrap();
    let outcome = effects::execute(
        &ctx,
        GridLayout::TwoCols,
        &Effect::Place {
            key: b.clone(),
            slot: 0,
        },
    );
    assert!(!outcome.error, "{outcome:?}");
    assert_eq!(
        shown(&sandbox),
        [
            ("g0000000001-00".to_owned(), b.clone()),
            ("g0000000001-01".to_owned(), a.clone())
        ]
    );
    let already = effects::execute(
        &ctx,
        GridLayout::TwoCols,
        &Effect::Place {
            key: b.clone(),
            slot: 0,
        },
    );
    assert!(already.message.unwrap().contains("already in slot 1"));
    // Hiding closes that coordinator's pane and nothing else.
    let outcome = effects::execute(&ctx, GridLayout::TwoCols, &Effect::Hide(b.clone()));
    assert!(
        outcome
            .message
            .unwrap()
            .contains("hidden and still running")
    );
    assert!(
        terminal
            .calls()
            .contains(&format!("close {}", Uuid::from_u128(11)))
    );
    assert!(
        !terminal.calls().iter().any(
            |call| call.contains(&Uuid::from_u128(12).to_string()) && call.starts_with("close")
        )
    );
    assert!(runtime::live_pty(sandbox.state(), &b).is_some());
    assert!(
        effects::execute(&ctx, GridLayout::TwoCols, &Effect::Hide(b))
            .message
            .unwrap()
            .contains("already hidden")
    );
}

/// Launches one coordinator and waits until it is captured.
fn launched(sandbox: &Sandbox, ctx: &Context) -> String {
    let outcome = effects::execute(
        ctx,
        GridLayout::Single,
        &Effect::Launch(LaunchRequest {
            agent: Agent::Claude,
            cwd: sandbox.workspace.clone(),
        }),
    );
    let key = outcome.select.unwrap();
    wait_for("the agent to be captured", Duration::from_secs(15), || {
        sandbox
            .store
            .binding(&key)
            .unwrap()
            .is_some_and(|b| b.phase == Phase::Active)
    });
    key
}

/// Whether the coordinator's session host was still running when acpee was
/// asked to tear down. `None` until it is asked.
static HOST_ALIVE_AT_TEARDOWN: std::sync::Mutex<Option<bool>> = std::sync::Mutex::new(None);

#[test]
fn closing_stops_the_agent_before_acpee_tears_down_and_says_what_was_kept() {
    let sandbox = Sandbox::new();
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
    let mut ctx = context(&sandbox, &terminal);
    // acpee removed everything it made and kept two branches that have commits.
    ctx.retire_acpee = |dir| {
        let key = dir.file_name().unwrap().to_str().unwrap();
        let state = dir.parent().unwrap().parent().unwrap();
        *HOST_ALIVE_AT_TEARDOWN.lock().unwrap() = Some(runtime::live_pty(state, key).is_some());
        graveyard::acpee::Retired {
            removable: true,
            kept_branches: vec!["acpee/agt_1".into(), "acpee/agt_2".into()],
            ..Default::default()
        }
    };
    let key = launched(&sandbox, &ctx);
    let directory = runtime::coordinator_dir(sandbox.state(), &key).unwrap();
    let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Close(key.clone()));
    assert_eq!(
        outcome.message.as_deref(),
        Some("closed workspace. 2 branches kept")
    );
    assert!(!outcome.error);
    // The agent could no longer call acpee by the time its subagents went.
    assert_eq!(*HOST_ALIVE_AT_TEARDOWN.lock().unwrap(), Some(false));
    assert!(!directory.exists());
}

#[test]
fn closing_keeps_the_directory_when_acpee_kept_something_in_it() {
    let sandbox = Sandbox::new();
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
    let mut ctx = context(&sandbox, &terminal);
    ctx.retire_acpee = |_| graveyard::acpee::Retired {
        problem: Some("acpee kept b-switched: owned worktree has switched branches".into()),
        ..Default::default()
    };
    let key = launched(&sandbox, &ctx);
    let host = runtime::live_pty(sandbox.state(), &key).unwrap();
    let directory = runtime::coordinator_dir(sandbox.state(), &key).unwrap();
    std::fs::create_dir_all(directory.join("worktrees/agt_kept")).unwrap();
    std::fs::write(
        directory.join("worktrees/agt_kept/work.txt"),
        "someone's work",
    )
    .unwrap();

    let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Close(key.clone()));
    // The session is closed all the same, and the person is told what stayed.
    assert!(outcome.error);
    let message = outcome.message.unwrap();
    assert_eq!(
        message,
        "closed workspace. acpee kept b-switched: owned worktree has switched branches"
    );
    assert!(!graveyard::native::alive(&host.host_key));
    assert_eq!(
        sandbox.store.binding(&key).unwrap().unwrap().phase,
        Phase::Retired
    );
    assert!(!enroll::is_enrolled(sandbox.state(), &key));
    // What acpee kept is still there.
    assert_eq!(
        std::fs::read_to_string(directory.join("worktrees/agt_kept/work.txt")).unwrap(),
        "someone's work"
    );
}

#[test]
fn the_close_question_asks_acpee_about_this_coordinator_only() {
    let sandbox = Sandbox::new();
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
    let mut ctx = context(&sandbox, &terminal);
    ctx.preview_acpee = |dir| {
        // The answer carries the directory it was asked about.
        Some(graveyard::acpee::Teardown {
            workspaces: 3,
            uncommitted: 1,
            kept_branches: vec![dir.display().to_string()],
            started: true,
            ..Default::default()
        })
    };
    let key = "0195f2b0-7c10-7000-8000-0000000000aa";
    let answer = effects::preview(&ctx, key).unwrap();
    assert_eq!((answer.workspaces, answer.uncommitted), (3, 1));
    assert_eq!(
        answer.kept_branches,
        [runtime::coordinator_dir(sandbox.state(), key)
            .unwrap()
            .display()
            .to_string()]
    );
    // A key that is not a session key reaches no directory.
    assert!(effects::preview(&ctx, "../escape").is_none());
}

#[test]
fn hooks_still_count_after_an_upgrade_deleted_the_session_hosts_program() {
    let sandbox = Sandbox::new();
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
    let mut ctx = context(&sandbox, &terminal);
    // The session host runs from a copy of the program, the way a coordinator
    // runs from the version Homebrew removes when the next one is installed.
    let old = tempfile::tempdir().unwrap();
    let old_program = old.path().join("graveyard");
    std::fs::copy(sandbox.exe(), &old_program).unwrap();
    ctx.exe.clone_from(&old_program);
    // The agent has one more thing to report, later.
    std::fs::write(sandbox.state().join("fake-late"), "UserPromptSubmit\n").unwrap();
    let key = launched(&sandbox, &ctx);
    let host = runtime::live_pty(sandbox.state(), &key).unwrap();
    let host_pid = graveyard::native::key_pid(&host.host_key).unwrap();
    // The hook saves the conversation, then the turn; wait for the second.
    wait_for(
        "the hook to record the turn",
        Duration::from_secs(15),
        || graveyard::activity::load(sandbox.state(), &key).is_some(),
    );
    assert_eq!(
        graveyard::activity::load(sandbox.state(), &key).map(|now| now.turn),
        Some(graveyard::activity::Turn::Waiting)
    );

    // The upgrade: the old version's file is gone, the host keeps running.
    std::fs::remove_file(&old_program).unwrap();
    assert!(graveyard::native::alive(&host.host_key));
    let started_from = graveyard::native::process(host_pid).unwrap().executable;
    assert!(!started_from.exists(), "{}", started_from.display());

    // The agent reports a new turn. The hook finds its session host all the
    // same, so the turn is recorded and nothing is skipped.
    std::fs::write(sandbox.state().join("fake-go"), "").unwrap();
    let done = sandbox.state().join(format!("fake-late-done-{key}"));
    wait_for("the late hook to run", Duration::from_secs(15), || {
        done.exists()
    });
    assert_eq!(
        graveyard::activity::load(sandbox.state(), &key).map(|now| now.turn),
        Some(graveyard::activity::Turn::Working)
    );
    let health = sandbox.store.health_status().unwrap();
    assert_eq!(
        health.get("hook.claude").map(String::as_str),
        Some("captured")
    );

    // And it can still be closed: the host is found and stopped.
    let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Close(key.clone()));
    assert!(!outcome.error, "{:?}", outcome.message);
    assert!(!graveyard::native::alive(&host.host_key));
}

#[test]
fn closing_retires_stops_and_forgets_the_session() {
    let sandbox = Sandbox::new();
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
    let ctx = context(&sandbox, &terminal);
    let launched = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::Launch(LaunchRequest {
            agent: Agent::Claude,
            cwd: sandbox.workspace.clone(),
        }),
    );
    let key = launched.select.unwrap();
    wait_for("the agent to be captured", Duration::from_secs(15), || {
        sandbox
            .store
            .binding(&key)
            .unwrap()
            .is_some_and(|b| b.phase == Phase::Active)
    });
    let host = runtime::live_pty(sandbox.state(), &key).unwrap();
    let directory = runtime::coordinator_dir(sandbox.state(), &key).unwrap();
    assert!(directory.join("launch.json").is_file());

    let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Close(key.clone()));
    assert_eq!(outcome.message.as_deref(), Some("closed workspace"));
    assert!(!outcome.error);
    assert_eq!(
        sandbox.store.binding(&key).unwrap().unwrap().phase,
        Phase::Retired
    );
    assert!(!graveyard::native::alive(&host.host_key));
    assert!(!graveyard::native::alive(&host.child_key));
    assert!(!enroll::is_enrolled(sandbox.state(), &key));
    assert!(!directory.exists());
    assert!(graveyard::activity::load(sandbox.state(), &key).is_none());
    // It is gone from the sidebar and will never be resumed.
    assert!(
        graveyard::ui::model::collect(&sandbox.store, &[], false)
            .coordinators
            .is_empty()
    );
    assert!(runtime::resumable(&sandbox.store).unwrap().is_empty());
}

#[test]
fn a_terminal_failure_is_reported_and_leaves_sessions_alone() {
    let sandbox = Sandbox::new();
    let key = sleeper(&sandbox, 1);
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
    let ctx = context(&sandbox, &terminal);
    ctx.refresh_surfaces().unwrap();
    *terminal.fail.lock().unwrap() = Some("macOS blocked automation of Ghostty".into());
    let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Grid(GridLayout::Grid2x2));
    assert!(outcome.error);
    assert!(outcome.message.unwrap().contains("blocked automation"));
    // The interface goes back to the size the panes still have.
    assert_eq!(outcome.layout, Some(GridLayout::Single));
    assert!(runtime::live_pty(sandbox.state(), &key).is_some());
}

#[test]
fn opening_the_sidebar_resumes_what_did_not_survive() {
    let sandbox = Sandbox::new();
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
    let ctx = context(&sandbox, &terminal);
    let launched = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::Launch(LaunchRequest {
            agent: Agent::Claude,
            cwd: sandbox.workspace.clone(),
        }),
    );
    let key = launched.select.unwrap();
    wait_for("the agent to be captured", Duration::from_secs(15), || {
        sandbox
            .store
            .binding(&key)
            .unwrap()
            .is_some_and(|b| b.phase == Phase::Active)
    });
    let before = sandbox.store.binding(&key).unwrap().unwrap();
    sandbox.crash(&key);
    assert_eq!(
        graveyard::ui::model::collect(&sandbox.store, &[], false)
            .find(&key)
            .unwrap()
            .status,
        Status::Saved
    );

    let outcome = effects::startup(&ctx);
    assert_eq!(
        outcome.message.as_deref(),
        Some("resuming 1 coordinator(s)")
    );
    wait_for(
        "the resumed agent to confirm",
        Duration::from_secs(15),
        || {
            sandbox
                .store
                .binding(&key)
                .unwrap()
                .is_some_and(|b| b.phase == Phase::Active && b.owner_key != before.owner_key)
        },
    );
    assert_eq!(
        sandbox
            .store
            .binding(&key)
            .unwrap()
            .unwrap()
            .session
            .session_id,
        before.session.session_id
    );
    // Opening it again finds nothing left to resume.
    assert_eq!(effects::startup(&ctx).message, None);
}

#[test]
fn the_sidebar_is_measured_and_brought_to_its_own_width() {
    use std::sync::atomic::Ordering;
    let sandbox = Sandbox::new();
    let key = sleeper(&sandbox, 1);
    let fit = |start: i32, per_column: Option<f64>| {
        let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
        *terminal.points_per_column.lock().unwrap() = per_column;
        SIDEBAR_WIDTH.store(start, Ordering::SeqCst);
        let mut ctx = context(&sandbox, &terminal);
        ctx.width = || u16::try_from(SIDEBAR_WIDTH.load(Ordering::SeqCst)).ok();
        let outcome = effects::execute(&ctx, GridLayout::Single, &Effect::Show(key.clone()));
        assert!(!outcome.error, "{outcome:?}");
        // Each run starts from a clean slate: the pane it made is forgotten.
        runtime::close_all_viewports(sandbox.state()).unwrap();
        let resizes: Vec<i32> = terminal
            .calls()
            .iter()
            .filter_map(|call| call.strip_prefix(&format!("resize {} ", Uuid::from_u128(SIDEBAR))))
            .map(|points| points.parse().unwrap())
            .collect();
        (SIDEBAR_WIDTH.load(Ordering::SeqCst), resizes)
    };
    // Too wide, and a column is as far as guessed: one move is enough.
    let (width, moves) = fit(57, Some(8.4));
    assert_eq!((width, moves.len()), (34, 1));
    assert!(moves[0] < 0);
    // A larger font: the first move falls short, and the next one uses what it learned.
    let (width, moves) = fit(88, Some(14.0));
    assert!((33..=35).contains(&width), "{width} after {moves:?}");
    assert_eq!(moves.len(), 2);
    // Too narrow: it is widened.
    let (width, moves) = fit(13, Some(8.4));
    assert_eq!(width, 34);
    assert!(moves[0] > 0);
    // Already right: nothing is moved.
    assert_eq!(fit(34, Some(8.4)), (34, Vec::new()));
    // A terminal that does not move the edge is asked once and then left alone.
    let (width, moves) = fit(57, None);
    assert_eq!((width, moves.len()), (57, 1));
}

#[test]
fn a_grid_size_that_cannot_be_built_names_the_size_to_go_back_to() {
    let sandbox = Sandbox::new();
    sleeper(&sandbox, 1);
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY)]);
    let ctx = context(&sandbox, &terminal);
    ctx.refresh_surfaces().unwrap();
    *terminal.fail.lock().unwrap() = Some("the terminal said no".into());
    let outcome = effects::execute(
        &ctx,
        GridLayout::TwoCols,
        &Effect::Grid(GridLayout::Grid4x4),
    );
    assert!(outcome.error);
    assert_eq!(outcome.layout, Some(GridLayout::TwoCols));
}

// ---- handing a coordinator to the other agent ------------------------------

/// Registers `client` as the viewport client of the pane on `tty`.
fn viewport_served_by(sandbox: &Sandbox, slot: &str, key: &str, tty: &str, client: u32) {
    let client = graveyard::native::brief(client).unwrap();
    std::fs::write(
        sandbox
            .state()
            .join("viewports")
            .join(format!("{slot}.json")),
        serde_json::json!({
            "slot_id": slot,
            "pty_id": key,
            "attach_pid": client.pid,
            "attach_key": client.key(),
            "viewport_tty": tty,
            "updated_at": graveyard::activity::now(),
        })
        .to_string(),
    )
    .unwrap();
}

fn wait_for_agent(sandbox: &Sandbox, key: &str, agent: Agent) {
    wait_for(
        &format!("{agent} to take over"),
        Duration::from_secs(15),
        || {
            sandbox
                .store
                .binding(key)
                .unwrap()
                .is_some_and(|b| b.phase == Phase::Active && b.session.agent == agent)
        },
    );
}

#[test]
fn handing_over_keeps_the_session_in_its_pane() {
    let sandbox = Sandbox::new();
    let pane = Uuid::from_u128(11);
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY), (11, "/dev/ttys011")]);
    let ctx = context(&sandbox, &terminal);
    let key = launched(&sandbox, &ctx);
    // Its pane is served by a client of this build, which waits for the new
    // host. The test process stands in for it: it is still there afterwards.
    // The slot the launch reserved for a pane that was never made is dropped.
    std::fs::remove_dir_all(sandbox.state().join("viewports")).unwrap();
    viewport(&sandbox, "g0000000001-00", &key, "/dev/ttys011");
    ctx.refresh_surfaces().unwrap();
    let before = (terminal.calls().len(), terminal.grids.lock().unwrap().len());
    let outcome = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::HandOver {
            key: key.clone(),
            to: Agent::Codex,
        },
    );
    assert_eq!(
        outcome,
        effects::Outcome {
            message: Some("handing workspace to codex".into()),
            select: Some(key.clone()),
            ..effects::Outcome::default()
        }
    );
    wait_for_agent(&sandbox, &key, Agent::Codex);
    // Nothing was asked of the terminal: no pane closed, no grid rebuilt.
    let after = (terminal.calls().len(), terminal.grids.lock().unwrap().len());
    assert_eq!(after, before, "{:?}", terminal.calls());
    assert_eq!(
        shown(&sandbox),
        [("g0000000001-00".to_owned(), key.clone())]
    );

    // A pane whose client left with the old host, as one started by an older
    // build does, is closed, and the session is shown again in a new one.
    // Use the outgoing host as the fixture's client identity. It is alive when
    // we find the pane and reliably gone when we check it after the handover.
    let outgoing = runtime::live_pty(sandbox.state(), &key).unwrap();
    viewport_served_by(
        &sandbox,
        "g0000000001-00",
        &key,
        "/dev/ttys011",
        outgoing.host_pid,
    );
    let outcome = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::HandOver {
            key: key.clone(),
            to: Agent::Claude,
        },
    );
    assert_eq!(
        outcome.message.as_deref(),
        Some("handing workspace to claude")
    );
    assert!(!outcome.error);
    wait_for_agent(&sandbox, &key, Agent::Claude);
    assert!(
        terminal.calls()[before.0..].contains(&format!("close {pane}")),
        "{:?}",
        terminal.calls()
    );
    let grids = terminal.grids.lock().unwrap();
    assert_eq!(grids.len(), before.1 + 1, "the session got a pane again");
    assert!(grids.last().unwrap().cells[0].command.contains(&key));
}

#[test]
fn a_refused_hand_over_says_why_and_touches_no_pane() {
    let sandbox = Sandbox::new();
    let terminal = RecordingTerminal::with_panes(&[(SIDEBAR, SIDEBAR_TTY), (11, "/dev/ttys011")]);
    let mut ctx = context(&sandbox, &terminal);
    let key = launched(&sandbox, &ctx);
    viewport(&sandbox, "g0000000001-00", &key, "/dev/ttys011");
    ctx.refresh_surfaces().unwrap();
    let before = terminal.calls().len();
    // Claude cannot be handed to OpenCode. The session runs on as it was.
    let outcome = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::HandOver {
            key: key.clone(),
            to: Agent::Opencode,
        },
    );
    assert!(outcome.error);
    assert_eq!(
        outcome.message.as_deref(),
        Some("workspace: a coordinator can be handed between claude, codex, agy and grok")
    );
    assert_eq!(terminal.calls().len(), before);
    assert!(runtime::live_pty(sandbox.state(), &key).is_some());
    // Without acpee nothing is started, because the incoming agent needs it.
    ctx.find_acpee = || None;
    let outcome = effects::execute(
        &ctx,
        GridLayout::Single,
        &Effect::HandOver {
            key: key.clone(),
            to: Agent::Codex,
        },
    );
    assert!(outcome.error && outcome.message.unwrap().contains("acpee"));
    let binding = sandbox.store.binding(&key).unwrap().unwrap();
    assert_eq!(
        (binding.phase, binding.session.agent),
        (Phase::Active, Agent::Claude)
    );
}
