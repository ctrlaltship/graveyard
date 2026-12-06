//! The grid-slot registry shared by sidebars and their detachable viewport clients.
use super::{unix_now, valid_pty_id};
use crate::{Result, files, invalid, native};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Stored in a viewport record to tell its client to exit.
const CLOSE_SENTINEL: &str = "CLOSE";
/// A viewport record is trusted this long before its client has registered.
const VIEWPORT_GRACE_SECS: i64 = 6;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewportBinding {
    pub slot_id: String,
    pub pty_id: String,
    pub attach_pid: u32,
    /// `pid:birth` of the viewport client. Empty until it registers.
    #[serde(default)]
    pub attach_key: String,
    /// The sidebar that created the grid slot. Older viewports recorded only a tty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sidebar_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<Uuid>,
    pub viewport_tty: String,
    pub updated_at: i64,
}

impl ViewportBinding {
    pub(crate) fn client_alive(&self) -> bool {
        if self.attach_key.is_empty() {
            self.attach_pid > 1
                && native::brief(self.attach_pid).is_ok_and(|client| client.name == "graveyard")
        } else {
            native::alive(&self.attach_key)
        }
    }
}

fn viewports_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("viewports")
}

pub(super) fn valid_slot_id(slot_id: &str) -> Result<&str> {
    if slot_id.is_empty()
        || slot_id.len() > 64
        || !slot_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(invalid("invalid viewport slot id"));
    }
    Ok(slot_id)
}

fn viewport_path(state_dir: &Path, slot_id: &str) -> PathBuf {
    viewports_dir(state_dir).join(format!("{slot_id}.json"))
}

/// Viewports whose client is running or was reserved moments ago.
pub fn list_live_viewports(state_dir: &Path) -> Vec<ViewportBinding> {
    let Ok(entries) = fs::read_dir(viewports_dir(state_dir)) else {
        return Vec::new();
    };
    let now = unix_now();
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(slot) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| valid_slot_id(stem).is_ok())
        else {
            continue;
        };
        let Some(viewport) = files::read(&path, 65_536)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<ViewportBinding>(&bytes).ok())
            .filter(|viewport| viewport.slot_id == slot)
        else {
            continue;
        };
        let recent = (now - viewport.updated_at).abs() <= VIEWPORT_GRACE_SECS;
        let alive = viewport.client_alive();
        let reserved = viewport.attach_pid == 0 && recent;
        if viewport.pty_id != CLOSE_SENTINEL && (alive || reserved) {
            out.push(viewport);
        } else if !alive
            && !recent
            && let Ok(_lock) = registry_lock(state_dir)
            && read_viewport(state_dir, slot)
                .is_ok_and(|current| current.as_ref() == Some(&viewport))
        {
            let _ = fs::remove_file(&path);
        }
    }
    out.sort_by(|a, b| a.slot_id.cmp(&b.slot_id));
    out
}

/// True when a running viewport client shows `pty_id`. A slot that is only
/// reserved, for a pane whose client has not started, does not count.
pub fn is_shown(state_dir: &Path, pty_id: &str) -> bool {
    list_live_viewports(state_dir)
        .iter()
        .any(|viewport| viewport.pty_id.eq_ignore_ascii_case(pty_id) && viewport.client_alive())
}

fn registry_lock(state_dir: &Path) -> Result<files::Lock> {
    files::Lock::exclusive(&viewports_dir(state_dir).join("registry.lock"))
}

