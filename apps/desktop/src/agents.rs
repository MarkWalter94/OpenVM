//! Agents page (the AI Workspace) and agent session indicator (F4, F5;
//! ROADMAP 7.3, 9, 10 F4/F5).
//!
//! - AI Workspace: the session running now at the top (objective, what the
//!   agent did so far as recorded by the supervisor, its latest screenshot
//!   only when the user asks for it), then the requests, the access switch
//!   and the session history ([`crate::reports`]).
//! - Agent access switch (off at every supervisor start, turned on again by
//!   the app when the user left it on, ADR-0040), with what turning it on
//!   allows, and the state of the pairing file the app keeps up to date
//!   while it is on ([`crate::pairing`]).
//! - Pending session requests: client name and purpose as plain text, what
//!   the agent asks for; [`quick_approval_ui`], the one-click Allow / Deny
//!   dialog shown on any page; the full approval form ("Customize…")
//!   choosing exactly one VM, capabilities with plain explanations (the
//!   ones that can lose work marked), duration, limits, lease, input
//!   handover; denial.
//! - Sessions: VM, client, state, time left, limits used, input owner;
//!   pause/resume, input control, revocation (confirmed by the app), detail
//!   page with objective, limits, the session report (F5) and the session
//!   events seen by the app.
//! - [`banner_ui`]: indicator on every page (full screen console included)
//!   while a session is live, with Pause, Revoke, Take control and the
//!   Emergency Stop always reachable.
//! - Unattended access (standing grant, ADR-0039): the live grant (VM,
//!   expected client, expiry, sessions approved automatically, last
//!   activity, suspension) with Revoke and Confirm, or the creation form
//!   ([`StandingForm`]: every capability offered, none that can lose work
//!   preselected, 1/3/7 days) with the summary of what changes and its
//!   confirmation; [`standing_banner_ui`], its own indicator on every page,
//!   and [`standing_notice_ui`], the notice at start.
//!
//! The views execute nothing: they return an [`AgentAction`]. Nothing the
//! agent sends is interpreted: client name and purpose are labels, never
//! links or markup. The approval form has no text field.

use std::collections::{BTreeMap, BTreeSet};

use egui::WidgetType;
use lightvm_proto::ipc::{
    AGENT_DEFAULT_QUOTAS, SessionApproval, SessionInfo, SessionRequestId, SessionRequestInfo,
    VmSummary,
};
use lightvm_proto::{
    Capability, Quotas, SessionId, SessionState, StandingGrant, StandingGrantId,
    StandingGrantState, StandingRevokeCause, UtcTimestamp, VmId,
};
use serde::{Deserialize, Serialize};

use crate::service::{
    AgentOp, RequestStatus, ServiceState, StandingFile, StandingOp, termination_text,
};
use crate::theme::{self, Tone};

/// Title of the Agents page.
pub const TITLE: &str = "AI Workspace";

/// Description under the Agents title.
pub const DESCRIPTION: &str = "Agents use one VM at a time, only after you allow it.";

/// What turning agent access on allows (shown next to the switch).
pub const ACCESS_HELP: &str = "Turning it off ends agent sessions. VMs keep running.";

/// Margin before the expiry of the pairing file at which the app writes a
/// new one (the credential is valid 10 minutes).
pub const PAIRING_REFRESH_MS: i64 = 5 * 60 * 1000;

/// Capabilities offered in the approval form and in the unattended access
/// form: capability, plain explanation, the action can lose unsaved work
/// in the guest. Network endpoints and the guest Tools capabilities follow
/// the VM's settings ([`INTEGRATIONS`]).
pub const OFFERED: [(Capability, &str, bool); 10] = [
    (Capability::VmList, "See the VM in the list", false),
    (Capability::VmStatus, "See the VM state", false),
    (Capability::VmScreenshot, "Take screenshots", false),
    (Capability::VmInput, "Use keyboard and mouse", false),
    (Capability::VmStart, "Start the VM", false),
    (Capability::VmStop, "Stop the VM", true),
    (Capability::VmReset, "Reset the VM", true),
    (Capability::VmSnapshot, "Create baselines (VM off)", false),
    (Capability::VmRestore, "Restore baselines (VM off)", true),
    (Capability::VmLogs, "Read logs", false),
];

/// Guest Tools capabilities, offered when the VM's settings allow them
/// (shared folders are offered one by one): capability and plain
/// explanation.
pub const INTEGRATIONS: [(Capability, &str); 5] = [
    (Capability::GuestExec, "Run commands in the guest"),
    (Capability::Clipboard, "Use the guest clipboard"),
    (Capability::FilesTransfer, "Transfer files"),
    (Capability::UiInspect, "Read guest app controls"),
    (Capability::UiAct, "Use guest app controls"),
];

/// Plain explanation of a capability.
pub fn capability_text(c: Capability) -> &'static str {
    if let Some((_, t, _)) = OFFERED.iter().find(|(x, _, _)| *x == c) {
        return t;
    }
    if let Some((_, t)) = INTEGRATIONS.iter().find(|(x, _)| *x == c) {
        return t;
    }
    match c {
        Capability::NetworkEndpoints => "Reach the allowed network endpoints",
        Capability::ShareRead => "Read shared folders",
        Capability::ShareWrite => "Write shared folders",
        Capability::Usb => "Use USB devices",
        _ => c.as_str(),
    }
}

/// The capability can lose unsaved work in the guest.
pub fn capability_dangerous(c: Capability) -> bool {
    OFFERED.iter().any(|(x, _, d)| *x == c && *d)
}

/// Session durations offered: seconds and label.
pub const DURATIONS: [(u32, &str); 4] = [
    (15 * 60, "15 min"),
    (60 * 60, "1 hour"),
    (4 * 60 * 60, "4 hours"),
    (8 * 60 * 60, "8 hours"),
];

/// Lease lengths offered: milliseconds and label.
pub const LEASES: [(u32, &str); 3] = [(10_000, "10 s"), (5_000, "5 s"), (3_000, "3 s")];

/// Lifetimes of an unattended access offered: seconds and label (at most
/// [`lightvm_proto::MAX_STANDING_GRANT_S`]).
pub const STANDING_DURATIONS: [(u32, &str); 3] = [
    (86_400, "1 day"),
    (3 * 86_400, "3 days"),
    (lightvm_proto::MAX_STANDING_GRANT_S, "7 days"),
];

/// What an unattended access changes compared with a session approved by
/// hand: shown before it is created.
pub const STANDING_CHANGES: [&str; 4] = [
    "Sessions start without asking you, only for what is ticked.",
    "It lasts across LightVM restarts, up to 7 days.",
    "The VM keeps running between sessions.",
    "Any program running as you could use this access.",
];

/// Creation form of the unattended access (standing grant, ADR-0039).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandingForm {
    /// The single VM.
    pub vm: Option<VmId>,
    /// Capabilities a session may receive.
    pub caps: BTreeSet<Capability>,
    /// Network endpoints of the VM a session may receive.
    pub endpoints: BTreeSet<String>,
    /// Named Tools shares.
    pub tools: lightvm_proto::ToolGrant,
    /// Limits of each session.
    pub quotas: QuotaPreset,
    /// Lease of each session in milliseconds.
    pub lease_ms: u32,
    /// Hand keyboard and mouse to each session at once.
    pub give_input: bool,
    /// Lifetime in seconds.
    pub duration_s: u32,
    /// Expected client name (empty: any).
    pub client_name: String,
    /// Second step: the summary with the confirmation.
    pub reviewing: bool,
    /// The user confirmed the summary.
    pub understood: bool,
    /// The creation was sent.
    pub sent: bool,
}

impl StandingForm {
    /// Form with the VM preselected only if the catalog has exactly one,
    /// and only list, status and screenshots ticked: nothing that can lose
    /// work, no guest Tools capability, no endpoint.
    pub fn new(vms: &[VmSummary]) -> Self {
        Self {
            vm: (vms.len() == 1).then(|| vms[0].vm_id),
            caps: [
                Capability::VmList,
                Capability::VmStatus,
                Capability::VmScreenshot,
            ]
            .into(),
            endpoints: BTreeSet::new(),
            tools: Default::default(),
            quotas: QuotaPreset::Standard,
            lease_ms: LEASES[0].0,
            give_input: false,
            duration_s: STANDING_DURATIONS[0].0,
            client_name: String::new(),
            reviewing: false,
            understood: false,
            sent: false,
        }
    }

    /// Expected client name, if one was given.
    pub fn client(&self) -> Option<String> {
        let c = self.client_name.trim();
        (!c.is_empty()).then(|| c.to_owned())
    }

    /// What is granted, once the form is complete (the confirmation is not
    /// part of it).
    pub fn spec(&self) -> Option<lightvm_proto::StandingGrantSpec> {
        let vm_id = self.vm?;
        let mut caps: lightvm_proto::CapabilitySet = self.caps.iter().copied().collect();
        caps.remove(&Capability::NetworkEndpoints);
        if !self.endpoints.is_empty() {
            caps.insert(Capability::NetworkEndpoints);
        }
        if caps.is_empty() {
            return None;
        }
        Some(lightvm_proto::StandingGrantSpec {
            vm_id,
            capabilities: caps,
            tools: self.tools.clone(),
            network_endpoints: self.endpoints.iter().cloned().collect(),
            quotas: match self.quotas {
                QuotaPreset::Standard => None,
                q => Some(q.quotas()),
            },
            lease_ms: (self.lease_ms != LEASES[0].0).then_some(self.lease_ms),
            give_input: self.give_input && self.caps.contains(&Capability::VmInput),
            duration_s: self.duration_s,
            client_name: self.client(),
        })
    }
}

/// Quota level of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaPreset {
    /// For a short check.
    Small,
    /// The supervisor's default.
    Standard,
    /// For a long task.
    Large,
}

impl QuotaPreset {
    /// All levels, in order.
    pub const ALL: [Self; 3] = [Self::Small, Self::Standard, Self::Large];

    /// Visible name.
    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "Small",
            Self::Standard => "Standard",
            Self::Large => "Large",
        }
    }

    /// Quotas of the level.
    pub fn quotas(self) -> Quotas {
        match self {
            Self::Small => Quotas {
                max_operations: 1_000,
                max_input_events: 20_000,
                max_screenshots: 200,
                max_screenshot_bytes: 4 * 1024 * 1024,
                max_queued_operations: 4,
            },
            Self::Standard => AGENT_DEFAULT_QUOTAS,
            Self::Large => Quotas {
                max_operations: 50_000,
                max_input_events: 1_000_000,
                max_screenshots: 10_000,
                max_screenshot_bytes: lightvm_proto::ipc::AGENT_MAX_SCREENSHOT_BYTES,
                max_queued_operations: 8,
            },
        }
    }

    /// One line on what the level allows.
    pub fn description(self) -> String {
        let q = self.quotas();
        format!(
            "{} operations, {} input events, {} screenshots",
            thousands(u64::from(q.max_operations)),
            thousands(u64::from(q.max_input_events)),
            thousands(u64::from(q.max_screenshots)),
        )
    }
}

/// Number with thousands separators: `10,000`.
pub fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Approval form of a session request (no text field).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApproveForm {
    /// Request reviewed.
    pub request_id: SessionRequestId,
    /// The single VM of the session.
    pub vm: Option<VmId>,
    /// Capabilities granted.
    pub caps: BTreeSet<Capability>,
    /// Duration in seconds.
    pub duration_s: u32,
    /// Limits.
    pub quotas: QuotaPreset,
    /// Lease in milliseconds.
    pub lease_ms: u32,
    /// Hand keyboard and mouse to the agent at once.
    pub give_input: bool,
    /// Network endpoints of the VM granted (normalized names, ADR-0033).
    pub endpoints: BTreeSet<String>,
    /// Named Tools shares approved for this session.
    pub tools: lightvm_proto::ToolGrant,
    /// The approval was sent.
    pub sent: bool,
}

/// VM of a one-click approval: the single known VM the agent asked for,
/// else the only VM of the catalog; `None` when the user must choose.
pub fn quick_vm(req: &SessionRequestInfo, vms: &[VmSummary]) -> Option<VmId> {
    let known = known_requested(req, vms);
    if known.len() == 1 {
        Some(known[0])
    } else if vms.len() == 1 {
        Some(vms[0].vm_id)
    } else {
        None
    }
}

/// VMs offered in the one-click approval when [`quick_vm`] finds none: the
/// known VMs the agent asked for, or every VM of the catalog.
pub fn quick_vm_choices(req: &SessionRequestInfo, vms: &[VmSummary]) -> Vec<VmId> {
    let known = known_requested(req, vms);
    if known.len() > 1 {
        known
    } else {
        vms.iter().map(|v| v.vm_id).collect()
    }
}

