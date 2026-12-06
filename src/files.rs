//! Bounded reads, atomic private configuration writes, and cheap cache writes.
use crate::{FaultKind, Result, fault, invalid};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);
pub const MAX_JSON: u64 = 8 * 1024 * 1024;

pub struct Lock {
    _file: std::fs::File,
}
impl Lock {
    pub fn acquire(path: &Path) -> Result<Self> {
        Self::open(path, libc::LOCK_EX | libc::LOCK_NB)
    }

    /// Wait for a short read-modify-write transaction to finish.
    pub(crate) fn exclusive(path: &Path) -> Result<Self> {
        Self::open(path, libc::LOCK_EX)
    }

    #[cfg(unix)]
    fn open(path: &Path, operation: libc::c_int) -> Result<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let parent = path.parent().ok_or_else(|| invalid("lock has no parent"))?;
        private_dir(parent)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)?;
        // SAFETY: flock operates on an owned descriptor and is released on close.
        while unsafe { libc::flock(file.as_raw_fd(), operation) } != 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            if error.kind() == std::io::ErrorKind::WouldBlock {
                return Err(fault(
                    FaultKind::Busy,
                    format!("{} is held by another Graveyard process", path.display()),
                ));
            }
            return Err(error.into());
        }
        Ok(Self { _file: file })
    }
    #[cfg(not(unix))]
    fn open(_path: &Path, _operation: libc::c_int) -> Result<Self> {
        Err(invalid("file locking currently requires a Unix platform"))
    }
}
#[cfg(unix)]
impl Drop for Lock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        // SAFETY: explicit unlock before closing ensures concurrent fork() children
        // in other threads cannot briefly keep the flock held past Drop.
        unsafe {
            libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Creates `path` and its parents, private to this account.
pub fn private_dir(path: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    Ok(())
}

/// True for a regular file this account may execute.
pub fn is_executable(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// The first executable named `name` in an absolute PATH entry.
pub fn find_program(name: &str) -> Option<std::path::PathBuf> {
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .filter(|entry| entry.is_absolute())
            .map(|entry| entry.join(name))
            .find(|candidate| is_executable(candidate))
    })
}

pub fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(invalid(format!(
            "{} exceeds the {} byte limit",
            path.display(),
            limit
        )));
    }
    Ok(bytes)
}

/// Replaces a derivable cache file. Readers never see a partial file.
///
/// Unlike [`atomic_write`] this does not flush to the device: the content can be
/// rebuilt, and a watcher rewriting it every pass must not force disk flushes.
/// Returns `false` when the file already held exactly these bytes.
pub fn write_cache(path: &Path, bytes: &[u8]) -> Result<bool> {
    if fs::read(path).is_ok_and(|current| current == bytes) {
        return Ok(false);
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid("file has no parent directory"))?;
    private_dir(parent)?;
    let temporary = parent.join(format!(
        ".graveyard-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let written = options
        .open(&temporary)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| fs::rename(&temporary, path));
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(true)
}

/// Removes temporary files a killed writer left behind in `folder`.
pub fn sweep_temporaries(folder: &Path, older_than: std::time::Duration) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with(".graveyard-") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= older_than);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// The last `limit` bytes of a file, or all of it when it is shorter.
pub fn read_tail(path: &Path, limit: u64) -> Result<Vec<u8>> {
    use std::io::{Seek, SeekFrom};
    let mut file = fs::File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(limit)))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Adds `line` to a file only this account can read, creating it if needed.
///
/// The line goes down in one write, so two processes that finish together do
/// not interleave. A file that already holds `limit` bytes is left as it is.
/// A symbolic link in its place is refused.
pub fn append_private(path: &Path, line: &[u8], limit: u64) -> Result<()> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(invalid(format!("{} is not a regular file", path.display())));
    }
    if meta.len() < limit {
        file.write_all(line)?;
    }
    Ok(())
}

pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| invalid("file has no parent directory"))?;
    fs::create_dir_all(parent)?;
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(invalid(format!(
            "refusing to replace symlink: {}",
            path.display()
        )));
    }
    let temporary = parent.join(format!(
        ".graveyard-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut created = false;
    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        created = true;
        file.write_all(bytes)?;
        file.sync_all()?;
        if let Ok(metadata) = path.metadata() {
            file.set_permissions(metadata.permissions())?;
        }
        fs::rename(&temporary, path)?;
        std::fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() && created {
        let _ = fs::remove_file(&temporary);
    }
    result
}
