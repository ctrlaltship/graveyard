//! The sidebar: a list of the coordinators Graveyard launched.
//!
//! The interface thread only draws and reads keys. A refresh thread rebuilds
//! the snapshot, and a worker thread carries out effects; both wake the
//! interface through a pipe. When nothing changes the process sleeps in `poll`.

pub mod canvas;
pub mod demo;
pub mod effects;
pub mod git;
pub mod input;
pub mod model;
mod panes;
pub mod render;
mod scroll;
pub mod state;
mod worker_poll;

use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use canvas::{Canvas, Hit};
use effects::{Context, Outcome};
use model::Snapshot;
use state::{AppState, Effect, GridLayout, Mode};

use crate::sessions::{Agent, Store};
use crate::terminal::Terminals;
use crate::{Result, files, native};

const ENTER: &[u8] = b"\x1b[?1049h\x1b[?25l\x1b[?1000h\x1b[?1006h\x1b[?2004h";
const LEAVE: &[u8] = b"\x1b[?2004l\x1b[?1006l\x1b[?1000l\x1b[?25h\x1b[?1049l\x1b[0m";
const SPINNER_STEP: Duration = Duration::from_millis(120);
/// How long the watcher may stay quiet before the sidebar says so and restarts it.
const WATCHER_GRACE: Duration = Duration::from_secs(10);
const WATCHER_RETRY: Duration = Duration::from_secs(30);
const REFRESH_EVERY: Duration = Duration::from_millis(1500);

static ORIGINAL: OnceLock<libc::termios> = OnceLock::new();
static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);
static STOP: AtomicBool = AtomicBool::new(false);

/// Puts the terminal back the way it was. Safe to call more than once.
fn restore_terminal() {
    // Written to the descriptor itself. The sidebar's own thread holds the
    // stdout lock for as long as it runs, and a panic on another thread must
    // still be able to put the terminal back.
    let mut rest = LEAVE;
    while !rest.is_empty() {
        // SAFETY: rest is a readable buffer of the stated length.
        let wrote = unsafe { libc::write(libc::STDOUT_FILENO, rest.as_ptr().cast(), rest.len()) };
        if wrote <= 0 {
            break;
        }
        rest = &rest[wrote as usize..];
    }
    if let Some(original) = ORIGINAL.get() {
        // SAFETY: restores settings read from this same descriptor.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, original) };
    }
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Self> {
        let mut termios = std::mem::MaybeUninit::<libc::termios>::zeroed();
        // SAFETY: tcgetattr writes a termios for STDIN_FILENO or fails without writing.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, termios.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        // SAFETY: tcgetattr succeeded, so the struct is initialised.
        let original = unsafe { termios.assume_init() };
        let _ = ORIGINAL.set(original);
        let mut raw = original;
        raw.c_lflag &= !(libc::ECHO | libc::ICANON | libc::ISIG | libc::IEXTEN);
        raw.c_iflag &= !(libc::IXON | libc::ICRNL | libc::BRKINT | libc::INPCK | libc::ISTRIP);
        raw.c_cflag |= libc::CS8;
        raw.c_cc[libc::VMIN] = 0;
        raw.c_cc[libc::VTIME] = 0;
        // SAFETY: raw is a valid termios derived from the current settings.
        if unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSAFLUSH, &raw) } != 0 {
            return Err(io::Error::last_os_error().into());
        }
        // A panic must not leave the pane in raw mode on the alternate screen.
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
            // A sidebar that lost one of its threads cannot be trusted to act on
            // a key, and the terminal is already back to normal.
            std::process::exit(101);
        }));
        let mut out = io::stdout().lock();
        out.write_all(ENTER)?;
        out.flush()?;
        Ok(Self)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn terminal_size() -> Option<(u16, u16)> {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes only into the stack-allocated winsize.
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    (ok && size.ws_col > 0 && size.ws_row > 0).then_some((size.ws_col, size.ws_row))
}

/// Wakes the interface thread from `poll`. Writing one byte is async-signal-safe.
fn wake() {
    let fd = WAKE_WRITE.load(Ordering::SeqCst);
    if fd >= 0 {
        // SAFETY: fd is the write end of a pipe this process owns; a full pipe
        // returns EAGAIN, which is fine because a wake is already pending.
        unsafe { libc::write(fd, [1u8].as_ptr().cast(), 1) };
    }
}

extern "C" fn on_resize(_: libc::c_int) {
    wake();
}

extern "C" fn on_stop(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
    wake();
}