fn known_requested(req: &SessionRequestInfo, vms: &[VmSummary]) -> Vec<VmId> {
    req.requested_vms
        .iter()
        .copied()
        .filter(|id| vms.iter().any(|v| v.vm_id == *id))
        .collect()
}

/// The approval form of a one-click approval on `vm`: everything the agent
/// asked for that the VM offers ([`ApproveForm::apply_requested`]: guest
/// Tools, shared folders and network endpoints included), plus what was
/// last allowed on that VM ([`RememberedGrant`]), keyboard and mouse
/// handed over at once when the agent may type. Customize narrows it.
pub fn quick_form(
    req: &SessionRequestInfo,
    vms: &[VmSummary],
    vm: Option<VmId>,
    remembered: &RememberedGrants,
) -> ApproveForm {
    let mut f = ApproveForm::new(req, vms);
    f.vm = vm;
    f.give_input = f.caps.contains(&Capability::VmInput);
    f.apply_remembered(remembered, vms);
    f.apply_requested(req, vms);
    f
}

/// Shared folders named in the request: the MCP server appends them to the
/// purpose as ` [shares requested: src, out (write)]`; name and whether
/// writing was asked.
pub fn requested_shares(purpose: &str) -> Vec<(String, bool)> {
    const TAG: &str = "[shares requested: ";
    let Some(list) = purpose
        .rfind(TAG)
        .map(|i| &purpose[i + TAG.len()..])
        .and_then(|s| s.strip_suffix(']'))
    else {
        return Vec::new();
    };
    list.split(", ")
        .filter_map(|s| {
            let (name, write) = match s.strip_suffix(" (write)") {
                Some(n) => (n, true),
                None => (s, false),
            };
            lightvm_proto::valid_tool_name(name).then(|| (name.to_owned(), write))
        })
        .collect()
}

/// Access last allowed to agents on each VM, kept in the UI settings.
pub type RememberedGrants = BTreeMap<VmId, RememberedGrant>;

/// No remembered access (default of [`AgentsEnv`]).
static NO_REMEMBERED: RememberedGrants = BTreeMap::new();

/// What the user last allowed an agent on a VM: offered again, already
/// ticked, at the next request for that VM (one-click approval included),
/// so the same access does not have to be chosen every time. Network
/// endpoints are not kept: they belong to each request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RememberedGrant {
    /// Capabilities allowed (guest Tools included).
    pub capabilities: BTreeSet<Capability>,
    /// Shared folders allowed.
    pub tools: lightvm_proto::ToolGrant,
    /// Keyboard and mouse handed over at once.
    pub give_input: bool,
    /// Duration chosen, in seconds.
    pub duration_s: u32,
}

impl RememberedGrant {
    /// What an approval allows, to remember.
    pub fn of(a: &SessionApproval) -> Self {
        Self {
            capabilities: a
                .capabilities
                .iter()
                .copied()
                .filter(|c| *c != Capability::NetworkEndpoints)
                .collect(),
            tools: a.tools.clone(),
            give_input: a.give_input,
            duration_s: a.duration_s,
        }
    }
}

/// What the agent asked for and the approval does not grant (what the VM
/// does not offer: guest Tools off in its settings, unknown shared folders
/// or endpoints), in plain words; empty when nothing is left out.
pub fn not_granted_text(req: &SessionRequestInfo, f: &ApproveForm) -> String {
    let mut parts: Vec<String> = req
        .requested_capabilities
        .iter()
        .filter(|c| {
            !f.caps.contains(c)
                && !matches!(
                    **c,
                    Capability::NetworkEndpoints | Capability::ShareRead | Capability::ShareWrite
                )
        })
        .map(|c| {
            // "Reset the VM" → "reset the VM".
            let t = capability_text(*c);
            let mut chars = t.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_lowercase().chain(chars).collect()
            })
        })
        .collect();
    let shares: Vec<String> = requested_shares(&req.purpose)
        .into_iter()
        .filter(|(n, w)| f.tools.shares.get(n).is_none_or(|g| *w && !g))
        .map(|(n, w)| if w { format!("{n} (write)") } else { n })
        .collect();
    if !shares.is_empty() {
        parts.push(format!("shared folders {}", shares.join(", ")));
    }
    let endpoints: Vec<&str> = req
        .requested_endpoints
        .iter()
        .filter(|e| !f.endpoints.contains(&endpoint_key(e)))
        .map(String::as_str)
        .collect();
    if !endpoints.is_empty() {
        parts.push(format!("network endpoints {}", endpoints.join(", ")));
    }
    parts.join("; ")
}

/// Endpoint name as [`lightvm_proto::NetworkEndpoint::key`] normalizes it.
fn endpoint_key(name: &str) -> String {
    name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase()
}

impl ApproveForm {
    /// Form for `req`: the VM preselected only if the agent asked for exactly
    /// one known VM; the capabilities it asked for that cannot lose work (or
    /// list, status and screenshots), never the ones that can.
    pub fn new(req: &SessionRequestInfo, vms: &[VmSummary]) -> Self {
        let known = known_requested(req, vms);
        let vm = (known.len() == 1).then(|| known[0]);
        let mut caps: BTreeSet<Capability> = req
            .requested_capabilities
            .iter()
            .copied()
            .filter(|c| OFFERED.iter().any(|(x, _, d)| x == c && !d))
            .collect();
        if caps.is_empty() {
            caps = [
                Capability::VmList,
                Capability::VmStatus,
                Capability::VmScreenshot,
            ]
            .into();
        }
        caps.insert(Capability::VmList);
        caps.insert(Capability::VmStatus);
        Self {
            request_id: req.request_id,
            vm,
            caps,
            duration_s: DURATIONS[1].0,
            quotas: QuotaPreset::Standard,
            lease_ms: LEASES[0].0,
            give_input: false,
            endpoints: BTreeSet::new(),
            tools: Default::default(),
            sent: false,
        }
    }

    /// Ticks everything `req` asks for that the chosen VM offers today: its
    /// capabilities (those that can lose work too), the guest Tools its
    /// settings allow, the shared folders named in the request (writing
    /// where asked and the folder is writable) and the network endpoints it
    /// names. Nothing is taken away from the form.
    pub fn apply_requested(&mut self, req: &SessionRequestInfo, vms: &[VmSummary]) {
        use lightvm_proto::Capability::*;
        let Some(v) = self.vm.and_then(|id| vms.iter().find(|v| v.vm_id == id)) else {
            return;
        };
        let tools = Some(&v.config.tools).filter(|t| t.enabled);
        if let Some(t) = tools {
            for (name, write) in requested_shares(&req.purpose) {
                if let Some(s) = t.shares.iter().find(|s| s.name == name) {
                    let w = self.tools.shares.entry(name).or_insert(false);
                    *w |= write && s.writable;
                }
            }
        }
        if !self.tools.shares.is_empty() {
            self.caps.insert(ShareRead);
        }
        if self.tools.shares.values().any(|w| *w) {
            self.caps.insert(ShareWrite);
        }
        let offered = |c: Capability| match c {
            GuestExec => tools.is_some_and(|t| t.guest_exec),
            Clipboard => tools.is_some_and(|t| t.clipboard),
            FilesTransfer => tools.is_some_and(|t| t.files_transfer),
            UiInspect => tools.is_some_and(|t| t.ui_inspect),
            UiAct => tools.is_some_and(|t| t.ui_act),
            _ => OFFERED.iter().any(|(x, _, _)| *x == c),
        };
        self.caps.extend(
            req.requested_capabilities
                .iter()
                .copied()
                .filter(|c| offered(*c)),
        );
        if self.caps.contains(&UiAct) {
            self.caps.insert(UiInspect);
            self.caps.insert(VmInput);
        }
        self.give_input |= self.caps.contains(&VmInput);
        if v.config.network != lightvm_proto::NetworkProfile::Offline {
            for e in &req.requested_endpoints {
                let key = endpoint_key(e);
                if v.config.endpoints.iter().any(|x| x.key() == key) {
                    self.endpoints.insert(key);
                }
            }
        }
    }

    /// Ticks again what was last allowed on the chosen VM, as far as the
    /// VM still offers it today (guest Tools and shared folders follow its
    /// current settings). Nothing is taken away from the form.
    pub fn apply_remembered(&mut self, remembered: &RememberedGrants, vms: &[VmSummary]) {
        use lightvm_proto::Capability::*;
        let Some(vm) = self.vm else {
            return;
        };
        let Some(g) = remembered.get(&vm) else {
            return;
        };
        let tools = vms
            .iter()
            .find(|v| v.vm_id == vm)
            .map(|v| &v.config.tools)
            .filter(|t| t.enabled);
        // Shared folders that still exist (write only where still writable).
        if let Some(t) = tools {
            for (name, write) in &g.tools.shares {
                if let Some(s) = t.shares.iter().find(|s| &s.name == name) {
                    self.tools.shares.insert(name.clone(), *write && s.writable);
                }
            }
            self.tools.usb_devices.extend(
                g.tools
                    .usb_devices
                    .iter()
                    .filter(|d| t.usb_devices.contains(*d))
                    .cloned(),
            );
        }
        let offered = |c: Capability| match c {
            NetworkEndpoints => false,
            GuestExec => tools.is_some_and(|t| t.guest_exec),
            Clipboard => tools.is_some_and(|t| t.clipboard),
            FilesTransfer => tools.is_some_and(|t| t.files_transfer),
            UiInspect => tools.is_some_and(|t| t.ui_inspect),
            UiAct => tools.is_some_and(|t| t.ui_act),
            Usb => !self.tools.usb_devices.is_empty(),
            ShareRead => !self.tools.shares.is_empty(),
            ShareWrite => self.tools.shares.values().any(|w| *w),
            _ => OFFERED.iter().any(|(x, _, _)| *x == c),
        };
        self.caps
            .extend(g.capabilities.iter().copied().filter(|c| offered(*c)));
        if self.caps.contains(&UiAct) {
            self.caps.insert(UiInspect);
            self.caps.insert(VmInput);
        }
        self.give_input |= g.give_input && self.caps.contains(&VmInput);
        if DURATIONS.iter().any(|(s, _)| *s == g.duration_s) {
            self.duration_s = g.duration_s;
        }
    }

    /// The approval, once the form is complete.
    pub fn approval(&self) -> Option<SessionApproval> {
        let vm_id = self.vm?;
        if self.caps.is_empty() {
            return None;
        }
        // ADR-0033: `network.endpoints` exactly when endpoints are ticked.
        let mut caps: lightvm_proto::CapabilitySet = self.caps.iter().copied().collect();
        caps.remove(&Capability::NetworkEndpoints);
        if !self.endpoints.is_empty() {
            caps.insert(Capability::NetworkEndpoints);
        }
        let quotas = match self.quotas {
            QuotaPreset::Standard => None,
            q => Some(q.quotas()),
        };
        Some(SessionApproval {
            tools: self.tools.clone(),
            vm_id,
            capabilities: caps,
            duration_s: self.duration_s,
            quotas,
            lease_ms: (self.lease_ms != LEASES[0].0).then_some(self.lease_ms),
            give_input: self.give_input && self.caps.contains(&Capability::VmInput),
            network_endpoints: self.endpoints.iter().cloned().collect(),
        })
    }
}

/// Choice made on the Agents page, its session page or the indicator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentAction {
    /// Agent access on or off.
    SetAccess(bool),
    /// Show the one-click approval of a request again (after "Later").
    QuickAllow(SessionRequestId),
    /// Open the approval form of a request.
    Review(SessionRequestId),
    /// Close the approval form.
    CancelReview,
    /// Approve a request.
    Approve(SessionRequestId, SessionApproval),
    /// Deny a request.
    Deny(SessionRequestId),
    /// Pause a session.
    Pause(SessionId),
    /// Resume a session.
    Resume(SessionId),
    /// Ask to revoke a session (confirmation dialog).
    Revoke(SessionId),
    /// Take keyboard and mouse back.
    TakeInput(VmId),
    /// Hand keyboard and mouse to a session.
    GiveInput(VmId, SessionId),
    /// Open the session page.
    Details(SessionId),
    /// Back to the Agents page.
    Back,
    /// Go to the Agents page (from the indicator).
    Open,
    /// Emergency Stop.
    EmergencyStop,
    /// Re-read access, requests, sessions and reports.
    Refresh,
    /// Read another page of the events of a report (offset).
    EventsPage(SessionId, u32),
    /// Show a stored screenshot of a report (read on demand).
    ShowShot(SessionId, u32),
    /// Hide the screenshot shown on the session page.
    HideShot,
    /// Show (`Some`) or hide the latest screenshot of a live session in the
    /// AI Workspace.
    WatchScreen(Option<SessionId>),
    /// Open the verdict dialog.
    Verdict(SessionId),
    /// Open the automatic check dialog.
    Verify(SessionId),
    /// Open the export dialog.
    Export(SessionId),
    /// Open the report deletion dialog.
    DeleteReport(SessionId),
    /// Open the creation form of the unattended access.
    CreateStanding,
    /// Close the creation form of the unattended access.
    CancelStanding,
    /// Create the unattended access.
    SubmitStanding(Box<lightvm_proto::StandingGrantSpec>),
    /// Ask to revoke the unattended access (confirmation dialog).
    RevokeStanding(StandingGrantId),
    /// Confirm a suspended unattended access again.
    ConfirmStanding(StandingGrantId),
}