fn read_viewport(state_dir: &Path, slot: &str) -> Result<Option<ViewportBinding>> {
    let path = viewport_path(state_dir, valid_slot_id(slot)?);
    let bytes = match files::read(&path, 65_536) {
        Ok(bytes) => bytes,
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    let binding: ViewportBinding = serde_json::from_slice(&bytes)?;
    if binding.slot_id != slot {
        return Err(invalid("viewport identity does not match its slot"));
    }
    Ok(Some(binding))
}

/// An owned pane can arrive after it was hidden, retargeted or cancelled. Claim only
/// the reservation that still belongs to this sidebar and follow its current target.
pub(super) fn register(state_dir: &Path, client: &mut ViewportBinding) -> Result<bool> {
    let _lock = registry_lock(state_dir)?;
    let reserved = read_viewport(state_dir, &client.slot_id)?;
    if client.sidebar_id != reserved.as_ref().and_then(|binding| binding.sidebar_id) {
        return Ok(false);
    }
    if let Some(binding) = reserved {
        if binding.pty_id == CLOSE_SENTINEL {
            return Ok(false);
        }
        if binding.client_alive() {
            return Err(invalid("viewport already has a client"));
        }
        client.pane_id = binding.pane_id;
        client.pty_id = binding.pty_id;
    }
    write_viewport(state_dir, client)?;
    Ok(true)
}

pub(crate) fn bind_pane(state_dir: &Path, slot: &str, pane: Uuid) -> Result<()> {
    let _lock = registry_lock(state_dir)?;
    if let Some(mut binding) = read_viewport(state_dir, slot)? {
        binding.pane_id = Some(pane);
        write_viewport(state_dir, &binding)?;
    }
    Ok(())
}

pub(super) fn unregister(state_dir: &Path, client: &ViewportBinding) {
    if let Ok(_lock) = registry_lock(state_dir)
        && let Ok(Some(binding)) = read_viewport(state_dir, &client.slot_id)
        && binding.attach_key == client.attach_key
    {
        let _ = fs::remove_file(viewport_path(state_dir, &client.slot_id));
    }
}

/// What a viewport client should do next, read from its record.
pub(crate) enum ViewportTarget {
    Show(String),
    Close,
}

pub(crate) fn viewport_target(state_dir: &Path, slot_id: &str) -> Option<ViewportTarget> {
    let viewport = read_viewport(state_dir, slot_id).ok()??;
    Some(if viewport.pty_id == CLOSE_SENTINEL {
        ViewportTarget::Close
    } else {
        ViewportTarget::Show(viewport.pty_id)
    })
}

/// Writes a viewport record and wakes its client so the change shows at once.
fn write_viewport(state_dir: &Path, binding: &ViewportBinding) -> Result<()> {
    valid_slot_id(&binding.slot_id)?;
    files::write_cache(
        &viewport_path(state_dir, &binding.slot_id),
        &serde_json::to_vec(binding)?,
    )?;
    if !binding.attach_key.is_empty()
        && native::key_pid(&binding.attach_key) != Some(std::process::id())
    {
        // The client's handler only interrupts its poll; the default action is to ignore.
        native::signal(&binding.attach_key, libc::SIGWINCH);
    }
    Ok(())
}

fn set_target(state_dir: &Path, mut binding: ViewportBinding, target: &str) -> Result<()> {
    binding.pty_id = target.to_owned();
    binding.updated_at = unix_now();
    write_viewport(state_dir, &binding)
}

fn open_slot(state_dir: &Path, slot: &str) -> Result<ViewportBinding> {
    read_viewport(state_dir, slot)?
        .filter(|binding| binding.pty_id != CLOSE_SENTINEL)
        .ok_or_else(|| invalid("viewport is no longer open"))
}

/// If a move failed, restore the previous target only while the same request is current.
pub(super) fn revert_move(
    state_dir: &Path,
    slot: &str,
    requested: &str,
    original: &str,
) -> Result<()> {
    let _lock = registry_lock(state_dir)?;
    if let Some(binding) = read_viewport(state_dir, slot)?
        && binding.pty_id == requested
    {
        set_target(state_dir, binding, original)?;
    }
    Ok(())
}

/// Points an open viewport at another session. The session it showed keeps running.
pub fn reassign_viewport(state_dir: &Path, slot_id: &str, pty_id: &str) -> Result<()> {
    let _lock = registry_lock(state_dir)?;
    set_target(
        state_dir,
        open_slot(state_dir, slot_id)?,
        &valid_pty_id(pty_id)?,
    )
}

/// Tells one viewport client to exit. Its session keeps running.
pub fn close_viewport(state_dir: &Path, slot_id: &str) -> Result<()> {
    let _lock = registry_lock(state_dir)?;
    if let Some(binding) = read_viewport(state_dir, slot_id)? {
        set_target(state_dir, binding, CLOSE_SENTINEL)?;
    }
    Ok(())
}

/// Exchanges the sessions two open viewports show.
pub fn swap_viewports(state_dir: &Path, slot_a: &str, slot_b: &str) -> Result<()> {
    if slot_a == slot_b {
        return Ok(());
    }
    let _lock = registry_lock(state_dir)?;
    let a = open_slot(state_dir, slot_a)?;
    let b = open_slot(state_dir, slot_b)?;
    set_target(state_dir, a.clone(), &b.pty_id)?;
    if let Err(error) = set_target(state_dir, b, &a.pty_id) {
        write_viewport(state_dir, &a)?;
        return Err(error);
    }
    Ok(())
}

/// Closes every viewport. Sessions keep running. Returns how many were told to close.
pub fn close_all_viewports(state_dir: &Path) -> Result<usize> {
    let mut closed = 0;
    for viewport in list_live_viewports(state_dir) {
        close_viewport(state_dir, &viewport.slot_id)?;
        closed += 1;
    }
    Ok(closed)
}

/// Closes the viewports showing `pty_id`. The session keeps running.
pub fn detach_pty(state_dir: &Path, pty_id: &str) -> Result<usize> {
    let mut closed = 0;
    for viewport in list_live_viewports(state_dir) {
        if viewport.pty_id.eq_ignore_ascii_case(pty_id) {
            close_viewport(state_dir, &viewport.slot_id)?;
            closed += 1;
        }
    }
    Ok(closed)
}

/// Reserves a viewport slot for a pane that is about to start its client.
pub fn reserve_viewport(
    state_dir: &Path,
    slot_id: &str,
    pty_id: &str,
    sidebar_id: Uuid,
) -> Result<()> {
    let _lock = registry_lock(state_dir)?;
    if read_viewport(state_dir, slot_id)?.is_some() {
        return Err(invalid("viewport slot is already reserved"));
    }
    write_viewport(
        state_dir,
        &ViewportBinding {
            slot_id: slot_id.to_owned(),
            pty_id: valid_pty_id(pty_id)?,
            attach_pid: 0,
            attach_key: String::new(),
            sidebar_id: Some(sidebar_id),
            pane_id: None,
            viewport_tty: String::new(),
            updated_at: unix_now(),
        },
    )
}

/// The command a terminal pane runs to show a session.
pub fn attach_command(
    exe: &Path,
    state_dir: &Path,
    pty_id: &str,
    slot_id: &str,
    sidebar_id: Uuid,
) -> Result<Vec<String>> {
    let path_arg = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| invalid("an attach path is not valid UTF-8"))
    };
    Ok(vec![
        path_arg(exe)?,
        "--state-dir".into(),
        path_arg(state_dir)?,
        "attach".into(),
        "--pty".into(),
        pty_id.into(),
        "--slot".into(),
        slot_id.into(),
        "--sidebar".into(),
        sidebar_id.to_string(),
    ])
}
