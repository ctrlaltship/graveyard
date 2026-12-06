//! The viewport client behind `graveyard attach`.
//!
//! It runs in a terminal pane, relays keys to a session host and output back,
//! and follows its viewport record: the sidebar rewrites that record to point
//! the pane at another session or to close it, then signals this process.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::viewport::{self, ViewportBinding, ViewportTarget};
use super::{FRAME_INPUT, FRAME_RESIZE};
use crate::{Result, invalid, native};

/// Keys are not read from the terminal while this much input waits for the host.
const INPUT_HIGH_WATER: usize = 262_144;
/// Socket reads per loop turn, so keys stay responsive under heavy output.
const READS_PER_TURN: usize = 4;
const RESET_MODES: &[u8] =
    b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b[?25h\x1b[?1049l\x1b[0m";
const CLEAR_VIEWPORT: &[u8] =
    b"\x1b[?1006l\x1b[?1003l\x1b[?1002l\x1b[?1000l\x1b[?1004l\x1b[?2004l\x1b[?1l\x1b[?1049l\x1b[0m\x1b[?25h\x1b[2J\x1b[H";

static CHANGED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_change(_: libc::c_int) {
    CHANGED.store(true, Ordering::SeqCst);
}

struct RawTerminal {
    original: Option<libc::termios>,
}

impl RawTerminal {
    fn enter() -> Self {
        let mut termios = std::mem::MaybeUninit::<libc::termios>::zeroed();
        // SAFETY: tcgetattr writes a termios for STDIN_FILENO or fails without writing.
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, termios.as_mut_ptr()) } != 0 {
            return Self { original: None };
        }
        // SAFETY: tcgetattr succeeded, so the struct is initialised.
        let original = unsafe { termios.assume_init() };
        let mut raw = original;
        // SAFETY: raw is a valid termios. Raw mode passes Ctrl+C and escape
        // sequences through to the session instead of acting on them here.
        unsafe {
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw);
        }
        Self {
            original: Some(original),
        }
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(RESET_MODES);
        let _ = out.flush();
        if let Some(original) = &self.original {
            // SAFETY: restores the settings read in `enter` on the same descriptor.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, original) };
        }
    }
}

fn window_size() -> (u16, u16) {
    let mut size = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCGWINSZ writes only into the stack-allocated winsize.
    let ok = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0;
    if ok && size.ws_col > 0 && size.ws_row > 0 {
        (size.ws_col, size.ws_row)
    } else {
        (100, 32)
    }
}

struct Link {
    stream: UnixStream,
    /// Framed bytes waiting for the host.
    pending: VecDeque<u8>,
    size: (u16, u16),
}

impl Link {
    fn open(state_dir: &Path, pty_id: &str, patience: Duration) -> Result<Self> {
        let started = Instant::now();
        let stream = loop {
            let connected = super::live_pty(state_dir, pty_id)
                .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
                .and_then(|meta| UnixStream::connect(meta.socket_path(state_dir)));
            match connected {
                Ok(stream) => break stream,
                Err(_) if started.elapsed() < patience => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => return Err(invalid(format!("session {pty_id} is not running"))),
            }
        };
        stream.set_nonblocking(true)?;
        let mut link = Self {
            stream,
            pending: VecDeque::new(),
            size: window_size(),
        };
        link.queue_resize();
        Ok(link)
    }

    fn queue_resize(&mut self) {
        let (cols, rows) = self.size;
        let (c, r) = (cols.to_be_bytes(), rows.to_be_bytes());
        self.pending.extend([FRAME_RESIZE, c[0], c[1], r[0], r[1]]);
    }

    fn queue_input(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(usize::from(u16::MAX)) {
            let length = (chunk.len() as u16).to_be_bytes();
            self.pending.extend([FRAME_INPUT, length[0], length[1]]);
            self.pending.extend(chunk);
        }
    }

    /// Sends what the socket accepts. Returns false when the host is gone.
    fn flush(&mut self) -> bool {
        while !self.pending.is_empty() {
            let (front, _) = self.pending.as_slices();
            match self.stream.write(front) {
                Ok(0) => return false,
                Ok(count) => {
                    self.pending.drain(..count);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            }
        }
        true
    }
}

/// Runs a viewport in this terminal until its session ends or it is told to close.
pub fn run_attach(
    state_dir: &Path,
    initial_pty_id: &str,
    slot: Option<&str>,
    sidebar_id: Option<uuid::Uuid>,
) -> Result<()> {
    let initial_pty_id = super::valid_pty_id(initial_pty_id)?;
    let slot_id = slot
        .map(str::trim)
        .filter(|slot| !slot.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("vp-{}", std::process::id()));
    viewport::valid_slot_id(&slot_id)?;
    // SAFETY: the handler only stores to an atomic. It is installed without
    // SA_RESTART so a resize or a retarget wakes `poll` at once.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_change as extern "C" fn(libc::c_int) as usize;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut());
    }
    let mut client = ViewportBinding {
        slot_id: slot_id.clone(),
        pty_id: initial_pty_id,
        attach_pid: std::process::id(),
        attach_key: native::brief(std::process::id())?.key(),
        sidebar_id,
        pane_id: None,
        viewport_tty: native::own_tty().unwrap_or_default(),
        updated_at: super::unix_now(),
    };
    if !viewport::register(state_dir, &mut client)? {
        return Ok(());
    }
    let outcome = relay(state_dir, &client);
    viewport::unregister(state_dir, &client);
    outcome
}

