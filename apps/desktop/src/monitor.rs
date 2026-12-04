//! Monitoring of running VMs from the notification area (backlog item 17).
//!
//! Pure logic, on every platform: what the tray icon lists (each running
//! VM, with the agent session driving it, if any) and which notifications a
//! change of the supervisor state raises (an agent asks for a VM, an agent
//! session becomes active on a VM, a VM starts inside an agent session).
//! The native icon is in `tray.rs` (Windows only).
//!
//! Viewing an agent's VM is always allowed: the live console is read-only
//! until the user takes control (`SetInputOwner`), which the supervisor
//! audits and records in the session report.

use std::collections::{BTreeMap, BTreeSet};

use lightvm_proto::{SessionId, SessionState, VmId, VmState, ipc::SessionRequestId};

use crate::service::ServiceState;

/// The agent session driving a VM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentUse {
    pub session_id: SessionId,
    pub client_name: String,
    /// The agent has keyboard and mouse (the user only watches).
    pub has_input: bool,
    pub paused: bool,
}

/// A VM listed by the tray icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorEntry {
    pub vm_id: VmId,
    pub name: String,
    pub state: VmState,
    pub agent: Option<AgentUse>,
}

impl MonitorEntry {
    /// Menu line: name, then who drives it.
    pub fn label(&self) -> String {
        let state = match self.state {
            VmState::Starting => " (starting)",
            VmState::Stopping => " (stopping)",
            _ => "",
        };
        match &self.agent {
            None => format!("{}{state}", self.name),
            Some(a) => {
                let who = plain(&a.client_name, 40);
                let mode = if a.paused {
                    "paused"
                } else if a.has_input {
                    "has control"
                } else {
                    "you have control"
                };
                format!("{}{state} \u{2014} agent {who}, {mode}", self.name)
            }
        }
    }
}

/// What the tray icon shows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// VMs that are starting, running or stopping, in the Dashboard order.
    pub entries: Vec<MonitorEntry>,
    /// Session requests waiting for the user.
    pub pending_requests: usize,
}

impl Snapshot {
    pub fn from_state(state: &ServiceState) -> Self {
        let agents = &state.agents;
        let entries = state
            .vms
            .iter()
            .filter(|v| shown(v.state))
            .map(|v| {
                let session = agents
                    .input_session(v.vm_id)
                    .or_else(|| agents.live().find(|s| s.vm_id == v.vm_id));
                MonitorEntry {
                    vm_id: v.vm_id,
                    name: v.name.as_str().to_owned(),
                    state: v.state,
                    agent: session.map(|s| AgentUse {
                        session_id: s.session_id,
                        client_name: s.client_name.clone(),
                        has_input: agents.agent_has_input(v.vm_id),
                        paused: s.state == SessionState::Paused,
                    }),
                }
            })
            .collect();
        Self {
            entries,
            pending_requests: agents.requests.len(),
        }
    }

    /// Tooltip of the icon (Windows truncates it at 127 characters).
    pub fn tooltip(&self) -> String {
        let running = self.entries.len();
        let by_agents = self.entries.iter().filter(|e| e.agent.is_some()).count();
        let mut t = match (running, by_agents) {
            (0, _) => "LightVM: no VM running".to_owned(),
            (1, 0) => "LightVM: 1 VM running".to_owned(),
            (1, _) => "LightVM: 1 VM running, used by an agent".to_owned(),
            (n, 0) => format!("LightVM: {n} VMs running"),
            (n, a) => format!("LightVM: {n} VMs running, {a} used by agents"),
        };
        if self.pending_requests > 0 {
            t.push_str(&format!(
                "\n{} agent request{} waiting",
                self.pending_requests,
                if self.pending_requests == 1 { "" } else { "s" }
            ));
        }
        t
    }

    /// The VM a double click on the icon opens: the only running VM, else
    /// the first one driven by an agent; `None` opens the Dashboard.
    pub fn default_target(&self) -> Option<VmId> {
        if let [only] = self.entries.as_slice() {
            return Some(only.vm_id);
        }
        self.entries
            .iter()
            .find(|e| e.agent.is_some())
            .map(|e| e.vm_id)
    }
}

fn shown(state: VmState) -> bool {
    matches!(
        state,
        VmState::Starting | VmState::Running | VmState::Stopping
    )
}

/// Where a click on a notification or a menu line leads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Live console of the VM.
    Console(VmId),
    /// AI Workspace page (pending requests).
    Agents,
    /// Dashboard.
    Dashboard,
}

/// A notification to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub title: String,
    pub body: String,
    pub target: Target,
}

/// Turns changes of the supervisor state into notifications.
///
/// The first update only records what exists: a running app restarted or
/// reconnected does not repeat old notifications.
#[derive(Debug, Default)]
pub struct Notifier {
    primed: bool,
    requests: BTreeSet<SessionRequestId>,
    /// Active or paused sessions, with their VM.
    sessions: BTreeMap<SessionId, VmId>,
    /// VMs starting or running.
    running: BTreeSet<VmId>,
}

impl Notifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, state: &ServiceState) -> Vec<Notice> {
        let agents = &state.agents;
        let requests: BTreeSet<_> = agents.requests.iter().map(|r| r.request_id).collect();
        let sessions: BTreeMap<_, _> = agents.live().map(|s| (s.session_id, s.vm_id)).collect();
        let running: BTreeSet<_> = state
            .vms
            .iter()
            .filter(|v| matches!(v.state, VmState::Starting | VmState::Running))
            .map(|v| v.vm_id)
            .collect();
        let name = |vm: VmId| {
            state
                .vms
                .iter()
                .find(|v| v.vm_id == vm)
                .map_or_else(|| "a VM".to_owned(), |v| v.name.as_str().to_owned())
        };
        let mut out = Vec::new();
        if self.primed {
            for r in agents
                .requests
                .iter()
                .filter(|r| !self.requests.contains(&r.request_id))
            {
                out.push(Notice {
                    title: format!("Agent {} asks to use a VM", plain(&r.client_name, 40)),
                    body: format!("{}\nOpen LightVM to allow or deny.", plain(&r.purpose, 120)),
                    target: Target::Agents,
                });
            }
            for s in agents
                .live()
                .filter(|s| !self.sessions.contains_key(&s.session_id))
            {
                out.push(Notice {
                    title: format!(
                        "Agent {} is using {}",
                        plain(&s.client_name, 40),
                        name(s.vm_id)
                    ),
                    body: "Click to watch.".to_owned(),
                    target: Target::Console(s.vm_id),
                });
            }
            for vm in running.difference(&self.running) {
                // A VM started inside a session that was already there.
                if let Some(s) = agents
                    .live()
                    .find(|s| s.vm_id == *vm && self.sessions.contains_key(&s.session_id))
                {
                    out.push(Notice {
                        title: format!("Agent {} started {}", plain(&s.client_name, 40), name(*vm)),
                        body: "Click to watch.".to_owned(),
                        target: Target::Console(*vm),
                    });
                }
            }
        }
        self.primed = state.connected;
        self.requests = requests;
        self.sessions = sessions;
        self.running = running;
        out
    }
}

/// Text from an agent on one line, without control characters, bounded.
fn plain(s: &str, max: usize) -> String {
    let mut t: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect();
    if s.chars().count() > max {
        t.push('\u{2026}');
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_one_bounded_line() {
        assert_eq!(plain("a\nb\tc", 10), "a b c");
        assert_eq!(plain("abcdef", 3), "abc\u{2026}");
    }
}