/// A screenshot of a report the user asked to see, and its texture once
/// read and decoded.
#[derive(Clone, Copy)]
pub struct Shown<'a> {
    /// Session.
    pub session_id: SessionId,
    /// Screenshot index in the report.
    pub shot: u32,
    /// Texture, once the screenshot is read.
    pub texture: Option<&'a egui::TextureHandle>,
}

impl std::fmt::Debug for Shown<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shown")
            .field("session_id", &self.session_id)
            .field("shot", &self.shot)
            .field("texture", &self.texture.map(egui::TextureHandle::id))
            .finish()
    }
}

/// What the Agents views need besides the supervisor state.
#[derive(Clone, Copy, Debug)]
pub struct AgentsEnv<'a> {
    /// Supervisor state.
    pub state: &'a ServiceState,
    /// Supervisor connected.
    pub active: bool,
    /// Current instant (fixed in tests).
    pub now: UtcTimestamp,
    /// Screenshot shown on the session page.
    pub shown: Option<Shown<'a>>,
    /// Live session whose latest screenshot the AI Workspace shows.
    pub watch: Option<SessionId>,
    /// That screenshot, once its index is known.
    pub watch_shot: Option<Shown<'a>>,
    /// Access last allowed on each VM, ticked again in the approvals.
    pub remembered: &'a RememberedGrants,
}

impl<'a> AgentsEnv<'a> {
    /// Environment without screenshots or remembered access.
    pub fn new(state: &'a ServiceState, active: bool, now: UtcTimestamp) -> Self {
        Self {
            state,
            active,
            now,
            shown: None,
            watch: None,
            watch_shot: None,
            remembered: &NO_REMEMBERED,
        }
    }

    /// Name of a VM of the catalog.
    pub fn vm_name(&self, id: VmId) -> String {
        self.state
            .vm(id)
            .map_or_else(|| "a deleted VM".into(), |v| v.name.as_str().to_owned())
    }

    /// A control of this kind is waiting for the supervisor.
    fn control_pending(&self, f: impl Fn(AgentOp) -> bool) -> bool {
        self.state
            .agents
            .control
            .as_ref()
            .is_some_and(|c| c.status.is_pending() && f(c.op))
    }
}

/// Time left until `until`, readable: `52 min left`, `1 h 05 min left`.
pub fn time_left(now: UtcTimestamp, until: UtcTimestamp) -> String {
    let Ok(ms) = u64::try_from(until.millis_since(now)) else {
        return "time is up".into();
    };
    if ms == 0 {
        return "time is up".into();
    }
    let s = ms.div_ceil(1000);
    if s < 60 {
        format!("{s} s left")
    } else if s < 3600 {
        format!("{} min left", s.div_ceil(60))
    } else {
        let m = s.div_ceil(60);
        format!("{} h {:02} min left", m / 60, m % 60)
    }
}

/// Countdown `m:ss` until `until` (requests).
fn countdown(now: UtcTimestamp, until: UtcTimestamp) -> String {
    let s = u64::try_from(until.millis_since(now))
        .unwrap_or(0)
        .div_ceil(1000);
    format!("{}:{:02}", s / 60, s % 60)
}

/// Clock time, to the second: `10:05:12 UTC`.
pub fn clock(t: UtcTimestamp) -> String {
    let s = t.to_string();
    s.get(11..19)
        .map_or_else(|| s.clone(), |h| format!("{h} UTC"))
}

fn state_pill(ui: &mut egui::Ui, s: &SessionInfo) {
    match s.state {
        SessionState::Active => theme::pill(ui, "Active", Tone::Positive),
        SessionState::Paused => theme::pill(ui, "Paused", Tone::Warning),
        SessionState::Terminated => theme::pill(ui, "Ended", Tone::Neutral),
    };
}

/// A button with its accessible `name` and an optional `hover` text (empty:
/// none).
fn button(ui: &mut egui::Ui, enabled: bool, b: egui::Button<'_>, name: &str, hover: &str) -> bool {
    let mut r = ui.add_enabled(enabled, b);
    if !hover.is_empty() {
        r = r.on_hover_text(hover).on_disabled_hover_text(hover);
    }
    theme::accessible_name(&r, WidgetType::Button, name);
    r.clicked()
}

fn small(ui: &mut egui::Ui, text: &str) {
    let p = theme::Palette::of(ui);
    ui.add(egui::Label::new(egui::RichText::new(text).small().color(p.text_weak)).wrap());
}

/// AI Workspace: the session running now, requests, agent access and
/// pairing, session history.
pub fn agents_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    form: &mut Option<ApproveForm>,
    standing_form: &mut Option<StandingForm>,
) -> Option<AgentAction> {
    let mut choice = None;
    let st = &env.state.agents;
    theme::page_header(ui, TITLE, DESCRIPTION, |ui| {
        if ui
            .add_enabled(env.active, egui::Button::new("Refresh"))
            .clicked()
        {
            choice = Some(AgentAction::Refresh);
        }
    });
    if let Some(e) = &st.error {
        theme::notice(ui, &e.message, Tone::Warning);
        ui.add_space(10.0);
    }
    if let Some(c) = &st.control
        && let RequestStatus::Failed(f) = &c.status
    {
        theme::notice(ui, &control_error(c.op, f), Tone::Danger);
        ui.add_space(10.0);
    }
    if let Some(a) = &env.state.reports.action
        && let crate::service::ReportOp::Delete(_) = a.op
        && let RequestStatus::Done(_) = a.status
    {
        theme::notice(ui, "Report deleted.", Tone::Positive);
        ui.add_space(10.0);
    }

    theme::group_title(ui, "Current session");
    let live: Vec<&SessionInfo> = st.live().collect();
    theme::card(ui, |ui| {
        if live.is_empty() {
            crate::empty_state(ui, "No agent session is active.", "One session at a time.");
            return;
        }
        for (i, s) in live.iter().enumerate() {
            if i > 0 {
                theme::divider(ui);
            }
            ui.push_id(("session", s.session_id), |ui| {
                workspace_session(ui, env, s, &mut choice);
            });
        }
    });

    ui.add_space(14.0);
    theme::group_title(ui, "Session requests");
    theme::card(ui, |ui| {
        if st.requests.is_empty() {
            crate::empty_state(
                ui,
                "No session requests.",
                if st.access == Some(true) {
                    "Agent requests appear here."
                } else {
                    "Turn on Agent access to get requests."
                },
            );
            return;
        }
        for (i, r) in st.requests.iter().enumerate() {
            if i > 0 {
                theme::divider(ui);
            }
            ui.push_id(("request", r.request_id), |ui| {
                request_ui(ui, env, r, form, &mut choice);
            });
        }
    });

    ui.add_space(14.0);
    theme::group_title(ui, "Agent access");
    theme::card(ui, |ui| access_ui(ui, env, &mut choice));

    ui.add_space(14.0);
    theme::group_title(ui, "Unattended access");
    theme::card(ui, |ui| standing_ui(ui, env, standing_form, &mut choice));

    ui.add_space(14.0);
    theme::group_title(ui, "Session history");
    theme::card(ui, |ui| crate::reports::history_ui(ui, env, &mut choice));
    choice
}

/// Readable outcome of a failed control.
pub fn control_error(op: AgentOp, f: &crate::service::Failure) -> String {
    let what = match op {
        AgentOp::SetAccess(true) => "Agent access was not turned on",
        AgentOp::SetAccess(false) => "Agent access was not turned off",
        AgentOp::Deny(_) => "The request was not denied",
        AgentOp::Pause(_) => "The session was not paused",
        AgentOp::Resume(_) => "The session was not resumed",
        AgentOp::Revoke(_) => "The session was not revoked",
        AgentOp::InputOwner(_, lightvm_proto::ipc::InputOwner::User) => {
            "Control was not taken back"
        }
        AgentOp::InputOwner(..) => "Control was not given to the agent",
    };
    format!("{what}: {}", f.message)
}

fn access_ui(ui: &mut egui::Ui, env: &AgentsEnv<'_>, choice: &mut Option<AgentAction>) {
    let st = &env.state.agents;
    theme::row(ui, "Agent access", Some(ACCESS_HELP), |ui| {
        let pending = env.control_pending(|op| matches!(op, AgentOp::SetAccess(_)));
        let mut on = st.access == Some(true);
        let r = ui.add_enabled(
            env.active && st.access.is_some() && !pending,
            egui::Checkbox::new(&mut on, "Allow agent requests"),
        );
        if r.changed() {
            *choice = Some(AgentAction::SetAccess(on));
        }
        let (text, tone) = match st.access {
            None => ("Loading\u{2026}", Tone::Neutral),
            Some(true) => ("On", Tone::Warning),
            Some(false) => ("Off", Tone::Neutral),
        };
        theme::status(ui, text, tone);
        if st.standing.live().is_some() {
            small(ui, "Unattended access works even when this is off.");
        }
        small(
            ui,
            "LightVM cannot limit what the agent app does outside LightVM.",
        );
    });
    theme::divider(ui);
    theme::row(ui, "Connection", None, |ui| {
        if st.standing.live().is_some() {
            // The file holds the unattended access credential: the app
            // never replaces it.
            small(ui, "Used by unattended access.");
            return;
        }
        if st.access != Some(true) {
            small(ui, "Agents cannot connect.");
            return;
        }
        match &st.pairing {
            RequestStatus::Done(f) if f.expires_at.millis_since(env.now) > 0 => {
                theme::status(ui, "Agents can connect", Tone::Positive);
            }
            RequestStatus::Failed(f) => {
                theme::notice(
                    ui,
                    &format!("Connection setup failed: {}. Retrying soon.", f.message),
                    Tone::Danger,
                );
            }
            // Not written yet, or being written (it takes a moment).
            _ => small(ui, "Setting up\u{2026}"),
        }
    });
}

/// Network endpoints the session may reach (ADR-0033): those of the chosen
/// VM, none ticked unless the user ticks them.
fn network_grant_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    vm: Option<VmId>,
    granted: &mut BTreeSet<String>,
    editable: bool,
) {
    use lightvm_proto::{NetworkEndpoint, NetworkProfile, VmState};
    let vm = vm.and_then(|id| env.state.vms.iter().find(|v| v.vm_id == id));
    let endpoints: &[NetworkEndpoint] = vm.map_or(&[], |v| v.config.endpoints.as_slice());
    granted.retain(|n| endpoints.iter().any(|e| e.key() == *n));
    theme::row(
        ui,
        "Network",
        Some("Only ticked endpoints. None: offline."),
        |ui| {
            let Some(v) = vm else {
                small(ui, "Choose the VM first.");
                return;
            };
            if v.config.network == NetworkProfile::Offline || endpoints.is_empty() {
                small(ui, "No endpoints in the VM settings: offline.");
                return;
            }
            if v.config.network == NetworkProfile::Nat && v.state != VmState::Stopped {
                theme::notice(
                    ui,
                    "Stop this VM first: agents cannot use its NAT network.",
                    Tone::Warning,
                );
            }
            for e in endpoints {
                let key = e.key();
                let mut on = granted.contains(&key);
                let text = format!("{} \u{2192} {}:{}", e.name, e.host, e.port);
                if ui
                    .add_enabled(editable, egui::Checkbox::new(&mut on, text))
                    .changed()
                {
                    if on {
                        granted.insert(key);
                    } else {
                        granted.remove(&key);
                    }
                }
            }
            if !granted.is_empty() {
                theme::notice(
                    ui,
                    "Ticked endpoints receive whatever the guest sends.",
                    Tone::Warning,
                );
            }
        },
    );
}

