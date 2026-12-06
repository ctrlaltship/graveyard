//! Operating-system process identity. Never infer identity from a directory.
use crate::{Result, invalid};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Process {
    pub pid: u32,
    pub parent: u32,
    pub started_us: u64,
    pub name: String,
    pub executable: PathBuf,
    pub argv: Vec<String>,
}

impl Process {
    pub fn key(&self) -> String {
        process_key(self.pid, self.started_us)
    }
}

/// `pid:birth-microseconds`. A pid alone can be reused; this cannot.
pub fn process_key(pid: u32, started_us: u64) -> String {
    format!("{pid}:{started_us}")
}

pub fn is_shell_name(name: &str) -> bool {
    matches!(name.trim_start_matches('-'), "zsh" | "bash" | "fish" | "sh")
}

/// The pid half of a process key, when it is a signalable pid.
pub fn key_pid(key: &str) -> Option<u32> {
    let pid = key.split_once(':')?.0.parse::<u32>().ok()?;
    (pid > 1 && pid <= i32::MAX as u32).then_some(pid)
}

/// The path a process was executed from, as the kernel saved it when the
/// process started. It sits between the argument count and the arguments. It
/// is still there after the file itself was deleted or replaced.
pub fn parse_exec_path(bytes: &[u8]) -> Option<PathBuf> {
    let tail = bytes.get(4..)?;
    let end = tail.iter().position(|byte| *byte == 0)?;
    let path = std::str::from_utf8(&tail[..end]).ok()?;
    (!path.is_empty()).then(|| PathBuf::from(path))
}

pub fn parse_argv(bytes: &[u8]) -> Result<Vec<String>> {
    if bytes.len() < 4 {
        return Err(invalid("truncated process arguments"));
    }
    let count = i32::from_ne_bytes(bytes[..4].try_into()?);
    if !(1..=65536).contains(&count) {
        return Err(invalid("invalid process argument count"));
    }
    let mut offset = 4;
    while offset < bytes.len() && bytes[offset] != 0 {
        offset += 1;
    }
    while offset < bytes.len() && bytes[offset] == 0 {
        offset += 1;
    }
    let mut args = Vec::new();
    for _ in 0..count {
        let end = bytes
            .get(offset..)
            .and_then(|tail| tail.iter().position(|b| *b == 0))
            .map(|length| offset + length)
            .ok_or_else(|| invalid("truncated process argument"))?;
        args.push(std::str::from_utf8(&bytes[offset..end])?.to_owned());
        offset = end + 1;
    }
    // Deliberately ignore the environment following argv: it can contain secrets.
    Ok(args)
}

#[cfg(target_os = "macos")]
fn wipe(bytes: &mut [u8]) {
    for byte in bytes {
        // SAFETY: the byte is in this owned buffer. Volatile stores keep the wipe
        // from being deleted as a dead store. The buffer holds another process's
        // environment, which can contain secrets.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Parent, birth time and command name. No executable path, argv or environment.
#[derive(Clone, Debug)]
pub struct Brief {
    pub pid: u32,
    pub parent: u32,
    pub started_us: u64,
    pub name: String,
}

impl Brief {
    pub fn key(&self) -> String {
        process_key(self.pid, self.started_us)
    }
}

#[cfg(target_os = "macos")]
const ZOMBIE: u32 = 5;

/// One `proc_pidinfo` call. A zombie is reported as gone.
#[cfg(target_os = "macos")]
pub fn brief(pid: u32) -> Result<Brief> {
    if pid <= 1 || pid > i32::MAX as u32 {
        return Err(invalid("invalid process ID"));
    }
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>();
    // SAFETY: writable buffer has exactly the size required by PROC_PIDTBSDINFO.
    let result = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size as i32,
        )
    };
    if result != size as i32 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: libproc initialized the full structure, verified above.
    let info = unsafe { info.assume_init() };
    if info.pbi_status == ZOMBIE {
        return Err(invalid("process has exited"));
    }
    let name: Vec<u8> = info
        .pbi_comm
        .iter()
        .take_while(|c| **c != 0)
        .map(|c| *c as u8)
        .collect();
    Ok(Brief {
        pid,
        parent: info.pbi_ppid,
        started_us: info
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbi_start_tvusec),
        name: String::from_utf8_lossy(&name).into_owned(),
    })
}

#[cfg(target_os = "macos")]
pub fn process(pid: u32) -> Result<Process> {
    read_process(pid, true)
}

/// PID, parent, birth time, name, and executable. Does not copy argv or the environment.
#[cfg(target_os = "macos")]
pub fn process_identity(pid: u32) -> Result<Process> {
    read_process(pid, false)
}