/// Creates the wake pipe and returns its read end.
fn wake_pipe() -> Result<libc::c_int> {
    let mut fds = [-1 as libc::c_int; 2];
    // SAFETY: pipe writes two descriptors into the array.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error().into());
    }
    for fd in fds {
        // SAFETY: both descriptors were just created and are owned here.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFL);
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    WAKE_WRITE.store(fds[1], Ordering::SeqCst);
    for (signal, handler) in [
        (libc::SIGWINCH, on_resize as extern "C" fn(libc::c_int)),
        (libc::SIGTERM, on_stop),
        (libc::SIGHUP, on_stop),
    ] {
        // SAFETY: both handlers only store to an atomic and write one byte to a
        // pipe, which is async-signal-safe.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = handler as usize;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut());
        }
    }
    Ok(fds[0])
}

/// What the sidebar remembers between runs.
#[derive(serde::Serialize, serde::Deserialize)]
struct Preferences {
    layout: String,
    agent: Agent,
}

fn preferences_path(state_dir: &Path) -> PathBuf {
    state_dir.join("ui.json")
}

fn load_preferences(state_dir: &Path) -> (GridLayout, Agent) {
    files::read(&preferences_path(state_dir), 4096)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Preferences>(&bytes).ok())
        .map(|saved| {
            (
                GridLayout::parse(&saved.layout).unwrap_or(GridLayout::Single),
                saved.agent,
            )
        })
        .unwrap_or((GridLayout::Single, Agent::Claude))
}

fn save_preferences(state_dir: &Path, state: &AppState) {
    if state.demo {
        // The demo changes nothing, on screen or on disk.
        return;
    }
    if let Ok(body) = serde_json::to_vec(&Preferences {
        layout: state.layout.label().to_owned(),
        agent: state.last_agent,
    }) {
        let _ = files::write_cache(&preferences_path(state_dir), &body);
    }
}