fn requested_text(env: &AgentsEnv<'_>, r: &SessionRequestInfo) -> String {
    let vms = if r.requested_vms.is_empty() {
        "any VM".to_owned()
    } else {
        r.requested_vms
            .iter()
            .map(|id| env.vm_name(*id))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let caps = if r.requested_capabilities.is_empty() {
        "nothing specific".to_owned()
    } else {
        r.requested_capabilities
            .iter()
            .map(|c| capability_text(*c).to_lowercase())
            .collect::<Vec<_>>()
            .join("; ")
    };
    if r.requested_endpoints.is_empty() {
        format!("Asks for {vms}: {caps}.")
    } else {
        format!(
            "Asks for {vms}: {caps}. Network: {}.",
            r.requested_endpoints.join(", ")
        )
    }
}

fn request_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    r: &SessionRequestInfo,
    form: &mut Option<ApproveForm>,
    choice: &mut Option<AgentAction>,
) {
    let p = theme::Palette::of(ui);
    ui.horizontal(|ui| {
        // Plain text from the agent: a label, never markup.
        ui.add(
            egui::Label::new(egui::RichText::new(&r.client_name).size(15.0).color(p.text))
                .truncate(),
        );
        theme::pill(ui, "Waiting", Tone::Accent);
        ui.label(
            egui::RichText::new(format!("expires in {}", countdown(env.now, r.expires_at)))
                .small()
                .color(p.text_weak),
        );
    });
    ui.label(
        egui::RichText::new("Agent's purpose")
            .small()
            .color(p.text_weak),
    );
    ui.add(egui::Label::new(egui::RichText::new(&r.purpose).color(p.text)).wrap());
    small(ui, &requested_text(env, r));
    ui.add_space(6.0);
    let reviewing = form.as_ref().is_some_and(|f| f.request_id == r.request_id);
    if reviewing {
        if let Some(f) = form.as_mut() {
            approve_form_ui(ui, env, r, f, choice);
        }
        return;
    }
    let client = &r.client_name;
    ui.horizontal(|ui| {
        if button(
            ui,
            env.active,
            theme::primary(ui, "Allow…"),
            &format!("Allow the request of {client}"),
            "Safe defaults",
        ) {
            *choice = Some(AgentAction::QuickAllow(r.request_id));
        }
        if button(
            ui,
            env.active,
            egui::Button::new("Customize…"),
            &format!("Review the request of {client}"),
            "Choose VM, actions and duration",
        ) {
            *choice = Some(AgentAction::Review(r.request_id));
        }
        if button(
            ui,
            env.active && !env.control_pending(|op| op == AgentOp::Deny(r.request_id)),
            theme::danger(ui, "Deny"),
            &format!("Deny the request of {client}"),
            "",
        ) {
            *choice = Some(AgentAction::Deny(r.request_id));
        }
    });
}

fn approve_form_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    r: &SessionRequestInfo,
    f: &mut ApproveForm,
    choice: &mut Option<AgentAction>,
) {
    let approval = env
        .state
        .agents
        .approval
        .as_ref()
        .filter(|a| a.request_id == r.request_id);
    let pending = f.sent && approval.is_some_and(|a| a.status.is_pending());
    let editable = !pending;
    theme::divider(ui);
    theme::row(ui, "Virtual machine", None, |ui| {
        if env.state.vms.is_empty() {
            small(ui, "No VMs.");
        }
        for v in &env.state.vms {
            ui.horizontal(|ui| {
                ui.add_enabled_ui(editable, |ui| {
                    if ui
                        .radio_value(&mut f.vm, Some(v.vm_id), v.name.as_str())
                        .changed()
                    {
                        // What was last allowed on this VM and what the
                        // agent asks for, ticked.
                        f.apply_remembered(env.remembered, &env.state.vms);
                        f.apply_requested(r, &env.state.vms);
                    }
                });
                let (s, tone) = crate::dashboard::vm_state(v.state);
                theme::pill(ui, s, tone);
            });
        }
    });
    theme::divider(ui);
    theme::row(ui, "Allowed", None, |ui| {
        capabilities_ui(ui, &mut f.caps, editable);
    });
    theme::divider(ui);
    network_grant_ui(ui, env, f.vm, &mut f.endpoints, editable);
    tools_grant_ui(ui, env, f.vm, &mut f.caps, &mut f.tools, editable);
    theme::divider(ui);
    let input = f.caps.contains(&Capability::VmInput);
    if !input {
        f.give_input = false;
    }
    theme::row(
        ui,
        "Keyboard and mouse",
        Some("You can take control back anytime."),
        |ui| {
            ui.add_enabled(
                editable && input,
                egui::Checkbox::new(&mut f.give_input, "Give control now"),
            )
            .on_disabled_hover_text("Needs \u{201c}Use keyboard and mouse\u{201d}");
        },
    );
    theme::divider(ui);
    theme::row(ui, "Duration", None, |ui| {
        ui.add_enabled_ui(editable, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (s, label) in DURATIONS {
                    ui.selectable_value(&mut f.duration_s, s, label);
                }
            });
        });
    });
    theme::divider(ui);
    theme::row(ui, "Limits", None, |ui| {
        ui.add_enabled_ui(editable, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for q in QuotaPreset::ALL {
                    ui.selectable_value(&mut f.quotas, q, q.label());
                }
            });
        });
        small(ui, &f.quotas.description());
    });
    theme::divider(ui);
    theme::row(
        ui,
        "If the agent goes silent",
        Some("The session ends and the VM stops after:"),
        |ui| {
            ui.add_enabled_ui(editable, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (ms, label) in LEASES {
                        ui.selectable_value(&mut f.lease_ms, ms, label);
                    }
                });
            });
        },
    );
    if f.sent
        && let Some(RequestStatus::Failed(e)) = approval.map(|a| &a.status)
    {
        ui.add_space(6.0);
        theme::notice(ui, &approval_error(e), Tone::Danger);
    }
    if pending {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Working\u{2026}");
        });
    }
    ui.add_space(8.0);
    let client = &r.client_name;
    ui.horizontal(|ui| {
        if button(
            ui,
            !pending,
            egui::Button::new("Cancel"),
            "Cancel the review",
            "",
        ) {
            *choice = Some(AgentAction::CancelReview);
        }
        if button(
            ui,
            env.active && !pending,
            theme::danger(ui, "Deny"),
            &format!("Deny the request of {client}"),
            "",
        ) {
            *choice = Some(AgentAction::Deny(r.request_id));
        }
        let ready = f.approval();
        let hover = if f.vm.is_none() {
            "Choose a VM"
        } else if f.caps.is_empty() {
            "Tick at least one action"
        } else {
            ""
        };
        if button(
            ui,
            env.active && !pending && ready.is_some(),
            theme::primary(ui, "Approve"),
            &format!("Approve the session of {client}"),
            hover,
        ) && let Some(a) = ready
        {
            *choice = Some(AgentAction::Approve(r.request_id, a));
        }
    });
}

/// Readable outcome of a failed approval.
pub fn approval_error(f: &crate::service::Failure) -> String {
    use lightvm_proto::ErrorCode;
    match f.code {
        Some(ErrorCode::ResourceLimit) => "Another agent session is active. End it first.".into(),
        Some(ErrorCode::NotFound) => "The request is no longer waiting, or the VM is gone.".into(),
        Some(ErrorCode::StateConflict) => "The agent disconnected.".into(),
        _ => format!("Not approved: {}", f.message),
    }
}

/// One-click approval of a session request (ADR-0040), shown on any page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuickApproval {
    /// Request shown.
    pub request_id: SessionRequestId,
    /// VM chosen by the user when the request does not settle it.
    pub vm: Option<VmId>,
    /// Allow was sent.
    pub sent: bool,
    /// Give keyboard focus to "Later" (first frame).
    pub focus: bool,
}

impl QuickApproval {
    /// Dialog for a request, nothing chosen or sent yet.
    pub fn new(request_id: SessionRequestId) -> Self {
        Self {
            request_id,
            vm: None,
            sent: false,
            focus: true,
        }
    }
}

/// Choice made in the one-click approval dialog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuickChoice {
    /// Allow with the safe defaults.
    Allow(SessionApproval),
    /// Deny the request.
    Deny,
    /// Open the full approval form.
    Customize,
    /// Hide the dialog for this request (it stays in the AI Workspace).
    Later,
}

/// Width of the one-click approval dialog.
const QUICK_WIDTH: f32 = 480.0;

/// The one-click approval dialog: who asks, why (plain text, bounded),
/// the VM, what the agent will be able to do, then Allow, Deny, Later and
/// Customize…. When the request went away after a failed Allow, only the
/// reason and Close remain.
pub fn quick_approval_ui(
    ui: &egui::Ui,
    env: &AgentsEnv<'_>,
    q: &mut QuickApproval,
) -> Option<QuickChoice> {
    let ctx = ui.ctx().clone();
    let st = &env.state.agents;
    let request = st.request(q.request_id);
    let approval = st
        .approval
        .as_ref()
        .filter(|a| q.sent && a.request_id == q.request_id);
    let pending = approval.is_some_and(|a| a.status.is_pending());
    let error = match approval.map(|a| &a.status) {
        Some(RequestStatus::Failed(f)) => Some(approval_error(f)),
        _ => None,
    };
    let focus = std::mem::replace(&mut q.focus, false);
    let mut choice = None;
    let modal = egui::Modal::new(egui::Id::new("lightvm_quick_approval"))
        .frame(crate::dialogs::frame(ui))
        .show(&ctx, |ui| {
            ui.set_width(QUICK_WIDTH);
            let p = theme::Palette::of(ui);
            let Some(r) = request else {
                ui.label(
                    egui::RichText::new("The session was not allowed")
                        .size(17.0)
                        .color(p.text),
                );
                if let Some(e) = &error {
                    ui.add_space(8.0);
                    theme::notice(ui, e, Tone::Danger);
                }
                ui.add_space(16.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add(egui::Button::new("Close").min_size(egui::vec2(96.0, 0.0)))
                        .clicked()
                    {
                        choice = Some(QuickChoice::Later);
                    }
                });
                return;
            };
            // Plain text from the agent: labels, never markup.
            ui.add(
                egui::Label::new(
                    egui::RichText::new(format!(
                        "Allow \u{201c}{}\u{201d} to use a VM?",
                        r.client_name
                    ))
                    .size(17.0)
                    .color(p.text),
                )
                .wrap(),
            );
            ui.label(
                egui::RichText::new(format!("Expires in {}", countdown(env.now, r.expires_at)))
                    .small()
                    .color(p.text_weak),
            );
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new("Agent's purpose")
                    .small()
                    .color(p.text_weak),
            );
            egui::ScrollArea::vertical()
                .id_salt("lightvm_quick_purpose")
                .max_height(110.0)
                .show(ui, |ui| {
                    ui.add(egui::Label::new(egui::RichText::new(&r.purpose).color(p.text)).wrap());
                });
            ui.add_space(8.0);

            let vms = &env.state.vms;
            let fixed = quick_vm(r, vms);
            let vm = fixed.or(q.vm);
            if vms.is_empty() {
                theme::notice(ui, "No VMs to allow.", Tone::Warning);
            } else if let Some(id) = fixed {
                ui.label(egui::RichText::new(format!("VM: {}", env.vm_name(id))).color(p.text));
            } else {
                ui.label(egui::RichText::new("Choose a VM:").color(p.text));
                for id in quick_vm_choices(r, vms) {
                    ui.add_enabled_ui(!pending, |ui| {
                        ui.radio_value(&mut q.vm, Some(id), env.vm_name(id));
                    });
                }
            }
            let f = quick_form(r, vms, vm, env.remembered);
            ui.add_space(6.0);
            ui.label(egui::RichText::new("It can:").color(p.text));
            for c in &f.caps {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("\u{2022} {}", capability_text(*c)))
                            .color(p.text_weak),
                    )
                    .wrap(),
                );
            }
            for (name, write) in &f.tools.shares {
                let how = if *write { "read and write" } else { "read" };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!(
                            "\u{2022} Shared folder \u{201c}{name}\u{201d} ({how})"
                        ))
                        .color(p.text_weak),
                    )
                    .wrap(),
                );
            }
            if !f.endpoints.is_empty() {
                let names: Vec<&str> = f.endpoints.iter().map(String::as_str).collect();
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(format!("\u{2022} Network: {}", names.join(", ")))
                            .color(p.text_weak),
                    )
                    .wrap(),
                );
            }
            let mut terms = format!(
                "For {}. You can pause or revoke it anytime.",
                DURATIONS
                    .iter()
                    .find(|(s, _)| *s == f.duration_s)
                    .map_or("a limited time", |(_, l)| l)
            );
            if f.give_input {
                terms.push_str(" It gets keyboard and mouse now.");
            }
            ui.add_space(4.0);
            small(ui, &terms);
            let not_granted = not_granted_text(r, &f);
            if !not_granted.is_empty() {
                ui.add_space(4.0);
                small(ui, &format!("Not included: {not_granted}."));
            }
            if let Some(e) = &error {
                ui.add_space(8.0);
                theme::notice(ui, e, Tone::Danger);
            }
            if pending {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Working\u{2026}");
                });
            }
            ui.add_space(16.0);
            let ready = f.approval();
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!pending, egui::Button::new("Customize…"))
                    .on_hover_text("Choose VM, actions and duration")
                    .clicked()
                {
                    choice = Some(QuickChoice::Customize);
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let size = egui::vec2(88.0, 0.0);
                    let allow = ui.add_enabled(
                        env.active && !pending && ready.is_some(),
                        theme::primary(ui, "Allow").min_size(size),
                    );
                    let allow = if vm.is_none() {
                        allow.on_disabled_hover_text("Choose a VM first")
                    } else {
                        allow
                    };
                    if allow.clicked()
                        && let Some(a) = ready.clone()
                    {
                        choice = Some(QuickChoice::Allow(a));
                    }
                    if ui
                        .add_enabled(
                            env.active && !pending,
                            theme::danger(ui, "Deny").min_size(size),
                        )
                        .clicked()
                    {
                        choice = Some(QuickChoice::Deny);
                    }
                    let later = ui
                        .add_enabled(!pending, egui::Button::new("Later").min_size(size))
                        .on_hover_text("Keep it in AI Workspace");
                    if focus {
                        later.request_focus();
                    }
                    if later.clicked() {
                        choice = Some(QuickChoice::Later);
                    }
                });
            });
        });
    if choice.is_none() && !pending && modal.should_close() {
        choice = Some(QuickChoice::Later);
    }
    choice
}

