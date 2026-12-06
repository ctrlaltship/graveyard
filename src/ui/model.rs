//! What the sidebar shows: one row per coordinator Graveyard launched.
//!
//! [`collect`] reads the store, the session hosts, the viewports and the process
//! table. [`classify`] turns those facts into a status and is pure, so the rule
//! for "who is waiting on me" is tested without any process running.

use crate::acpee::Subagent;
use crate::activity::{self, Activity, Turn};
use crate::handoff::seats;
use crate::lifecycle::{Binding, Phase};
use crate::runtime::{self, Launch, PtyMeta, ViewportBinding};
use crate::sessions::{Agent, Store};
use crate::terminal::Surface;
use crate::{capture, enroll, native};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use uuid::Uuid;

/// A helper an agent starts with itself, such as an MCP server, is not a tool
/// run. Anything born this soon after the agent is treated as a helper.
const HELPER_WINDOW_US: u64 = 15_000_000;
/// A session with no agent yet is "starting" for this long, then "exited".
const STARTING_SECS: i64 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// The agent finished its turn or asked for something. It needs the person.
    Waiting,
    /// The agent is in a turn or running a tool.
    Working,
    /// The agent is running. Its harness does not report turns and no tool is running.
    Idle,
    /// A launch or a resume is under way.
    Starting,
    /// Something went wrong and needs a person. The conversation is kept.
    Failed,
    /// The agent exited. Its pane holds a shell.
    Exited,
    /// Saved and not running. It can be resumed.
    Saved,
}