fn relay(state_dir: &Path, client: &ViewportBinding) -> Result<()> {
    let slot_id = &client.slot_id;
    let mut pty_id = client.pty_id.clone();
    let mut link = Link::open(state_dir, &pty_id, Duration::from_millis(1500))?;
    let _raw = RawTerminal::enter();
    let mut keys = [0u8; 4096];
    let mut output = [0u8; 16_384];
    let mut last_check = Instant::now();
    let mut next_retarget = Instant::now();

    'session: loop {
        let mut fds = [
            libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: if link.pending.len() < INPUT_HIGH_WATER {
                    libc::POLLIN
                } else {
                    0
                },
                revents: 0,
            },
            libc::pollfd {
                fd: link.stream.as_raw_fd(),
                events: libc::POLLIN
                    | if link.pending.is_empty() {
                        0
                    } else {
                        libc::POLLOUT
                    },
                revents: 0,
            },
        ];
        // SAFETY: fds holds two open descriptors. Data, hangups and SIGWINCH wake
        // the call; the timeout only bounds how long a missed signal can hide.
        unsafe { libc::poll(fds.as_mut_ptr(), 2, 1000) };

        // Input is read before a hangup is honoured, so the last keys of a
        // closing terminal or a finished pipe still reach the session.
        if fds[0].revents & libc::POLLIN == 0
            && fds[0].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
        {
            break;
        }
        if fds[0].revents & libc::POLLIN != 0 {
            // Read the descriptor itself. A buffered reader could hold bytes back
            // where `poll` cannot see them, and the end of a paste would stall.
            // SAFETY: keys is a writable buffer of the stated length.
            let count =
                unsafe { libc::read(libc::STDIN_FILENO, keys.as_mut_ptr().cast(), keys.len()) };
            match count {
                0 => break,
                count if count > 0 => link.queue_input(&keys[..count as usize]),
                _ if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted => {}
                _ => break,
            }
        }
        if !link.flush() {
            break;
        }

        let hung_up = fds[1].revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
        let mut ended = false;
        if fds[1].revents & libc::POLLIN != 0 || hung_up {
            // After a hangup, what the host already sent is read to its end.
            let reads = if hung_up { usize::MAX } else { READS_PER_TURN };
            for _ in 0..reads {
                match link.stream.read(&mut output) {
                    Ok(0) => {
                        ended = true;
                        break;
                    }
                    Ok(count) => {
                        let mut out = io::stdout().lock();
                        if out
                            .write_all(&output[..count])
                            .and_then(|()| out.flush())
                            .is_err()
                        {
                            break 'session;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        ended = hung_up;
                        break;
                    }
                    Err(_) => {
                        ended = true;
                        break;
                    }
                }
            }
        }

        if CHANGED.swap(false, Ordering::SeqCst) || last_check.elapsed() >= Duration::from_secs(1) {
            last_check = Instant::now();
            let size = window_size();
            if size != link.size {
                link.size = size;
                link.queue_resize();
            }
            match viewport::viewport_target(state_dir, slot_id) {
                Some(ViewportTarget::Close) => break,
                Some(ViewportTarget::Show(target))
                    if target != pty_id && Instant::now() >= next_retarget =>
                {
                    // A failed switch is retried at most once a second, and the
                    // current session stays on screen meanwhile.
                    next_retarget = Instant::now() + Duration::from_secs(1);
                    if let Ok(next) = Link::open(state_dir, &target, Duration::from_millis(300)) {
                        link = next;
                        pty_id = target;
                        ended = false;
                        let mut out = io::stdout().lock();
                        let _ = out.write_all(CLEAR_VIEWPORT);
                        let _ = out.flush();
                    } else {
                        viewport::revert_move(state_dir, slot_id, &target, &pty_id)?;
                    }
                }
                _ => {}
            }
        }
        if ended {
            // A host that is being replaced under the same key is waited for
            // here, so the session keeps its pane.
            let Some(next) = replacement(state_dir, &pty_id) else {
                break;
            };
            link = next;
            let mut out = io::stdout().lock();
            let _ = out.write_all(CLEAR_VIEWPORT);
            let _ = out.flush();
        }
    }
    Ok(())
}

/// The host that replaces the one this viewport lost, once it is running.
/// `None` when no replacement was announced, or when it did not come.
fn replacement(state_dir: &Path, pty_id: &str) -> Option<Link> {
    if !super::restart_expected(state_dir, pty_id) {
        return None;
    }
    loop {
        // The attempt comes before the check: the notice is withdrawn as soon
        // as the new host is up, and that host must still be found.
        if let Ok(link) = Link::open(state_dir, pty_id, Duration::from_millis(250)) {
            return Some(link);
        }
        if !super::restart_expected(state_dir, pty_id) {
            return None;
        }
    }
}