/// Input owner of the session's VM, as a short text.
fn input_text(env: &AgentsEnv<'_>, s: &SessionInfo) -> &'static str {
    if env
        .state
        .agents
        .input_session(s.vm_id)
        .is_some_and(|x| x.session_id == s.session_id)
    {
        "agent"
    } else {
        "you"
    }
}

/// Usage line: `12 of 10,000 operations · 340 input events · 4 screenshots`.
pub fn usage_text(s: &SessionInfo) -> String {
    format!(
        "{} of {} operations \u{b7} {} of {} input events \u{b7} {} of {} screenshots",
        thousands(u64::from(s.usage.operations)),
        thousands(u64::from(s.quotas.max_operations)),
        thousands(u64::from(s.usage.input_events)),
        thousands(u64::from(s.quotas.max_input_events)),
        thousands(u64::from(s.usage.screenshots)),
        thousands(u64::from(s.quotas.max_screenshots)),
    )
}

/// Pause/Resume, input control and Revoke of a live session. In the
/// indicator (`banner`) the accessible names say "the agent session", so
/// they stay distinct from the same controls on the Agents page.
fn session_controls(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    s: &SessionInfo,
    banner: bool,
    choice: &mut Option<AgentAction>,
) {
    let name = |page: String, indicator: &str| {
        if banner { indicator.to_owned() } else { page }
    };
    let client = &s.client_name;
    let id = s.session_id;
    let busy = env.control_pending(|op| match op {
        AgentOp::Pause(x) | AgentOp::Resume(x) | AgentOp::Revoke(x) => x == id,
        AgentOp::InputOwner(vm, _) => vm == s.vm_id,
        _ => false,
    });
    let ok = env.active && !busy;
    if s.state == SessionState::Paused {
        if button(
            ui,
            ok,
            egui::Button::new("Resume"),
            &name(
                format!("Resume the session of {client}"),
                "Resume the agent session",
            ),
            "",
        ) {
            *choice = Some(AgentAction::Resume(id));
        }
    } else if button(
        ui,
        ok,
        egui::Button::new("Pause"),
        &name(
            format!("Pause the session of {client}"),
            "Pause the agent session",
        ),
        "Blocks the agent's actions. The VM keeps running.",
    ) {
        *choice = Some(AgentAction::Pause(id));
    }
    let agent_input = input_text(env, s) == "agent";
    if agent_input {
        if button(
            ui,
            ok,
            egui::Button::new("Take control"),
            &name(
                format!("Take keyboard and mouse back from {client}"),
                "Take keyboard and mouse back from the agent",
            ),
            "",
        ) {
            *choice = Some(AgentAction::TakeInput(s.vm_id));
        }
    } else if s.capabilities.contains(&Capability::VmInput)
        && button(
            ui,
            ok && s.state == SessionState::Active,
            egui::Button::new("Give control"),
            &name(
                format!("Give keyboard and mouse to {client}"),
                "Give keyboard and mouse to the agent",
            ),
            "Your input is ignored until you take control back.",
        )
    {
        *choice = Some(AgentAction::GiveInput(s.vm_id, id));
    }
    if button(
        ui,
        ok,
        theme::danger(ui, "Revoke…"),
        &name(
            format!("Revoke the session of {client}"),
            "Revoke the agent session",
        ),
        "The VM keeps running.",
    ) {
        *choice = Some(AgentAction::Revoke(id));
    }
}

/// A live session in the AI Workspace: who, on which VM, the objective,
/// what the agent did so far (recorded by the supervisor), its latest
/// screenshot when the user asks for it, and the controls.
fn workspace_session(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    s: &SessionInfo,
    choice: &mut Option<AgentAction>,
) {
    let p = theme::Palette::of(ui);
    ui.horizontal(|ui| {
        ui.add(
            egui::Label::new(egui::RichText::new(&s.client_name).size(15.0).color(p.text))
                .truncate(),
        );
        state_pill(ui, s);
        if s.standing_grant_id.is_some() {
            theme::pill(ui, "Auto-approved", Tone::Accent);
        }
        let input = input_text(env, s);
        theme::pill(
            ui,
            &format!("Control: {input}"),
            if input == "agent" {
                Tone::Warning
            } else {
                Tone::Neutral
            },
        );
    });
    small(
        ui,
        &format!(
            "VM {} \u{b7} {}",
            env.vm_name(s.vm_id),
            time_left(env.now, s.expires_at)
        ),
    );
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new("Agent's purpose")
            .small()
            .color(p.text_weak),
    );
    ui.add(egui::Label::new(egui::RichText::new(&s.purpose).color(p.text)).wrap());
    ui.add_space(4.0);
    small(ui, &usage_text(s));
    let reports = &env.state.reports;
    if let Some(tail) = reports.tail.get(&s.session_id)
        && !tail.events.is_empty()
    {
        let mut ignore = None;
        crate::reports::events_grid(
            ui,
            "lightvm_workspace_events",
            s.session_id,
            &tail.events,
            false,
            &mut ignore,
        );
        small(
            ui,
            &format!(
                "Last {} of {} actions.",
                tail.events.len(),
                thousands(u64::from(tail.total))
            ),
        );
    }
    ui.add_space(4.0);
    screen_ui(ui, env, s, choice);
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        session_controls(ui, env, s, false, choice);
        if button(
            ui,
            true,
            theme::subtle("Details"),
            &format!("Details of the session of {}", s.client_name),
            "",
        ) {
            *choice = Some(AgentAction::Details(s.session_id));
        }
    });
}

/// Latest screenshot of the agent, only after the user asked for it.
fn screen_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    s: &SessionInfo,
    choice: &mut Option<AgentAction>,
) {
    let header = env.state.reports.headers.get(&s.session_id);
    let taken = header.map_or(s.usage.screenshots, |h| {
        h.screenshots_retained + h.screenshots_dropped
    });
    if !s.capabilities.contains(&Capability::VmScreenshot) && taken == 0 {
        return;
    }
    if env.watch != Some(s.session_id) {
        if taken == 0 {
            small(ui, "No screenshots yet.");
        } else if button(
            ui,
            true,
            egui::Button::new("Latest screenshot"),
            &format!("Show the latest screenshot of {}", s.client_name),
            "",
        ) {
            *choice = Some(AgentAction::WatchScreen(Some(s.session_id)));
        }
        return;
    }
    ui.horizontal(|ui| {
        ui.label("Latest screenshot");
        if button(
            ui,
            true,
            theme::subtle("Hide"),
            &format!("Hide the screenshots of {}", s.client_name),
            "",
        ) {
            *choice = Some(AgentAction::WatchScreen(None));
        }
    });
    let Some(shown) = env.watch_shot.filter(|w| w.session_id == s.session_id) else {
        small(
            ui,
            if taken == 0 {
                "No screenshots yet."
            } else {
                "Loading\u{2026}"
            },
        );
        return;
    };
    match env.state.reports.shot(shown.session_id, shown.shot) {
        Some(RequestStatus::Done(img)) => {
            if let Some(tex) = shown.texture {
                crate::reports::shot_image(ui, tex, img, 360.0);
            }
            small(
                ui,
                &format!(
                    "Screenshot {} \u{b7} {}\u{d7}{}",
                    shown.shot + 1,
                    img.size[0],
                    img.size[1],
                ),
            );
        }
        Some(RequestStatus::Failed(f)) => small(
            ui,
            &format!("Screenshot {} not shown: {}", shown.shot + 1, f.message),
        ),
        _ => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading\u{2026}");
            });
        }
    }
}

/// Session page: objective, state and controls, the session report
/// (outcome, declaration, limits, versions, actions, screenshots, export,
/// deletion) and the session events seen by the app.
pub fn session_page_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    id: SessionId,
) -> Option<AgentAction> {
    let mut choice = None;
    let info = env.state.agents.session(id);
    let reports = &env.state.reports;
    let report = reports.headers.get(&id);
    let summary = reports.summary(id);
    let client = info
        .map(|s| s.client_name.clone())
        .or_else(|| report.map(|r| r.client_name.clone()))
        .or_else(|| summary.map(|r| r.client_name.clone()));
    let Some(client) = client else {
        let why = match reports.header_errors.get(&id) {
            Some(f) if f.code == Some(lightvm_proto::ErrorCode::NotFound) => {
                "This session's report was deleted."
            }
            Some(_) => "This session's report could not be read.",
            None => "The session is no longer listed.",
        };
        theme::page_header(ui, "Agent session", why, |ui| {
            if ui.button("Back to Agents").clicked() {
                choice = Some(AgentAction::Back);
            }
        });
        if let Some(f) = reports.header_errors.get(&id) {
            theme::notice(ui, &f.message, Tone::Warning);
        }
        return choice;
    };
    let p = theme::Palette::of(ui);
    let vm_name = match (info, report, summary) {
        (Some(s), _, _) if env.state.vm(s.vm_id).is_some() => env.vm_name(s.vm_id),
        (_, Some(r), _) => r.vm_name.clone(),
        (_, _, Some(r)) => r.vm_name.clone(),
        (Some(s), _, _) => env.vm_name(s.vm_id),
        _ => "a VM".into(),
    };
    theme::page_header(
        ui,
        &format!("Session \u{b7} {client}"),
        &format!("Agent session on {vm_name}"),
        |ui| {
            if ui.button("Back to Agents").clicked() {
                choice = Some(AgentAction::Back);
            }
        },
    );
    let purpose = info
        .map(|s| s.purpose.as_str())
        .or_else(|| report.map(|r| r.objective.as_str()))
        .or_else(|| summary.map(|r| r.objective.as_str()))
        .unwrap_or_default();
    theme::group_title(ui, "Agent's purpose");
    theme::card(ui, |ui| {
        ui.add(egui::Label::new(egui::RichText::new(purpose).color(p.text)).wrap());
    });

    if let Some(s) = info {
        ui.add_space(14.0);
        theme::group_title(ui, "State");
        theme::card(ui, |ui| {
            ui.horizontal(|ui| {
                state_pill(ui, s);
                if s.state == SessionState::Terminated {
                    ui.label(s.termination.map_or("ended", termination_text));
                } else {
                    ui.label(time_left(env.now, s.expires_at));
                    ui.label(format!("\u{b7} control: {}", input_text(env, s)));
                }
            });
            if s.state != SessionState::Terminated {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    session_controls(ui, env, s, false, &mut choice);
                });
                ui.add(egui::Label::new(usage_text(s)).wrap());
            }
        });
    }

    ui.add_space(14.0);
    match report {
        Some(r) => crate::reports::report_sections(ui, env, r, &mut choice),
        None => {
            theme::group_title(ui, "Report");
            theme::card(ui, |ui| match reports.header_errors.get(&id) {
                Some(f) => {
                    theme::notice(
                        ui,
                        &format!("Report not read: {}", f.message),
                        Tone::Warning,
                    );
                }
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Loading report\u{2026}");
                    });
                }
            });
            if let Some(s) = info {
                ui.add_space(14.0);
                theme::group_title(ui, "Limits");
                theme::card(ui, |ui| {
                    theme::row(ui, "Virtual machine", None, |ui| {
                        ui.label(env.vm_name(s.vm_id));
                    });
                    theme::row(ui, "Allowed", None, |ui| {
                        for c in &s.capabilities {
                            ui.horizontal(|ui| {
                                ui.label(capability_text(*c));
                                if capability_dangerous(*c) {
                                    theme::pill(ui, "Can lose unsaved work", Tone::Danger);
                                }
                            });
                        }
                    });
                    theme::row(ui, "Network", None, |ui| {
                        if s.network_endpoints.is_empty() {
                            ui.label("None (offline)");
                        } else {
                            ui.label(s.network_endpoints.join(", "));
                        }
                    });
                    theme::row(ui, "Time", None, |ui| {
                        ui.label(format!(
                            "From {} to {}",
                            crate::baselines::format_time(s.created_at),
                            crate::baselines::format_time(s.expires_at)
                        ));
                    });
                });
            }
        }
    }

    let entries: Vec<_> = env
        .state
        .agents
        .log
        .iter()
        .filter(|e| e.session_id == Some(id))
        .collect();
    if !entries.is_empty() {
        ui.add_space(14.0);
        theme::group_title(ui, "App log");
        theme::card(ui, |ui| {
            egui::Grid::new("lightvm_session_log")
                .num_columns(2)
                .spacing([18.0, 4.0])
                .show(ui, |ui| {
                    for e in entries {
                        ui.label(egui::RichText::new(clock(e.at)).color(p.text_weak));
                        ui.add(egui::Label::new(&e.text).wrap());
                        ui.end_row();
                    }
                });
        });
    }
    choice
}