impl Status {
    pub const fn needs_attention(self) -> bool {
        matches!(self, Self::Waiting | Self::Failed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Viewport {
    pub slot: String,
    /// The pane showing it, when the inventory has seen that pane.
    pub terminal: Option<Uuid>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Coordinator {
    pub key: String,
    pub agent: Agent,
    pub project: String,
    pub cwd: PathBuf,
    pub branch: Option<String>,
    pub status: Status,
    pub detail: String,
    /// Unix seconds when the current status began, when that is known.
    pub since: Option<i64>,
    pub session_id: Option<String>,
    pub viewport: Option<Viewport>,
    /// A session host is running for it.
    pub running: bool,
    pub created_at: i64,
    pub workers: Vec<Subagent>,
    /// The agents that hold a conversation in this session's thread, from
    /// earlier hand-overs.
    pub held_by: Vec<Agent>,
}

/// The notice for a watcher that has not reported. The sidebar restarts the
/// watcher by itself and shows this only when that did not help.
/// It has to fit one line of a narrow pane.
pub const WATCHER_DOWN: &str = "watcher is not running";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub coordinators: Vec<Coordinator>,
    /// Problems the person should know about, shown under the title.
    pub notices: Vec<String>,
}

impl Snapshot {
    pub(super) fn matching(&self, filter: &str) -> Vec<&Coordinator> {
        let query = filter.trim().to_lowercase();
        self.coordinators
            .iter()
            .filter(|coordinator| {
                query.is_empty()
                    || coordinator.project.to_lowercase().contains(&query)
                    || coordinator.agent.name().contains(&query)
                    || coordinator.detail.to_lowercase().contains(&query)
                    || coordinator
                        .branch
                        .as_deref()
                        .is_some_and(|branch| branch.to_lowercase().contains(&query))
                    || coordinator
                        .session_id
                        .as_deref()
                        .is_some_and(|id| id.to_lowercase().contains(&query))
            })
            .collect()
    }

    pub fn find(&self, key: &str) -> Option<&Coordinator> {
        self.coordinators.iter().find(|c| c.key == key)
    }

    pub fn waiting(&self) -> usize {
        self.coordinators
            .iter()
            .filter(|c| c.status == Status::Waiting)
            .count()
    }

    /// Open viewports in slot order: the first is slot 1.
    pub fn slots(&self) -> Vec<&Coordinator> {
        let mut shown: Vec<&Coordinator> = self
            .coordinators
            .iter()
            .filter(|c| c.viewport.is_some())
            .collect();
        shown.sort_by(|a, b| {
            let slot = |c: &Coordinator| c.viewport.as_ref().map(|v| v.slot.clone());
            slot(a).cmp(&slot(b))
        });
        shown
    }
}

/// The facts a status is decided from.
#[derive(Clone, Debug, Default)]
pub struct Facts<'a> {
    pub phase: Option<Phase>,
    pub reason: &'a str,
    pub host_alive: bool,
    /// Seconds since the session host started.
    pub host_age_secs: i64,
    pub agent_running: bool,
    pub agent: Option<Agent>,
    /// What the agent's own hooks last said, when they postdate the agent's start.
    pub activity: Option<&'a Activity>,
    /// A command the agent is running right now.
    pub tool: Option<&'a str>,
    /// The agent the session is being handed to, while that is under way.
    pub handing_to: Option<Agent>,
}

/// Status, the one-line detail under the name, and when the status began.
pub fn classify(facts: &Facts<'_>) -> (Status, String, Option<i64>) {
    if facts.phase == Some(Phase::Attention) {
        return (Status::Failed, facts.reason.to_owned(), None);
    }
    let claimed = || match facts.handing_to {
        Some(agent) => format!("handing to {}", agent.name()),
        None => "resuming".to_owned(),
    };
    if !facts.host_alive {
        return match facts.phase {
            Some(Phase::Claim) => (Status::Starting, claimed(), None),
            Some(Phase::Active | Phase::Retry) => (Status::Saved, "saved".into(), None),
            _ => (Status::Exited, String::new(), None),
        };
    }
    if facts.phase == Some(Phase::Claim) {
        return (Status::Starting, claimed(), None);
    }
    if !facts.agent_running {
        return if facts.phase.is_none() && facts.host_age_secs < STARTING_SECS {
            (Status::Starting, "starting".into(), None)
        } else {
            (Status::Exited, "agent exited".into(), None)
        };
    }
    let running = |tool: &str| format!("running {tool}");
    let Some(reported) = facts
        .activity
        .filter(|_| facts.agent.is_some_and(activity::reports_turns))
    else {
        // This harness does not say when a turn ends, so a quiet agent is only
        // "idle": the sidebar never claims it is waiting without evidence.
        return match facts.tool {
            Some(tool) => (Status::Working, running(tool), None),
            None => (Status::Idle, String::new(), None),
        };
    };
    match (reported.turn, facts.tool) {
        // A tool running after a stop or a prompt for permission means the turn went on.
        (_, Some(tool)) => (Status::Working, running(tool), Some(reported.since)),
        (Turn::Working, None) => (Status::Working, "thinking".into(), Some(reported.since)),
        (Turn::Waiting, None) => (Status::Waiting, "your turn".into(), Some(reported.since)),
        (Turn::Blocked, None) => {
            let detail = if reported.note.is_empty() {
                "needs your answer".to_owned()
            } else {
                reported.note.clone()
            };
            (Status::Waiting, detail, Some(reported.since))
        }
    }
}

fn project_name(cwd: &Path) -> String {
    cwd.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| cwd.to_string_lossy().into_owned())
}

/// Programs an agent keeps around for itself. They are not a tool it is running.
/// Claude Code restarts `caffeinate` every few minutes to keep the Mac awake.
fn is_helper(name: &str) -> bool {
    matches!(name, "caffeinate" | "acpee")
}

/// The newest command an agent started after its own startup helpers.
fn running_tool(agent: &native::Process, children: &HashMap<u32, Vec<u32>>) -> Option<String> {
    let cutoff = agent.started_us.saturating_add(HELPER_WINDOW_US);
    let mut newest: Option<(u64, String)> = None;
    let mut consider = |pid: u32| {
        let Ok(child) = native::brief(pid) else {
            return;
        };
        if child.started_us < cutoff {
            return;
        }
        // A shell wrapper is not the tool; what it runs is.
        let named = if native::is_shell_name(&child.name) {
            children
                .get(&pid)
                .into_iter()
                .flatten()
                .filter_map(|grandchild| native::brief(*grandchild).ok())
                .max_by_key(|grandchild| grandchild.started_us)
                .map(|grandchild| grandchild.name)
        } else {
            Some(child.name.clone())
        };
        if let Some(name) =
            named.filter(|name| !name.is_empty() && name != &agent.name && !is_helper(name))
            && newest.as_ref().is_none_or(|(at, _)| child.started_us > *at)
        {
            newest = Some((child.started_us, name));
        }
    };
    for pid in children.get(&agent.pid).into_iter().flatten() {
        consider(*pid);
    }
    newest.map(|(_, name)| name)
}

fn viewport_for(
    key: &str,
    viewports: &[ViewportBinding],
    surfaces: &[Surface],
) -> Option<Viewport> {
    let viewport = viewports
        .iter()
        .find(|viewport| viewport.pty_id.eq_ignore_ascii_case(key))?;
    let terminal = super::panes::pane_of(viewport, surfaces);
    Some(Viewport {
        slot: viewport.slot_id.clone(),
        terminal,
    })
}

/// Builds the sidebar's view of every coordinator. `surfaces` is the latest
/// pane inventory, or empty when none has been taken yet.
pub fn collect(store: &Store, surfaces: &[Surface], with_workers: bool) -> Snapshot {
    let mut snapshot = collect_coordinators(
        store,
        surfaces,
        &runtime::list_live_viewports(&store.directory),
    );
    if with_workers {
        let binary = crate::acpee::find();
        for row in snapshot.coordinators.iter_mut().filter(|row| row.running) {
            row.workers = crate::acpee::read_workers_with(
                binary.as_deref(),
                &store.directory,
                &row.key,
                &|| false,
            )
            .unwrap_or_default();
        }
    }
    snapshot
}

pub(super) fn collect_coordinators(
    store: &Store,
    surfaces: &[Surface],
    viewports: &[ViewportBinding],
) -> Snapshot {
    let state_dir = &store.directory;
    let enrolled = enroll::list(state_dir);
    let mut snapshot = Snapshot::default();
    let (bindings, unreadable) = store.bindings_checked().unwrap_or_default();
    if !unreadable.is_empty() {
        snapshot.notices.push(format!(
            "{} saved session(s) could not be read; see graveyard status",
            unreadable.len()
        ));
    }
    let watcher_alive = store
        .health_status()
        .ok()
        .and_then(|health| health.get("watcher.process").cloned())
        .is_some_and(|key| native::alive(&key));
    if !watcher_alive && !enrolled.is_empty() {
        snapshot.notices.push(WATCHER_DOWN.into());
    }
    if enrolled.is_empty() {
        return snapshot;
    }
    let bindings: HashMap<String, Binding> = bindings
        .into_iter()
        .map(|binding| (binding.session.terminal_key.clone(), binding))
        .collect();
    let hosts: HashMap<String, PtyMeta> = runtime::list_live_ptys(state_dir)
        .into_iter()
        .map(|meta| (meta.pty_id.clone(), meta))
        .collect();
    let children = if hosts.is_empty() {
        HashMap::new()
    } else {
        native::process_tree().unwrap_or_default()
    };
    let now = activity::now();
    for key in &enrolled {
        let host = hosts.get(key);
        let binding = bindings.get(key);
        if host.is_none() && binding.is_none_or(|b| b.phase == Phase::Retired) {
            continue;
        }
        let launch = Launch::load(state_dir, key);
        let found = host.and_then(|meta| {
            capture::find_agent(meta.child_pid, &children, capture::inspect_process)
        });
        let Some(agent) = found
            .as_ref()
            .map(|(agent, _)| *agent)
            .or_else(|| launch.as_ref().map(|launch| launch.agent))
            .or_else(|| binding.map(|binding| binding.session.agent))
        else {
            continue;
        };
        let cwd = host
            .map(|meta| meta.cwd.clone())
            .filter(|cwd| !cwd.as_os_str().is_empty())
            .or_else(|| launch.as_ref().map(|launch| launch.cwd.clone()))
            .or_else(|| binding.map(|binding| binding.session.cwd.clone()))
            .unwrap_or_else(|| PathBuf::from("/"));
        let process = found.as_ref().map(|(_, process)| process);
        let reported = activity::load(state_dir, key).filter(|reported| {
            // A record older than the running agent belongs to an earlier run.
            process.is_some_and(|p| {
                reported.since.saturating_add(1) >= (p.started_us / 1_000_000) as i64
            })
        });
        let tool = process.and_then(|process| running_tool(process, &children));
        let (status, detail, since) = classify(&Facts {
            phase: binding.map(|binding| binding.phase),
            reason: binding.map_or("", |binding| binding.reason.as_str()),
            host_alive: host.is_some(),
            host_age_secs: host.map_or(0, |meta| now.saturating_sub(meta.created_at)),
            agent_running: process.is_some(),
            agent: Some(agent),
            activity: reported.as_ref(),
            tool: tool.as_deref(),
            handing_to: binding
                .filter(|binding| binding.phase == Phase::Claim)
                .and_then(|_| store.successor(key).ok().flatten())
                .map(|successor| successor.agent),
        });
        snapshot.coordinators.push(Coordinator {
            key: key.clone(),
            agent,
            project: project_name(&cwd),
            branch: super::git::branch(&cwd),
            cwd,
            status,
            detail,
            since,
            session_id: binding.map(|binding| binding.session.session_id.to_string()),
            viewport: viewport_for(key, viewports, surfaces),
            running: host.is_some(),
            created_at: launch
                .as_ref()
                .map(|launch| launch.created_at)
                .or_else(|| host.map(|meta| meta.created_at))
                .or_else(|| binding.map(|binding| binding.changed_at))
                .unwrap_or(0),
            workers: Vec::new(),
            held_by: runtime::coordinator_dir(state_dir, key)
                .map(|dir| seats::holders(&dir))
                .unwrap_or_default(),
        });
    }
    // Launch order. It does not change when a status does, so rows never jump.
    snapshot.coordinators.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.key.cmp(&b.key))
    });
    snapshot
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn live(agent: Agent) -> Facts<'static> {
        Facts {
            phase: Some(Phase::Active),
            host_alive: true,
            host_age_secs: 600,
            agent_running: true,
            agent: Some(agent),
            ..Facts::default()
        }
    }

    fn activity(turn: Turn, note: &str) -> Activity {
        Activity {
            turn,
            since: 1_000,
            note: note.into(),
        }
    }

    #[test]
    fn a_thinking_agent_is_working_not_waiting() {
        let reported = activity(Turn::Working, "");
        let facts = Facts {
            activity: Some(&reported),
            ..live(Agent::Claude)
        };
        assert_eq!(
            classify(&facts),
            (Status::Working, "thinking".into(), Some(1_000))
        );
    }

    #[test]
    fn a_finished_turn_is_waiting_with_its_start_time() {
        let reported = activity(Turn::Waiting, "");
        let facts = Facts {
            activity: Some(&reported),
            ..live(Agent::Claude)
        };
        assert_eq!(
            classify(&facts),
            (Status::Waiting, "your turn".into(), Some(1_000))
        );
        let blocked = activity(Turn::Blocked, "Claude needs your permission to use Bash");
        let facts = Facts {
            activity: Some(&blocked),
            ..live(Agent::Claude)
        };
        assert_eq!(classify(&facts).0, Status::Waiting);
        assert!(classify(&facts).1.contains("permission"));
    }

    #[test]
    fn a_running_tool_overrides_a_stale_waiting_report() {
        let reported = activity(Turn::Blocked, "");
        let facts = Facts {
            activity: Some(&reported),
            tool: Some("cargo"),
            ..live(Agent::Claude)
        };
        assert_eq!(classify(&facts).0, Status::Working);
        assert_eq!(classify(&facts).1, "running cargo");
    }

    #[test]
    fn a_harness_without_turn_reports_is_never_called_waiting() {
        let reported = activity(Turn::Waiting, "");
        let quiet = Facts {
            activity: Some(&reported),
            ..live(Agent::Opencode)
        };
        assert_eq!(classify(&quiet).0, Status::Idle);
        // Codex reports the end of a turn. Nothing is recorded for it until
        // it has done so once, and without a record it is only idle.
        assert_eq!(classify(&live(Agent::Codex)).0, Status::Idle);
        let finished = Facts {
            activity: Some(&reported),
            ..live(Agent::Codex)
        };
        assert_eq!(classify(&finished).0, Status::Waiting);
        let busy = Facts {
            tool: Some("rg"),
            ..live(Agent::Grok)
        };
        assert_eq!(
            classify(&busy),
            (Status::Working, "running rg".into(), None)
        );
    }

    #[test]
    fn saved_failed_and_exited_sessions() {
        let failed = Facts {
            phase: Some(Phase::Attention),
            reason: "Working directory is missing.",
            ..Facts::default()
        };
        assert_eq!(classify(&failed).0, Status::Failed);
        let saved = Facts {
            phase: Some(Phase::Active),
            ..Facts::default()
        };
        assert_eq!(classify(&saved).0, Status::Saved);
        let resuming = Facts {
            phase: Some(Phase::Claim),
            host_alive: true,
            ..Facts::default()
        };
        assert_eq!(classify(&resuming).0, Status::Starting);
        let starting = Facts {
            host_alive: true,
            host_age_secs: 3,
            ..Facts::default()
        };
        assert_eq!(classify(&starting).0, Status::Starting);
        let exited = Facts {
            phase: Some(Phase::Retired),
            host_alive: true,
            host_age_secs: 600,
            ..Facts::default()
        };
        assert_eq!(classify(&exited).0, Status::Exited);
    }
}