#[cfg(target_os = "macos")]
fn read_process(pid: u32, with_argv: bool) -> Result<Process> {
    let brief = brief(pid)?;
    let mut path = vec![0u8; 4096];
    // SAFETY: buffer is writable for its advertised length; libproc reads only this PID.
    let length =
        unsafe { libc::proc_pidpath(pid as i32, path.as_mut_ptr().cast(), path.len() as u32) };
    let executable = if length > 0 {
        let end = path.iter().position(|b| *b == 0).unwrap_or(length as usize);
        PathBuf::from(std::str::from_utf8(&path[..end])?)
    } else {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOENT) {
            return Err(error.into());
        }
        // The program file was deleted or replaced while the process runs: an
        // upgrade does exactly that. The process is still there and is still
        // itself, so it is read all the same, with the path it was started
        // from. That file may be gone; a caller that needs it finds out when
        // it opens it.
        with_procargs(pid, |bytes| Ok(parse_exec_path(bytes)))
            .unwrap_or_default()
            .unwrap_or_default()
    };
    let argv = if with_argv {
        read_argv(pid)?
    } else {
        Vec::new()
    };
    Ok(Process {
        pid,
        parent: brief.parent,
        started_us: brief.started_us,
        name: brief.name,
        executable,
        argv,
    })
}

/// Reads argv through `KERN_PROCARGS2`. A failed read is an error: an empty
/// argv would otherwise replace the saved launch options with nothing.
#[cfg(target_os = "macos")]
fn read_argv(pid: u32) -> Result<Vec<String>> {
    with_procargs(pid, parse_argv)
}

/// Reads a process's `KERN_PROCARGS2` buffer, hands it to `parse`, and wipes
/// it: the buffer also holds the process's environment.
#[cfg(target_os = "macos")]
fn with_procargs<T>(pid: u32, parse: impl FnOnce(&[u8]) -> Result<T>) -> Result<T> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid as i32];
    let mut length = 0usize;
    // SAFETY: size-only sysctl query; mib is valid and no values are changed.
    let size_result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    if size_result != 0 || length == 0 || length > 2 * 1024 * 1024 {
        return Err(invalid("process arguments are unavailable"));
    }
    let mut buffer = vec![0u8; length];
    // SAFETY: mib and byte buffer have valid lengths; no new value is supplied to sysctl.
    let result = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buffer.as_mut_ptr().cast(),
            &mut length,
            std::ptr::null_mut(),
            0,
        )
    };
    let parsed = if result == 0 {
        parse(&buffer[..length.min(buffer.len())])
    } else {
        Err(invalid("process arguments are unavailable"))
    };
    wipe(&mut buffer);
    parsed
}

#[cfg(not(target_os = "macos"))]
pub fn brief(_pid: u32) -> Result<Brief> {
    Err(invalid("native process inspection requires macOS"))
}

#[cfg(not(target_os = "macos"))]
pub fn process(_pid: u32) -> Result<Process> {
    Err(invalid("native process inspection requires macOS"))
}

#[cfg(not(target_os = "macos"))]
pub fn process_identity(pid: u32) -> Result<Process> {
    process(pid)
}

/// One listing of every process: parent links and command names.
#[derive(Default)]
pub struct ProcessTable {
    pub children: std::collections::HashMap<u32, Vec<u32>>,
    pub parent: std::collections::HashMap<u32, u32>,
    pub name: std::collections::HashMap<u32, String>,
}

impl ProcessTable {
    fn insert(&mut self, pid: u32, parent: u32, name: String) {
        self.children.entry(parent).or_default().push(pid);
        self.parent.insert(pid, parent);
        self.name.insert(pid, name);
    }

    /// Pids whose command name is exactly `name`.
    pub fn named(&self, name: &str) -> Vec<u32> {
        let mut pids: Vec<u32> = self
            .name
            .iter()
            .filter(|(_, command)| command.as_str() == name)
            .map(|(pid, _)| *pid)
            .collect();
        pids.sort_unstable();
        pids
    }

    /// True when `ancestor` is `pid` or one of its ancestors.
    pub fn descends_from(&self, pid: u32, ancestor: u32) -> bool {
        let mut current = pid;
        for _ in 0..64 {
            if current == ancestor {
                return true;
            }
            match self.parent.get(&current) {
                Some(next) if *next > 1 && *next != current => current = *next,
                _ => return false,
            }
        }
        false
    }
}