fn launch_directory() -> PathBuf {
    std::env::current_dir()
        .ok()
        .map(|dir| dir.canonicalize().unwrap_or(dir))
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Tells the terminal a coordinator is waiting. Ghostty shows it as a desktop
/// notification when the window is not in front.
fn notify(out: &mut impl Write, names: &[String]) {
    if names.is_empty() {
        return;
    }
    let text: String = names
        .join(", ")
        .chars()
        .filter(|ch| !ch.is_control())
        .take(120)
        .collect();
    let _ = write!(out, "\x1b]9;{text} is waiting\x07");
}

pub struct Options {
    /// Show a sample fleet and change nothing.
    pub demo: bool,
    /// Print one frame and exit.
    pub once: bool,
}

enum Message {
    Snapshot(Snapshot),
    Outcome(Outcome),
    /// What acpee said closing this coordinator would discard.
    Preview(String, Option<crate::acpee::Teardown>),
}

struct Job {
    effect: Option<Effect>,
    layout: GridLayout,
}

/// Prints one frame as plain text, for a pipe, a test, or a screenshot.
fn print_once(store: &Store, options: &Options, out: &mut impl Write) -> Result<()> {
    let (layout, agent) = load_preferences(&store.directory);
    let mut state = AppState::new(launch_directory(), layout, agent);
    state.demo = options.demo;
    let snapshot = if options.demo {
        demo::snapshot()
    } else {
        model::collect(store, &[], true)
    };
    state.apply_snapshot(snapshot);
    let width = terminal_size().map_or(34, |(width, _)| width.clamp(20, 120));
    let rows = state
        .snapshot
        .coordinators
        .iter()
        .map(|coordinator| 4 + 3 * coordinator.workers.len())
        .sum::<usize>();
    let mut canvas = Canvas::new(width, (rows + 4).clamp(8, 200) as u16);
    render::render(&mut state, &mut canvas);
    write!(out, "{}", canvas.render_plain())?;
    Ok(())
}

enum RefreshRequest {
    Collect,
    Stop,
}

/// Joins the collector and its bounded status reads on every exit path.
struct RefreshTask {
    sender: mpsc::Sender<RefreshRequest>,
    collector: Option<std::thread::JoinHandle<()>>,
}

impl Drop for RefreshTask {
    fn drop(&mut self) {
        let _ = self.sender.send(RefreshRequest::Stop);
        if let Some(collector) = self.collector.take() {
            let _ = collector.join();
        }
    }
}

fn collect_snapshots(
    reader: &Context,
    messages: &mpsc::Sender<Message>,
    refresh_requests: &mpsc::Receiver<RefreshRequest>,
) {
    let directory = reader.store.directory.clone();
    let mut workers = worker_poll::WorkerPoller::new(move |key, stopping| {
        crate::acpee::read_workers_with(crate::acpee::find().as_deref(), &directory, key, &|| {
            stopping.load(Ordering::Relaxed)
        })
    });
    let mut last: Option<Snapshot> = None;
    let mut watcher_down: Option<Instant> = None;
    let mut watcher_restarted: Option<Instant> = None;
    loop {
        let mut snapshot = reader.snapshot();
        workers.refresh(&mut snapshot, Instant::now());
        // The watcher needs a moment to report after it starts, so a
        // watcher that only just went quiet is not worth a line. One that
        // stays down is started again from here, and mentioned.
        match snapshot
            .notices
            .iter()
            .position(|notice| notice == model::WATCHER_DOWN)
        {
            None => watcher_down = None,
            Some(index) => {
                let since = *watcher_down.get_or_insert_with(Instant::now);
                if since.elapsed() < WATCHER_GRACE {
                    snapshot.notices.remove(index);
                } else if watcher_restarted.is_none_or(|at| at.elapsed() >= WATCHER_RETRY) {
                    watcher_restarted = Some(Instant::now());
                    if let Ok(home) = crate::runtime_env::home() {
                        let _ =
                            crate::install::ensure_watcher(&home, &reader.store.directory, false);
                    }
                }
            }
        }
        if last.as_ref() != Some(&snapshot) {
            last = Some(snapshot.clone());
            if messages.send(Message::Snapshot(snapshot)).is_err() {
                break;
            }
            wake();
        }
        match refresh_requests.recv_timeout(REFRESH_EVERY) {
            Ok(RefreshRequest::Collect) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(RefreshRequest::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Opens the sidebar in this terminal.
pub fn run(
    store: &Store,
    options: &Options,
    terminals: Option<Arc<dyn Terminals>>,
    notice: Option<(String, bool)>,
    out: &mut impl Write,
) -> Result<()> {
    if options.once || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return print_once(store, options, out);
    }
    let (layout, agent) = load_preferences(&store.directory);
    let mut state = AppState::new(launch_directory(), layout, agent);
    state.demo = options.demo;
    if let Some((text, error)) = notice {
        state.toast(text, error);
    }
    let wake_read = wake_pipe()?;
    let _refresh_task;
    let _guard = TerminalGuard::enter()?;
    let (messages, inbox) = mpsc::channel::<Message>();
    let (jobs, job_queue) = mpsc::channel::<Job>();
    let (refresh, refresh_requests) = mpsc::channel::<RefreshRequest>();
    let mut pending_jobs = 0usize;
    // Asks acpee what a close would discard, off the worker and the interface.
    let mut previewer: Option<(Arc<Context>, mpsc::Sender<Message>)> = None;

    if options.demo {
        state.apply_snapshot(demo::snapshot());
    } else if let Some(terminals) = terminals {
        let context = Arc::new(Context::new(
            Store::new(store.directory.clone())?,
            std::env::current_exe()?,
            terminals,
            native::own_tty(),
        ));
        previewer = Some((Arc::clone(&context), messages.clone()));
        let worker = Arc::clone(&context);
        let outcomes = messages.clone();
        let nudge = refresh.clone();
        std::thread::spawn(move || {
            for job in job_queue {
                let outcome = match &job.effect {
                    Some(effect) => effects::execute(&worker, job.layout, effect),
                    None => effects::startup(&worker),
                };
                if outcomes.send(Message::Outcome(outcome)).is_err() {
                    break;
                }
                let _ = nudge.send(RefreshRequest::Collect);
                wake();
            }
        });
        let collector = std::thread::Builder::new()
            .name("sidebar-refresh".into())
            .spawn(move || {
                collect_snapshots(&context, &messages, &refresh_requests);
            })?;
        _refresh_task = RefreshTask {
            sender: refresh,
            collector: Some(collector),
        };
        pending_jobs += 1;
        state.busy = Some("starting".into());
        let _ = jobs.send(Job {
            effect: None,
            layout: state.layout,
        });
    }

    let mut parser = input::Parser::default();
    let mut screen: Option<Canvas> = None;
    let mut last_tick = Instant::now();
    let mut dirty = true;
    let mut buffer = [0u8; 4096];

    while !state.quit && !STOP.load(Ordering::SeqCst) {
        while let Ok(message) = inbox.try_recv() {
            dirty = true;
            match message {
                Message::Snapshot(snapshot) => {
                    let waiting = state.apply_snapshot(snapshot);
                    notify(&mut io::stdout().lock(), &waiting);
                }
                Message::Preview(key, answer) => state.answer_preview(&key, answer),
                Message::Outcome(outcome) => {
                    pending_jobs = pending_jobs.saturating_sub(1);
                    if pending_jobs == 0 {
                        state.busy = None;
                    }
                    if let Some(message) = outcome.message {
                        state.toast(message, outcome.error);
                    }
                    if let Some(key) = outcome.select {
                        state.select(key);
                    }
                    if let Some(layout) = outcome.layout {
                        state.layout = layout;
                        save_preferences(&store.directory, &state);
                    }
                    if let Some(request) = outcome.needs_acpee {
                        if matches!(state.mode, Mode::Normal) {
                            state.mode = Mode::ConfirmInstall(request);
                        } else {
                            // Another question is on screen. A key meant for it
                            // must not answer this one.
                            state.toast("acpee is needed. Press n again to install it.", true);
                        }
                    }
                }
            }
        }
        if state.toast.as_ref().is_some_and(state::Toast::expired) {
            state.toast = None;
            dirty = true;
        }
        let animating = render::animating(&state);
        if animating && last_tick.elapsed() >= SPINNER_STEP {
            state.tick = state.tick.wrapping_add(1);
            last_tick = Instant::now();
            dirty = true;
        }
        let size = terminal_size().unwrap_or((34, 24));
        let resized = screen
            .as_ref()
            .is_none_or(|shown| (shown.width, shown.height) != size);
        if dirty || resized || state.repaint {
            let mut canvas = Canvas::new(size.0, size.1);
            render::render(&mut state, &mut canvas);
            let previous = if state.repaint { None } else { screen.as_ref() };
            let frame = canvas.render_diff(previous);
            if !frame.is_empty() {
                let mut stdout = io::stdout().lock();
                if state.repaint {
                    let _ = stdout.write_all(b"\x1b[2J");
                }
                let _ = stdout.write_all(frame.as_bytes());
                let _ = stdout.flush();
            }
            screen = Some(canvas);
            state.repaint = false;
            dirty = false;
        }

        // Sleep until the next thing that can change the screen.
        let timeout = if parser.waiting() {
            Duration::from_millis(30)
        } else if animating {
            SPINNER_STEP.saturating_sub(last_tick.elapsed())
        } else {
            let toast = state
                .toast
                .as_ref()
                .map(|toast| toast.lifetime().saturating_sub(toast.at.elapsed()));
            let ages = render::next_age_change(&state).map(Duration::from_secs);
            [toast, ages]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or(Duration::from_secs(3600))
        };
        let mut fds = [
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake_read,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let millis = timeout.as_millis().clamp(1, 3_600_000) as libc::c_int;
        // SAFETY: fds holds two open descriptors owned by this process.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, millis) };
        if ready == 0 {
            // The wait ended because an age or a message is due to change.
            dirty = true;
        }
        if fds[1].revents & libc::POLLIN != 0 {
            let mut drain = [0u8; 64];
            // SAFETY: wake_read is the non-blocking read end of the wake pipe.
            while unsafe { libc::read(wake_read, drain.as_mut_ptr().cast(), drain.len()) } > 0 {}
            dirty = true;
        }
        let mut events = Vec::new();
        if fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            loop {
                // Read the descriptor itself, so nothing waits in a buffer `poll` cannot see.
                // SAFETY: buffer is a writable array of the stated length.
                let count = unsafe {
                    libc::read(libc::STDIN_FILENO, buffer.as_mut_ptr().cast(), buffer.len())
                };
                if count <= 0 {
                    break;
                }
                events.extend(parser.feed(&buffer[..count as usize]));
                if (count as usize) < buffer.len() {
                    break;
                }
            }
        } else if parser.waiting() {
            events.extend(parser.flush());
        }
        for event in events {
            dirty = true;
            let before = (state.last_agent, state.layout);
            let hit = |row: u16| -> Option<Hit> {
                screen.as_ref().and_then(|shown| shown.hit_at(row).cloned())
            };
            if let Some(effect) = state.handle(event, hit) {
                state.busy = Some(effect.label());
                pending_jobs += 1;
                // A change of grid size is carried by the effect itself. Every
                // effect is told the size the panes have now.
                let _ = jobs.send(Job {
                    effect: Some(effect),
                    layout: before.1,
                });
            }
            if let Some(key) = state.preview_request.take() {
                match &previewer {
                    // It reads every worktree, which is slow on a busy machine,
                    // so it has a thread of its own: the question is already on
                    // screen and `y` must not wait behind it.
                    Some((context, answers)) => {
                        let (context, answers) = (Arc::clone(context), answers.clone());
                        std::thread::spawn(move || {
                            let answer = effects::preview(&context, &key);
                            if answers.send(Message::Preview(key, answer)).is_ok() {
                                wake();
                            }
                        });
                    }
                    None => state.preview = None,
                }
            }
            if before != (state.last_agent, state.layout) {
                save_preferences(&store.directory, &state);
            }
        }
    }
    Ok(())
}