/// Key of the rectangle of the indicator's Emergency Stop in the context
/// data, for the copy drawn above dialogs.
pub const BANNER_STOP_RECT: &str = "lightvm_banner_emergency_stop";

/// Width kept for the controls of the indicator.
const BANNER_BUTTONS_WIDTH: f32 = 490.0;

/// Indicator shown on every page while an agent session is live (with
/// Pause, Revoke, Take control and the Emergency Stop), or a waiting
/// request when there is none (`show_requests`: not on the Agents page).
pub fn banner_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    show_requests: bool,
) -> Option<AgentAction> {
    let mut choice = None;
    let p = theme::Palette::of(ui);
    let st = &env.state.agents;
    let live: Vec<&SessionInfo> = st.live().collect();
    if live.is_empty() {
        if !show_requests {
            return None;
        }
        let r = st.requests.first()?;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            theme::dot(ui, p.accent);
            let more = if st.requests.len() > 1 {
                format!(" (and {} more)", st.requests.len() - 1)
            } else {
                String::new()
            };
            ui.label(
                egui::RichText::new(format!(
                    "Agent \u{201c}{}\u{201d} asks for a session{more}",
                    r.client_name
                ))
                .color(p.text),
            );
            if button(
                ui,
                true,
                theme::primary(ui, "Review"),
                "Review the session requests",
                "",
            ) {
                choice = Some(AgentAction::Open);
            }
        });
        return choice;
    }
    for s in live {
        ui.push_id(("banner", s.session_id), |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let what = if s.state == SessionState::Paused {
                    "Agent session paused"
                } else {
                    "Agent session active"
                };
                let text = format!(
                    "{what} on {} \u{b7} {} \u{b7} control: {} \u{b7} {}",
                    env.vm_name(s.vm_id),
                    s.client_name,
                    input_text(env, s),
                    time_left(env.now, s.expires_at)
                );
                // Text on the left (wrapping), the controls on the right:
                // they never overlap, whatever the window width.
                let text_width = (ui.available_width() - BANNER_BUTTONS_WIDTH).max(220.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(text_width, 0.0),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.set_max_width(text_width);
                        theme::dot(ui, p.warning);
                        let r = ui
                            .add(egui::Label::new(egui::RichText::new(&text).color(p.text)).wrap());
                        theme::accessible_name(&r, WidgetType::Label, &text);
                    },
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    // Always enabled: the app asks the supervisor, which
                    // reports if it cannot.
                    let stop = ui
                        .add(theme::danger(ui, "Emergency Stop"))
                        .on_hover_text("Kills all VMs and ends agent sessions.");
                    theme::accessible_name(
                        &stop,
                        WidgetType::Button,
                        "Emergency Stop: stop all VMs and agent sessions",
                    );
                    // Where it is: a dialog draws it again at the same place.
                    ui.ctx()
                        .data_mut(|d| d.insert_temp(egui::Id::new(BANNER_STOP_RECT), stop.rect));
                    if stop.clicked() {
                        choice = Some(AgentAction::EmergencyStop);
                    }
                    session_controls(ui, env, s, true, &mut choice);
                    if button(
                        ui,
                        true,
                        theme::subtle("Details"),
                        "Open the agent session",
                        "",
                    ) {
                        choice = Some(AgentAction::Details(s.session_id));
                    }
                });
            });
        });
    }
    choice
}

/// Time left until `until` with days: `6 d 23 h left`, below a day as
/// [`time_left`].
pub fn days_left(now: UtcTimestamp, until: UtcTimestamp) -> String {
    let ms = until.millis_since(now);
    if ms < 86_400_000 {
        return time_left(now, until);
    }
    let h = u64::try_from(ms).unwrap_or(0) / 3_600_000;
    format!("{} d {} h left", h / 24, h % 24)
}

/// The capability checkboxes of [`OFFERED`], with the ones that can lose
/// work marked.
fn capabilities_ui(ui: &mut egui::Ui, caps: &mut BTreeSet<Capability>, editable: bool) {
    for (c, text, dangerous) in OFFERED {
        ui.horizontal(|ui| {
            let mut on = caps.contains(&c);
            if ui
                .add_enabled(editable, egui::Checkbox::new(&mut on, text))
                .changed()
            {
                if on {
                    caps.insert(c);
                } else {
                    caps.remove(&c);
                }
            }
            if dangerous {
                theme::pill(ui, "Can lose unsaved work", Tone::Danger);
            }
        });
    }
}

/// Readable outcome of a failed unattended access control.
pub fn standing_error(op: StandingOp, f: &crate::service::Failure) -> String {
    use lightvm_proto::ErrorCode;
    match (op, f.code) {
        (StandingOp::Create, Some(ErrorCode::StateConflict)) => {
            "Another unattended access is active. Revoke it first.".into()
        }
        (StandingOp::Create, Some(ErrorCode::NotFound)) => "The VM no longer exists.".into(),
        (StandingOp::Create, Some(ErrorCode::InvalidArgument)) => {
            format!("Not created: {}", f.message)
        }
        (StandingOp::Create, _) => f.message.clone(),
        (StandingOp::Revoke(_), _) => {
            format!("Not revoked: {}", f.message)
        }
        (StandingOp::Confirm(_), _) => {
            format!("Not confirmed: {}", f.message)
        }
    }
}

/// What happened to the last unattended access that ended.
fn ended_text(env: &AgentsEnv<'_>, g: &StandingGrant) -> String {
    let vm = env.vm_name(g.vm_id);
    match g.state {
        StandingGrantState::Revoked { cause, at } => match cause {
            StandingRevokeCause::User => format!(
                "Previous access on {vm}: revoked {}.",
                crate::baselines::format_time(at)
            ),
            StandingRevokeCause::EmergencyStop => format!(
                "Previous access on {vm}: ended by Emergency Stop {}.",
                crate::baselines::format_time(at)
            ),
            StandingRevokeCause::VmDeleted => {
                "Previous access ended: its VM was deleted.".to_owned()
            }
        },
        StandingGrantState::Expired { at } => format!(
            "Previous access on {vm}: expired {}.",
            crate::baselines::format_time(at)
        ),
        StandingGrantState::Active | StandingGrantState::Suspended => String::new(),
    }
}

/// Unattended access card of the Agents page: the live grant with Revoke
/// (and Confirm when suspended), or Create… and its form.
fn standing_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    form: &mut Option<StandingForm>,
    choice: &mut Option<AgentAction>,
) {
    let st = &env.state.agents.standing;
    if let Some(e) = &st.error {
        theme::notice(
            ui,
            &format!("Unattended access not read: {}", e.message),
            Tone::Warning,
        );
        ui.add_space(6.0);
    }
    if let Some(c) = &st.control
        && c.op != StandingOp::Create
        && let RequestStatus::Failed(f) = &c.status
    {
        theme::notice(ui, &standing_error(c.op, f), Tone::Danger);
        ui.add_space(6.0);
    }
    if let Some(g) = st.live() {
        standing_live_ui(ui, env, g, choice);
        return;
    }
    if let Some(f) = form.as_mut() {
        standing_form_ui(ui, env, f, choice);
        return;
    }
    crate::empty_state(
        ui,
        "No unattended access.",
        "Let one agent use one VM for up to 7 days without asking you.",
    );
    if let Some(g) = &st.ended {
        small(ui, &ended_text(env, g));
    }
    ui.add_space(4.0);
    let hover = if st.loaded { "" } else { "Loading\u{2026}" };
    if button(
        ui,
        env.active && st.loaded,
        egui::Button::new("Create\u{2026}"),
        "Create unattended access",
        hover,
    ) {
        *choice = Some(AgentAction::CreateStanding);
    }
}

/// The live unattended access: VM, client, expiry, sessions, state, file.
fn standing_live_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    g: &StandingGrant,
    choice: &mut Option<AgentAction>,
) {
    let p = theme::Palette::of(ui);
    let st = &env.state.agents.standing;
    let suspended = g.state == StandingGrantState::Suspended;
    ui.horizontal(|ui| {
        ui.add(
            egui::Label::new(
                egui::RichText::new(env.vm_name(g.vm_id))
                    .size(15.0)
                    .color(p.text),
            )
            .truncate(),
        );
        if suspended {
            theme::pill(ui, "Suspended", Tone::Warning);
        } else {
            theme::pill(ui, "Active", Tone::Positive);
        }
    });
    if suspended {
        theme::notice(
            ui,
            "VM settings changed: requests are denied until you confirm.",
            Tone::Warning,
        );
    }
    if let Some(StandingFile::Unusable(why)) = &st.file {
        theme::notice(
            ui,
            &format!("The agent cannot connect ({why}). Revoke and create it again."),
            Tone::Danger,
        );
    }
    ui.add_space(4.0);
    theme::row(ui, "Client", None, |ui| {
        // Plain text given by the user: a label.
        ui.label(
            g.client_name
                .as_deref()
                .map_or_else(|| "Any".to_owned(), |c| format!("Only \u{201c}{c}\u{201d}")),
        );
    });
    theme::row(ui, "Expires", None, |ui| {
        ui.label(format!(
            "{} \u{b7} {}",
            crate::baselines::format_time(g.expires_at),
            days_left(env.now, g.expires_at)
        ));
    });
    theme::row(ui, "Auto-approved sessions", None, |ui| {
        let live = if st.live_session.is_some()
            || env
                .state
                .agents
                .live()
                .any(|s| s.standing_grant_id == Some(g.grant_id))
        {
            " \u{b7} 1 active now"
        } else {
            ""
        };
        ui.label(format!("{}{live}", g.sessions_approved));
    });
    theme::row(ui, "Last session", None, |ui| {
        ui.label(
            g.last_session_at
                .map_or_else(|| "None yet".to_owned(), crate::baselines::format_time),
        );
    });
    theme::row(ui, "Allowed", None, |ui| {
        let caps: Vec<&str> = g
            .capabilities
            .iter()
            .filter(|c| **c != Capability::NetworkEndpoints)
            .map(|c| capability_text(*c))
            .collect();
        ui.add(egui::Label::new(caps.join("; ")).wrap());
        if g.network_endpoints.is_empty() {
            small(ui, "No network.");
        } else {
            small(ui, &format!("Network: {}", g.network_endpoints.join(", ")));
        }
    });
    if let Some((at, reason)) = &st.last_denied {
        small(
            ui,
            &format!(
                "Last request denied at {}: {}.",
                clock(*at),
                crate::service::standing_denial_text(reason)
            ),
        );
    }
    ui.add_space(6.0);
    let busy = st.pending(|op| op != StandingOp::Create);
    ui.horizontal(|ui| {
        if suspended
            && button(
                ui,
                env.active && !busy,
                theme::primary(ui, "Confirm"),
                "Confirm the unattended access",
                "Accept the current VM settings",
            )
        {
            *choice = Some(AgentAction::ConfirmStanding(g.grant_id));
        }
        if button(
            ui,
            env.active && !busy,
            theme::danger(ui, "Revoke\u{2026}"),
            "Revoke the unattended access",
            "The VM keeps running.",
        ) {
            *choice = Some(AgentAction::RevokeStanding(g.grant_id));
        }
    });
}