/// Enumerates processes in-process through libproc. No subprocess is spawned.
#[cfg(target_os = "macos")]
pub fn process_table() -> Result<ProcessTable> {
    // SAFETY: a null buffer asks libproc only for the number of pids.
    let estimate = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if estimate <= 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let capacity = (estimate as usize).saturating_add(64);
    let mut pids = vec![0i32; capacity];
    let bytes = (capacity * std::mem::size_of::<i32>()) as i32;
    // SAFETY: the buffer is writable for exactly `bytes` bytes.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if count <= 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut table = ProcessTable::default();
    for pid in pids.into_iter().take(count as usize) {
        if pid <= 1 {
            continue;
        }
        // A process can exit between the listing and this read.
        if let Ok(info) = brief(pid as u32) {
            table.insert(info.pid, info.parent, info.name);
        }
    }
    Ok(table)
}

#[cfg(not(target_os = "macos"))]
pub fn process_table() -> Result<ProcessTable> {
    let text = crate::process::output(
        "/bin/ps",
        &["-axo", "pid=,ppid=,comm="],
        std::time::Duration::from_secs(2),
    )?;
    let mut table = ProcessTable::default();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(pid) = parts.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let Some(parent) = parts.next().and_then(|value| value.parse::<u32>().ok()) else {
            continue;
        };
        let name = parts.next().unwrap_or("");
        let name = name.rsplit('/').next().unwrap_or(name).to_owned();
        table.insert(pid, parent, name);
    }
    Ok(table)
}

/// One process-table read. The value is parent pid to child pids.
pub fn process_tree() -> Result<std::collections::HashMap<u32, Vec<u32>>> {
    Ok(process_table()?.children)
}

/// The shell an agent was started from: its nearest ancestor that is a known
/// shell, or its parent when it was started from some other program.
pub fn shell_ancestor(owner: &Process) -> Result<Process> {
    let mut parent = owner.parent;
    for _ in 0..32 {
        if parent <= 1 {
            break;
        }
        let current = brief(parent)?;
        if is_shell_name(&current.name) {
            return process_identity(parent);
        }
        parent = current.parent;
    }
    process_identity(owner.parent)
}

/// True while the process this key names is running. A zombie or a reused pid is not.
pub fn alive(key: &str) -> bool {
    key_pid(key)
        .and_then(|pid| brief(pid).ok())
        .is_some_and(|process| process.key() == key)
}

/// True when `target_key` is `start_pid` or one of its ancestors.
pub fn has_ancestor_key(start_pid: u32, target_key: &str) -> bool {
    if target_key.is_empty() {
        return false;
    }
    let Ok(mut cur) = brief(start_pid) else {
        return false;
    };
    for _ in 0..32 {
        if cur.key() == target_key {
            return true;
        }
        if cur.parent <= 1 {
            break;
        }
        let Ok(next) = brief(cur.parent) else {
            break;
        };
        cur = next;
    }
    false
}

/// Sends `signal` to the process `key` names, only while that exact process is alive.
#[cfg(unix)]
pub fn signal(key: &str, signal: libc::c_int) -> bool {
    let Some(pid) = key_pid(key) else {
        return false;
    };
    if !alive(key) {
        return false;
    }
    // SAFETY: the pid is in range and was just matched to its birth time, so the
    // signal cannot reach an unrelated process that reused the number.
    unsafe { libc::kill(pid as i32, signal) == 0 }
}

/// Sends `signal` to the process group led by `key`, with the same identity check.
#[cfg(unix)]
pub fn signal_group(key: &str, signal: libc::c_int) -> bool {
    let Some(pid) = key_pid(key) else {
        return false;
    };
    if !alive(key) {
        return false;
    }
    // SAFETY: as in `signal`; a negative pid addresses the group this verified
    // process leads, never group 0 or -1 because `key_pid` rejects pids below 2.
    unsafe { libc::kill(-(pid as i32), signal) == 0 }
}

/// Whether the caller runs in the same terminal session as this pane's root process.
#[cfg(unix)]
pub fn shares_terminal_session(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: getsid reads the session ID and has no pointer arguments.
    let (own, other) = unsafe { (libc::getsid(0), libc::getsid(pid)) };
    own > 0 && own == other
}

/// The controlling terminal of this process, read from its own descriptors.
#[cfg(unix)]
pub fn own_tty() -> Option<String> {
    for descriptor in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        let mut buf = [0 as libc::c_char; 1024];
        // SAFETY: buf is a writable 1024-byte buffer and the descriptor belongs to this process.
        let rc = unsafe { libc::ttyname_r(descriptor, buf.as_mut_ptr(), buf.len()) };
        if rc != 0 {
            continue;
        }
        // SAFETY: ttyname_r wrote a trailing NUL into buf on success.
        let text = unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }
            .to_str()
            .ok()
            .map(str::trim)
            .filter(|text| !text.is_empty());
        if let Some(text) = text {
            return Some(text.to_owned());
        }
    }
    None
}

#[cfg(not(unix))]
pub fn own_tty() -> Option<String> {
    None
}