/// Creation form of the unattended access: what is granted, then the
/// summary of what changes and the confirmation.
fn standing_form_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    f: &mut StandingForm,
    choice: &mut Option<AgentAction>,
) {
    let st = &env.state.agents.standing;
    let control = st.control.as_ref().filter(|c| c.op == StandingOp::Create);
    let pending = f.sent && control.is_some_and(|c| c.status.is_pending());
    if f.reviewing {
        standing_summary_ui(ui, env, f, pending, control, choice);
        return;
    }
    let editable = !pending;
    theme::row(
        ui,
        "Virtual machine",
        Some("Use a VM dedicated to the agent."),
        |ui| {
            if env.state.vms.is_empty() {
                small(ui, "No VMs.");
            }
            for v in &env.state.vms {
                ui.horizontal(|ui| {
                    ui.add_enabled_ui(editable, |ui| {
                        ui.radio_value(&mut f.vm, Some(v.vm_id), v.name.as_str());
                    });
                    let (s, tone) = crate::dashboard::vm_state(v.state);
                    theme::pill(ui, s, tone);
                });
            }
        },
    );
    theme::divider(ui);
    theme::row(ui, "Allowed", None, |ui| {
        capabilities_ui(ui, &mut f.caps, editable);
    });
    theme::divider(ui);
    network_grant_ui(ui, env, f.vm, &mut f.endpoints, editable);
    let tools =
        f.vm.and_then(|id| env.state.vm(id))
            .map(|v| &v.config.tools)
            .filter(|t| t.enabled);
    tools_grant_ui(ui, env, f.vm, &mut f.caps, &mut f.tools, editable);
    if f.vm.is_some() && tools.is_none() {
        small(ui, "Turn on LightVM Tools in the VM settings for more.");
    }
    if tools.is_none_or(|t| t.usb_devices.is_empty()) {
        let mut usb = false;
        ui.add_enabled(false, egui::Checkbox::new(&mut usb, "Use USB devices"))
            .on_disabled_hover_text("No USB devices allowed in the VM settings");
    }
    theme::divider(ui);
    let input = f.caps.contains(&Capability::VmInput);
    if !input {
        f.give_input = false;
    }
    theme::row(
        ui,
        "Keyboard and mouse",
        Some("You can take control back anytime."),
        |ui| {
            ui.add_enabled(
                editable && input,
                egui::Checkbox::new(&mut f.give_input, "Give control at each session start"),
            )
            .on_disabled_hover_text("Needs \u{201c}Use keyboard and mouse\u{201d}");
        },
    );
    theme::divider(ui);
    theme::row(ui, "Duration", None, |ui| {
        ui.add_enabled_ui(editable, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (s, label) in STANDING_DURATIONS {
                    ui.selectable_value(&mut f.duration_s, s, label);
                }
            });
        });
    });
    theme::divider(ui);
    theme::row(ui, "Limits per session", None, |ui| {
        ui.add_enabled_ui(editable, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for q in QuotaPreset::ALL {
                    ui.selectable_value(&mut f.quotas, q, q.label());
                }
            });
        });
        small(ui, &f.quotas.description());
    });
    theme::divider(ui);
    theme::row(
        ui,
        "If the agent goes silent",
        Some("Its session ends after:"),
        |ui| {
            ui.add_enabled_ui(editable, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for (ms, label) in LEASES {
                        ui.selectable_value(&mut f.lease_ms, ms, label);
                    }
                });
            });
        },
    );
    theme::divider(ui);
    theme::row(
        ui,
        "Client name",
        Some("Optional. Not a proof of identity."),
        |ui| {
            let r = ui.add_enabled(
                editable,
                egui::TextEdit::singleline(&mut f.client_name)
                    .char_limit(lightvm_proto::standing::MAX_STANDING_CLIENT_NAME_CHARS)
                    .hint_text("Any client"),
            );
            theme::accessible_name(&r, WidgetType::TextEdit, "Expected client name");
        },
    );
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if button(
            ui,
            true,
            egui::Button::new("Cancel"),
            "Cancel the unattended access",
            "",
        ) {
            *choice = Some(AgentAction::CancelStanding);
        }
        let ready = f.spec().is_some();
        let hover = if f.vm.is_none() {
            "Choose a VM"
        } else if !ready {
            "Tick at least one action"
        } else {
            ""
        };
        if button(
            ui,
            ready,
            theme::primary(ui, "Review\u{2026}"),
            "Review the unattended access",
            hover,
        ) {
            f.reviewing = true;
            f.understood = false;
        }
    });
}

/// Second step of the creation: what changes compared with a session
/// approved by hand, what is granted, the confirmation.
fn standing_summary_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    f: &mut StandingForm,
    pending: bool,
    control: Option<&crate::service::StandingControl>,
    choice: &mut Option<AgentAction>,
) {
    let p = theme::Palette::of(ui);
    let spec = f.spec();
    let vm = f.vm.map_or_else(|| "no VM".into(), |id| env.vm_name(id));
    let until = env
        .now
        .checked_add_millis(i64::from(f.duration_s) * 1000)
        .unwrap_or(env.now);
    ui.label(
        egui::RichText::new("Before you create it")
            .size(15.0)
            .color(p.text),
    );
    for c in STANDING_CHANGES {
        ui.horizontal_top(|ui| {
            ui.label(egui::RichText::new("\u{2022}").color(p.text_weak));
            ui.add(egui::Label::new(egui::RichText::new(c).color(p.text)).wrap());
        });
    }
    ui.add_space(6.0);
    theme::divider(ui);
    theme::row(ui, "Virtual machine", None, |ui| {
        ui.label(&vm);
    });
    theme::row(ui, "Until", None, |ui| {
        ui.label(format!(
            "{} ({})",
            crate::baselines::format_time(until),
            STANDING_DURATIONS
                .iter()
                .find(|(s, _)| *s == f.duration_s)
                .map_or("", |(_, l)| l)
        ));
    });
    theme::row(ui, "Client", None, |ui| {
        ui.label(f.client().map_or_else(
            || "Any client".to_owned(),
            |c| format!("Only \u{201c}{c}\u{201d}"),
        ));
    });
    theme::row(ui, "Allowed", None, |ui| {
        for c in &f.caps {
            if *c == Capability::NetworkEndpoints {
                continue;
            }
            ui.horizontal(|ui| {
                ui.label(capability_text(*c));
                if capability_dangerous(*c) {
                    theme::pill(ui, "Can lose unsaved work", Tone::Danger);
                }
            });
        }
        if f.endpoints.is_empty() {
            small(ui, "No network.");
        } else {
            small(
                ui,
                &format!(
                    "Network: {}",
                    f.endpoints.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
            );
        }
    });
    theme::divider(ui);
    ui.add_enabled(
        !pending,
        egui::Checkbox::new(
            &mut f.understood,
            format!(
                "I understand: sessions on {vm} start without asking me until {}",
                crate::baselines::format_time(until)
            ),
        ),
    );
    if f.sent
        && let Some(RequestStatus::Failed(e)) = control.map(|c| &c.status)
    {
        ui.add_space(6.0);
        theme::notice(ui, &standing_error(StandingOp::Create, e), Tone::Danger);
    }
    if pending {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label("Working\u{2026}");
        });
    }
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if button(
            ui,
            !pending,
            egui::Button::new("Cancel"),
            "Cancel the unattended access",
            "",
        ) {
            *choice = Some(AgentAction::CancelStanding);
        }
        if button(
            ui,
            !pending,
            egui::Button::new("Back"),
            "Back to the unattended access choices",
            "",
        ) {
            f.reviewing = false;
        }
        let ready = spec.filter(|_| f.understood);
        if button(
            ui,
            env.active && !pending && ready.is_some(),
            theme::primary(ui, "Create"),
            "Create the unattended access",
            if f.understood {
                ""
            } else {
                "Tick the box first"
            },
        ) && let Some(spec) = ready
        {
            *choice = Some(AgentAction::SubmitStanding(Box::new(spec)));
        }
    });
}

/// Indicator shown on every page while the unattended access is live:
/// distinct from the agent session bar, with Revoke and the Emergency Stop.
pub fn standing_banner_ui(ui: &mut egui::Ui, env: &AgentsEnv<'_>) -> Option<AgentAction> {
    let st = &env.state.agents.standing;
    let g = st.live()?;
    let p = theme::Palette::of(ui);
    let mut choice = None;
    let mut text = if g.state == StandingGrantState::Suspended {
        format!(
            "Unattended access suspended on {} (VM settings changed) until {}",
            env.vm_name(g.vm_id),
            crate::baselines::format_time(g.expires_at)
        )
    } else {
        format!(
            "Unattended access on {} until {}",
            env.vm_name(g.vm_id),
            crate::baselines::format_time(g.expires_at)
        )
    };
    if matches!(st.file, Some(StandingFile::Unusable(_))) {
        text.push_str(" \u{b7} the agent cannot connect");
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        let text_width = (ui.available_width() - 330.0).max(220.0);
        ui.allocate_ui_with_layout(
            egui::vec2(text_width, 0.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_max_width(text_width);
                theme::dot(ui, p.accent);
                let r = ui.add(egui::Label::new(egui::RichText::new(&text).color(p.text)).wrap());
                theme::accessible_name(&r, WidgetType::Label, &text);
            },
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let stop = ui
                .add(theme::danger(ui, "Emergency Stop"))
                .on_hover_text("Kills all VMs and revokes all agent access.");
            theme::accessible_name(
                &stop,
                WidgetType::Button,
                "Emergency Stop: stop all VMs and revoke the unattended access",
            );
            // Where it is: a dialog draws it again at the same place (the
            // session bar, drawn after this one, takes precedence).
            ui.ctx()
                .data_mut(|d| d.insert_temp(egui::Id::new(BANNER_STOP_RECT), stop.rect));
            if stop.clicked() {
                choice = Some(AgentAction::EmergencyStop);
            }
            if button(
                ui,
                env.active && !st.pending(|op| op != StandingOp::Create),
                theme::danger(ui, "Revoke\u{2026}"),
                "Revoke the unattended agent access",
                "The VM keeps running.",
            ) {
                choice = Some(AgentAction::RevokeStanding(g.grant_id));
            }
            if button(
                ui,
                true,
                theme::subtle("Details"),
                "Open the unattended access",
                "",
            ) {
                choice = Some(AgentAction::Open);
            }
        });
    });
    choice
}

/// Choice in the notice shown at start while an unattended access is live.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StandingNoticeChoice {
    /// Acknowledged: it stays.
    Keep,
    /// Revoke it (confirmation dialog).
    Revoke,
}

/// Notice shown when the app starts with a live unattended access: it must
/// be acknowledged with a button (Esc and a click outside do not close it).
pub fn standing_notice_ui(ui: &egui::Ui, env: &AgentsEnv<'_>) -> Option<StandingNoticeChoice> {
    let st = &env.state.agents.standing;
    let g = st.live()?;
    let ctx = ui.ctx().clone();
    let mut choice = None;
    let p = theme::Palette::of(ui);
    let frame = egui::Frame::new()
        .fill(p.surface)
        .stroke(egui::Stroke::new(1.0, p.border))
        .inner_margin(egui::Margin::same(20))
        .shadow(ui.visuals().window_shadow);
    egui::Modal::new(egui::Id::new("lightvm_standing_notice"))
        .frame(frame)
        .show(&ctx, |ui| {
            ui.set_width(460.0);
            let p = theme::Palette::of(ui);
            ui.label(
                egui::RichText::new("Unattended access is on")
                    .size(17.0)
                    .color(p.text),
            );
            ui.add_space(6.0);
            let mut body = format!(
                "An agent can use {} without asking you until {}. Sessions so far: {}.",
                env.vm_name(g.vm_id),
                crate::baselines::format_time(g.expires_at),
                g.sessions_approved
            );
            if g.state == StandingGrantState::Suspended {
                body.push_str("\n\nSuspended: VM settings changed. Confirm it in AI Workspace.");
            }
            if let Some(StandingFile::Unusable(why)) = &st.file {
                body.push_str(&format!(
                    "\n\nThe agent cannot connect ({why}). Revoke and create it again."
                ));
            }
            ui.add(egui::Label::new(egui::RichText::new(body).color(p.text_weak)).wrap());
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                if button(
                    ui,
                    true,
                    theme::danger(ui, "Revoke\u{2026}"),
                    "Revoke the unattended access now",
                    "",
                ) {
                    choice = Some(StandingNoticeChoice::Revoke);
                }
                if button(
                    ui,
                    true,
                    theme::primary(ui, "Keep it"),
                    "Keep the unattended access",
                    "",
                ) {
                    choice = Some(StandingNoticeChoice::Keep);
                }
            });
        });
    choice
}

fn tools_grant_ui(
    ui: &mut egui::Ui,
    env: &AgentsEnv<'_>,
    vm: Option<VmId>,
    caps: &mut BTreeSet<Capability>,
    tools: &mut lightvm_proto::ToolGrant,
    editable: bool,
) {
    use lightvm_proto::Capability::*;
    let config = vm
        .and_then(|id| env.state.vms.iter().find(|v| v.vm_id == id))
        .map(|v| &v.config.tools);
    let Some(config) = config.filter(|c| c.enabled) else {
        *tools = Default::default();
        caps.retain(|c| !c.is_integration());
        return;
    };
    theme::divider(ui);
    small(ui, "Guest Tools");
    for (cap, label) in INTEGRATIONS {
        let enabled = match cap {
            GuestExec => config.guest_exec,
            Clipboard => config.clipboard,
            FilesTransfer => config.files_transfer,
            UiInspect => config.ui_inspect,
            UiAct => config.ui_act,
            _ => false,
        };
        let mut on = enabled && caps.contains(&cap);
        ui.add_enabled(editable && enabled, egui::Checkbox::new(&mut on, label));
        if on {
            caps.insert(cap);
        } else {
            caps.remove(&cap);
        }
    }
    if caps.contains(&UiAct) {
        caps.insert(UiInspect);
        caps.insert(VmInput);
    }
    tools
        .shares
        .retain(|name, _| config.shares.iter().any(|s| &s.name == name));
    for share in &config.shares {
        ui.horizontal(|ui| {
            let mut read = tools.shares.contains_key(&share.name);
            let mut write =
                tools.shares.get(&share.name).copied().unwrap_or(false) && share.writable;
            ui.add_enabled(
                editable,
                egui::Checkbox::new(&mut read, format!("Shared folder: {}", share.name)),
            );
            ui.add_enabled(
                editable && read && share.writable,
                egui::Checkbox::new(&mut write, "Write"),
            );
            if read {
                tools.shares.insert(share.name.clone(), write);
            } else {
                tools.shares.remove(&share.name);
            }
        });
    }
    caps.remove(&ShareRead);
    caps.remove(&ShareWrite);
    if !tools.shares.is_empty() {
        caps.insert(ShareRead);
    }
    if tools.shares.values().any(|write| *write) {
        caps.insert(ShareWrite);
    }
    tools.usb_devices.retain(|d| config.usb_devices.contains(d));
    for device in &config.usb_devices {
        let mut on = tools.usb_devices.contains(device);
        if ui
            .add_enabled(
                editable,
                egui::Checkbox::new(&mut on, format!("USB device: {device}")),
            )
            .changed()
        {
            if on {
                tools.usb_devices.insert(device.clone());
            } else {
                tools.usb_devices.remove(device);
            }
        }
    }
    if tools.usb_devices.is_empty() {
        caps.remove(&Usb);
    } else {
        caps.insert(Usb);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readable_numbers_and_times() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(10_000), "10,000");
        assert_eq!(thousands(1_000_000), "1,000,000");
        let t = |ms| UtcTimestamp::from_unix_millis(ms).unwrap();
        assert_eq!(time_left(t(0), t(45_000)), "45 s left");
        assert_eq!(time_left(t(0), t(52 * 60_000)), "52 min left");
        assert_eq!(time_left(t(0), t(65 * 60_000)), "1 h 05 min left");
        assert_eq!(time_left(t(10), t(0)), "time is up");
        assert_eq!(countdown(t(0), t(252_000)), "4:12");
        assert_eq!(clock(t(1_791_709_920_000)), "09:12:00 UTC");
    }

    #[test]
    fn standard_limits_are_the_supervisor_default() {
        assert_eq!(QuotaPreset::Standard.quotas(), AGENT_DEFAULT_QUOTAS);
        for q in QuotaPreset::ALL {
            assert!(
                q.quotas().max_screenshot_bytes <= lightvm_proto::ipc::AGENT_MAX_SCREENSHOT_BYTES
            );
        }
    }

    #[test]
    fn dangerous_capabilities_are_never_preselected() {
        let req = SessionRequestInfo {
            request_id: 1,
            connection_id: 1,
            client_name: "c".into(),
            peer_pid: None,
            purpose: "p".into(),
            requested_vms: vec![],
            requested_capabilities: [Capability::VmReset, Capability::VmStop, Capability::VmInput]
                .into(),
            requested_endpoints: Vec::new(),
            verification_code: "123-456".into(),
            requested_at: UtcTimestamp::from_unix_millis(0).unwrap(),
            expires_at: UtcTimestamp::from_unix_millis(300_000).unwrap(),
        };
        let f = ApproveForm::new(&req, &[]);
        assert!(f.caps.contains(&Capability::VmInput));
        assert!(!f.caps.contains(&Capability::VmReset));
        assert!(!f.caps.contains(&Capability::VmStop));
        assert_eq!(f.vm, None);
        // Incomplete: no VM.
        assert!(f.approval().is_none());
        // One-click: input handed over, the rest listed as not granted.
        let q = quick_form(&req, &[], None, &NO_REMEMBERED);
        assert!(q.give_input);
        assert_eq!(not_granted_text(&req, &q), "stop the VM; reset the VM");
    }

    fn vm_with_tools(vm_id: VmId, tools: lightvm_proto::ToolsConfig) -> VmSummary {
        let name = lightvm_proto::VmName::parse("lab").unwrap();
        VmSummary {
            vm_id,
            name: name.clone(),
            state: lightvm_proto::VmState::Stopped,
            run_id: None,
            last_run_id: None,
            config: lightvm_proto::VmConfig {
                tools,
                name,
                guest_os: lightvm_proto::GuestOs::UbuntuLtsX86_64,
                vcpus: 2,
                memory_mib: 4096,
                disk_gib: 32,
                network: lightvm_proto::NetworkProfile::Offline,
                endpoints: Vec::new(),
                install_media: None,
                data_media: None,
                firmware: lightvm_proto::Firmware::Uefi,
                limits: Default::default(),
                imported: None,
            },
            config_revision: 1,
            disk_used_bytes: None,
            baselines: Default::default(),
            snapshots: Default::default(),
            start: Default::default(),
            vcpu_halt: None,
            network_refused: None,
        }
    }

    /// One-click approval grants everything the agent asked for that the
    /// VM offers: guest Tools, shared folders (writing where asked and
    /// allowed), network endpoints, capabilities that can lose work.
    #[test]
    fn allow_grants_everything_asked_that_the_vm_offers() {
        use lightvm_proto::Capability::*;
        let vm = VmId::new_v7();
        let share = |name: &str, writable| lightvm_proto::ToolShare {
            name: name.into(),
            root: r"C:\src".into(),
            writable,
        };
        let tools = lightvm_proto::ToolsConfig {
            enabled: true,
            guest_exec: true,
            files_transfer: true,
            ui_inspect: true,
            shares: vec![share("src", false), share("out", true)],
            ..Default::default()
        };
        let mut v = vm_with_tools(vm, tools);
        v.config.network = lightvm_proto::NetworkProfile::Endpoints;
        v.config.endpoints = vec![lightvm_proto::NetworkEndpoint {
            name: "sql.lan".into(),
            host: "192.168.1.5".into(),
            port: 1433,
            virtual_ip: lightvm_proto::FIRST_ENDPOINT_IP,
            aliases: Vec::new(),
        }];
        let vms = [v];
        let req = SessionRequestInfo {
            request_id: 1,
            connection_id: 1,
            client_name: "c".into(),
            peer_pid: None,
            purpose: "build [shares requested: src (write), out (write), nope]".into(),
            requested_vms: vec![vm],
            requested_capabilities: [
                VmList,
                VmScreenshot,
                VmReset,
                GuestExec,
                FilesTransfer,
                Clipboard,
                ShareRead,
                ShareWrite,
                NetworkEndpoints,
            ]
            .into(),
            requested_endpoints: vec!["SQL.lan.".into(), "web.lan".into()],
            verification_code: "123-456".into(),
            requested_at: UtcTimestamp::from_unix_millis(0).unwrap(),
            expires_at: UtcTimestamp::from_unix_millis(300_000).unwrap(),
        };
        let q = quick_form(&req, &vms, Some(vm), &RememberedGrants::new());
        for c in [
            VmList,
            VmStatus,
            VmScreenshot,
            VmReset,
            GuestExec,
            FilesTransfer,
            ShareRead,
            ShareWrite,
        ] {
            assert!(q.caps.contains(&c), "{c:?} missing: {:?}", q.caps);
        }
        assert!(!q.caps.contains(&Clipboard), "off in the VM settings");
        // "src" is read-only in the settings, "nope" does not exist.
        assert_eq!(
            q.tools.shares,
            [("out".to_owned(), true), ("src".to_owned(), false)].into()
        );
        assert_eq!(q.endpoints, ["sql.lan".to_owned()].into());
        let a = q.approval().unwrap();
        assert!(a.capabilities.contains(&NetworkEndpoints));
        assert_eq!(
            not_granted_text(&req, &q),
            "use the guest clipboard; shared folders src (write), nope; network endpoints web.lan"
        );
        assert_eq!(
            requested_shares("x [shares requested: a, b (write)]"),
            vec![("a".to_owned(), false), ("b".to_owned(), true)]
        );
        assert!(requested_shares("no hint").is_empty());
    }

    /// What the user allowed on a VM is ticked again at the next request
    /// for that VM, one-click approval included, as far as the VM still
    /// offers it.
    #[test]
    fn last_allowed_access_is_offered_again() {
        use lightvm_proto::Capability::*;
        let vm = VmId::new_v7();
        let other = VmId::new_v7();
        let share = |name: &str, writable| lightvm_proto::ToolShare {
            name: name.into(),
            root: r"C:\src".into(),
            writable,
        };
        let tools = lightvm_proto::ToolsConfig {
            enabled: true,
            guest_exec: true,
            files_transfer: true,
            ui_act: true,
            ui_inspect: true,
            shares: vec![share("src", false)],
            ..Default::default()
        };
        let vms = [
            vm_with_tools(vm, tools.clone()),
            vm_with_tools(other, tools),
        ];
        let req = SessionRequestInfo {
            request_id: 1,
            connection_id: 1,
            client_name: "c".into(),
            peer_pid: None,
            purpose: "p".into(),
            requested_vms: vec![vm],
            requested_capabilities: [VmList, VmStatus, VmScreenshot].into(),
            requested_endpoints: Vec::new(),
            verification_code: "123-456".into(),
            requested_at: UtcTimestamp::from_unix_millis(0).unwrap(),
            expires_at: UtcTimestamp::from_unix_millis(300_000).unwrap(),
        };
        // The user allowed Tools, a reset and a shared folder last time.
        let mut first = ApproveForm::new(&req, &vms);
        assert_eq!(first.vm, Some(vm));
        first.caps.extend([
            GuestExec, UiAct, UiInspect, VmInput, VmReset, ShareRead, ShareWrite,
        ]);
        first.tools.shares.insert("src".into(), true);
        first.tools.shares.insert("gone".into(), false);
        first.give_input = true;
        first.duration_s = DURATIONS[2].0;
        // Clipboard was allowed once, the VM no longer offers it.
        let mut g = RememberedGrant::of(&first.approval().unwrap());
        g.capabilities.insert(Clipboard);
        g.capabilities.insert(NetworkEndpoints);
        let remembered: RememberedGrants = [(vm, g)].into();

        let q = quick_form(&req, &vms, Some(vm), &remembered);
        for c in [
            VmList,
            VmStatus,
            VmScreenshot,
            GuestExec,
            UiAct,
            UiInspect,
            VmInput,
            VmReset,
            ShareRead,
        ] {
            assert!(q.caps.contains(&c), "{c:?} missing: {:?}", q.caps);
        }
        assert!(!q.caps.contains(&Clipboard), "no longer offered by the VM");
        assert!(!q.caps.contains(&NetworkEndpoints));
        // The share is still there but no longer writable; "gone" is gone.
        assert_eq!(q.tools.shares, [("src".to_owned(), false)].into());
        assert!(!q.caps.contains(&ShareWrite));
        assert!(q.give_input);
        assert_eq!(q.duration_s, DURATIONS[2].0);
        assert_eq!(not_granted_text(&req, &q), "");
        // Another VM: only the safe defaults.
        let o = quick_form(&req, &vms, Some(other), &remembered);
        assert!(!o.caps.contains(&GuestExec) && !o.caps.contains(&VmReset));
        assert_eq!(o.duration_s, DURATIONS[1].0);
        // Tools turned off on the VM: no Tools capability comes back.
        let off = [vm_with_tools(vm, Default::default())];
        let f = quick_form(&req, &off, Some(vm), &remembered);
        assert!(f.caps.iter().all(|c| !c.is_integration()), "{:?}", f.caps);
        assert!(f.tools.shares.is_empty());
        assert!(f.caps.contains(&VmReset));
    }

    #[test]
    fn remembered_grant_drops_endpoints() {
        let a = SessionApproval {
            tools: Default::default(),
            vm_id: VmId::new_v7(),
            capabilities: [Capability::VmList, Capability::NetworkEndpoints].into(),
            duration_s: 900,
            quotas: None,
            lease_ms: None,
            give_input: false,
            network_endpoints: vec!["web".into()],
        };
        let g = RememberedGrant::of(&a);
        assert_eq!(g.capabilities, [Capability::VmList].into());
        assert_eq!(g.duration_s, 900);
    }
}
