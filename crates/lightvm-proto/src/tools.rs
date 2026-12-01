//! Explicitly approved host integration (ADR-0031/0034/0036). Host paths
//! occur only in user-owned VM settings; agent tools accept share names.

use std::collections::{BTreeMap, BTreeSet};
use std::io;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{Capability, CapabilitySet, PublicError};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolCall {
    /// Start one command in the guest user session. Poll without replaying it.
    ExecStart {
        command: String,
        timeout_ms: u32,
    },
    ExecPoll {
        job: u64,
    },
    ExecCancel {
        job: u64,
    },

    ClipboardRead,
    ClipboardWrite {
        text: String,
    },
    /// Bounded RGBA image stream, independent of the file-transfer grant.
    ClipboardImage {
        request: crate::ToolFileRequest,
    },
    UiTree {
        max_depth: u32,
        max_nodes: u32,
    },
    UiInvoke {
        tree: u64,
        element: u32,
        action: ToolUiAction,
        value: Option<String>,
    },
    File {
        request: crate::ToolFileRequest,
    },
    /// Type Unicode text into the focused guest control, independently of
    /// the guest keyboard layout (Windows: `SendInput` with
    /// `KEYEVENTF_UNICODE`). `\n`, `\r\n` and `\r` press Enter, `\t`
    /// presses Tab. Needs ui.act and input ownership.
    TypeText {
        text: String,
    },
    /// Host-side: cancel one inbox upload of this caller (`transfer`) or all
    /// of them (no `transfer`). The guest drops the partial file and frees
    /// its slot. Needs files.transfer.
    FileAbort {
        #[serde(default)]
        transfer: Option<String>,
    },
    /// Host-side recovery: close both guest Tools channels of this run. The
    /// guest cancels all its transfers and reconnects by itself (no guest
    /// reboot). Needs any granted Tools capability.
    ToolsReset,
}

/// Longest guest command runtime accepted by `exec_start` (1 hour).
pub const TOOL_MAX_EXEC_TIMEOUT_MS: u32 = 3_600_000;
/// Longest text of one `type_text` call, in characters (Unicode scalar
/// values; a character outside the BMP is one character, two UTF-16 units).
pub const TOOL_MAX_TYPE_TEXT_CHARS: usize = 4096;
/// Longest text of one `type_text` call, in UTF-8 bytes.
pub const TOOL_MAX_TYPE_TEXT_BYTES: usize = 16 * 1024;
/// Smallest guest clock drift corrected by the clock sync, in milliseconds.
pub const TOOL_CLOCK_THRESHOLD_MS: u32 = 2000;

/// Text of a `type_text` call within bounds: 1..=[`TOOL_MAX_TYPE_TEXT_CHARS`]
/// characters and [`TOOL_MAX_TYPE_TEXT_BYTES`] bytes, no control
/// characters other than `\n`, `\r` and `\t`. The message names the limit.
pub fn validate_type_text(text: &str) -> Result<(), String> {
    if text.is_empty() {
        return Err("type_text text is empty".into());
    }
    if text.len() > TOOL_MAX_TYPE_TEXT_BYTES {
        return Err(format!(
            "type_text text {} bytes above maximum {TOOL_MAX_TYPE_TEXT_BYTES}",
            text.len()
        ));
    }
    let chars = text.chars().count();
    if chars > TOOL_MAX_TYPE_TEXT_CHARS {
        return Err(format!(
            "type_text text {chars} characters above maximum {TOOL_MAX_TYPE_TEXT_CHARS}"
        ));
    }
    if let Some(i) = text
        .chars()
        .position(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(format!(
            "type_text text has a control character at position {i} (only \\n, \\r and \\t are allowed)"
        ));
    }
    Ok(())
}

impl ToolCall {
    /// `true` for operations served by the host alone, never sent to the guest.
    #[must_use]
    pub const fn host_only(&self) -> bool {
        matches!(self, Self::FileAbort { .. } | Self::ToolsReset)
    }

    pub fn capability(&self) -> Capability {
        match self {
            Self::ClipboardRead | Self::ClipboardWrite { .. } | Self::ClipboardImage { .. } => {
                Capability::Clipboard
            }
            Self::ExecStart { .. } | Self::ExecPoll { .. } | Self::ExecCancel { .. } => {
                Capability::GuestExec
            }
            Self::UiTree { .. } => Capability::UiInspect,
            Self::UiInvoke { .. } | Self::TypeText { .. } => Capability::UiAct,
            Self::File { .. } | Self::FileAbort { .. } => Capability::FilesTransfer,
            // Nominal: the supervisor accepts any granted Tools capability.
            Self::ToolsReset => Capability::FilesTransfer,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ToolUiAction {
    Invoke,
    SetValue,
    Select,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolUiNode {
    pub id: u32,
    pub parent: Option<u32>,
    pub control_type: String,
    pub name: String,
    pub automation_id: String,
    pub value: Option<String>,
    pub enabled: bool,
    pub focused: bool,
    pub rect: [i32; 4],
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolReply {
    Exec {
        job: u64,
        running: bool,
        exit_code: Option<i32>,
        stdout: String,
        stderr: String,
        truncated: bool,
        timed_out: bool,
        cancelled: bool,
    },
    Ok,
    Clipboard {
        text: String,
    },
    ClipboardImage {
        reply: crate::ToolFileReply,
    },
    Tree {
        tree: u64,
        nodes: Vec<ToolUiNode>,
        truncated: bool,
    },
    File {
        reply: crate::ToolFileReply,
    },
    Error {
        code: String,
    },
    /// Host receipt of a committed inbox upload: declared size and SHA-256
    /// (verified by the guest at commit). `verified` is `true` when a
    /// listing after the commit showed the file with that size.
    Committed {
        size: u64,
        sha256: String,
        verified: bool,
    },
    /// Host result of `file_abort`: uploads cancelled.
    Aborted {
        transfers: u32,
    },
    /// Guest result of the supervisor clock sync (never an agent call):
    /// guest clock minus host UTC time before any correction, whether the
    /// guest set its clock and, when a needed correction failed, why
    /// (`clock_denied`: no right to set the clock).
    Clock {
        drift_ms: i64,
        set: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<ToolShare>,
    #[serde(default)]
    pub clipboard: bool,
    #[serde(default)]
    pub files_transfer: bool,
    #[serde(default)]
    pub ui_inspect: bool,
    #[serde(default)]
    pub ui_act: bool,
    #[serde(default)]
    pub guest_exec: bool,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub usb_devices: BTreeSet<String>,
    /// Keep the guest clock on the host UTC time: the supervisor sends it
    /// after each Tools connection and every 10 minutes; the guest sets its
    /// clock when it is more than 2 s off. On by default; turn it off to
    /// test software with a guest date of its own. Host-initiated, not an
    /// agent capability.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub clock_sync: bool,
}

fn yes() -> bool {
    true
}
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_yes(v: &bool) -> bool {
    *v
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            shares: Vec::new(),
            clipboard: false,
            files_transfer: false,
            ui_inspect: false,
            ui_act: false,
            guest_exec: false,
            usb_devices: BTreeSet::new(),
            clock_sync: true,
        }
    }
}

/// Last guest clock check of a run (ADR-0031): the supervisor sends the
/// host UTC time after each authenticated Tools connection and every
/// 10 minutes; the guest sets its clock when it is more than 2 s off.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolsClockStatus {
    /// When the host sent its time.
    pub checked_at: crate::UtcTimestamp,
    /// Guest clock minus host UTC time before any correction, in
    /// milliseconds (positive: the guest is ahead). Absent when the guest
    /// did not report it. Still reported when the guest may not set it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drift_ms: Option<i64>,
    /// The guest set its clock to the host time.
    pub corrected: bool,
    /// Why the check failed: `clock_denied` (the guest Tools lack the right
    /// to set the clock), `unsupported` (older guest Tools), `tools_timeout`
    /// or another guest code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolShare {
    pub name: String,
    /// Host folder chosen explicitly in the user UI. Never sent to agents
    /// or the guest; the supervisor opens it without following links.
    pub root: String,
    #[serde(default)]
    pub writable: bool,
}

/// Named subsets granted by the user. Booleans in `shares` denote write
/// permission; feature capabilities remain independently required.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolGrant {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub shares: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub usb_devices: BTreeSet<String>,
}

impl ToolGrant {
    pub fn is_empty(&self) -> bool {
        self.shares.is_empty() && self.usb_devices.is_empty()
    }
}

/// Names are also URL path components and Windows mapping names.
pub fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 48
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && name.as_bytes()[0].is_ascii_alphabetic()
}

impl ToolsConfig {
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    pub fn validate(&self) -> Result<(), PublicError> {
        let bad = |m| PublicError::invalid_argument(m).with_detail("field", "tools");
        if self.shares.len() > 32 || self.usb_devices.len() > 16 {
            return Err(bad("too many Tools shares or devices"));
        }
        if self.ui_act && !self.ui_inspect {
            return Err(bad("UI actions require UI inspection"));
        }
        let mut names = BTreeSet::new();
        for share in &self.shares {
            if !valid_tool_name(&share.name) || !names.insert(share.name.to_ascii_lowercase()) {
                return Err(bad("invalid or duplicate share name"));
            }
            if share.root.is_empty()
                || share.root.len() > 4096
                || share.root.chars().any(char::is_control)
                || !std::path::Path::new(&share.root).is_absolute()
            {
                return Err(bad("share root must be an absolute local folder"));
            }
        }
        if self.usb_devices.iter().any(|n| !valid_tool_name(n)) {
            return Err(bad("invalid USB device name"));
        }
        Ok(())
    }

    pub fn validate_grant(
        &self,
        capabilities: &CapabilitySet,
        grant: &ToolGrant,
    ) -> Result<(), PublicError> {
        let denied = |m| PublicError::invalid_argument(m).with_detail("field", "tools");
        let requested = capabilities.iter().any(|c| c.is_integration()) || !grant.is_empty();
        if requested && !self.enabled {
            return Err(denied("LightVM Tools are disabled for this VM"));
        }
        for (name, write) in &grant.shares {
            let Some(share) = self.shares.iter().find(|s| s.name == *name) else {
                return Err(denied("share is not configured on this VM"));
            };
            if !capabilities.contains(&Capability::ShareRead)
                || (*write && (!share.writable || !capabilities.contains(&Capability::ShareWrite)))
            {
                return Err(denied(
                    "share permissions exceed the configured or granted access",
                ));
            }
        }
        if capabilities.contains(&Capability::ShareWrite)
            && !capabilities.contains(&Capability::ShareRead)
        {
            return Err(denied("share.write requires share.read"));
        }
        for (cap, configured) in [
            (Capability::Clipboard, self.clipboard),
            (Capability::FilesTransfer, self.files_transfer),
            (Capability::UiInspect, self.ui_inspect),
            (Capability::UiAct, self.ui_act),
            (Capability::GuestExec, self.guest_exec),
        ] {
            if capabilities.contains(&cap) && !configured {
                return Err(denied("integration is not enabled for this VM"));
            }
        }
        if capabilities.contains(&Capability::UiAct)
            && !capabilities.contains(&Capability::UiInspect)
        {
            return Err(denied("ui.act requires ui.inspect"));
        }
        if !grant.usb_devices.is_subset(&self.usb_devices)
            || (!grant.usb_devices.is_empty() && !capabilities.contains(&Capability::Usb))
        {
            return Err(denied(
                "USB devices exceed the configured or granted access",
            ));
        }
        Ok(())
    }
}

impl ToolReply {
    pub fn validate(&self) -> io::Result<()> {
        match self {
            Self::Exec {
                job,
                running,
                exit_code,
                stdout,
                stderr,
                timed_out,
                cancelled,
                ..
            } if *job == 0
                || stdout.len() > 6144
                || stderr.len() > 6144
                || (!*running && exit_code.is_none())
                || (*running && (exit_code.is_some() || *timed_out || *cancelled)) =>
            {
                Err(invalid_reply("invalid execution reply"))
            }
            Self::Clipboard { text } if text.len() > 64 * 1024 || text.contains('\0') => {
                Err(invalid_reply("clipboard text out of bounds"))
            }
            Self::Tree { nodes, .. } => {
                if nodes.len() > 1000 {
                    return Err(invalid_reply("tree too large"));
                }
                let mut seen = BTreeSet::new();
                for n in nodes {
                    if n.parent.is_some_and(|p| !seen.contains(&p)) || !seen.insert(n.id) {
                        return Err(invalid_reply("invalid tree links"));
                    }
                    for s in [&n.control_type, &n.name, &n.automation_id]
                        .into_iter()
                        .chain(n.value.as_ref())
                    {
                        if s.len() > 4096
                            || s.chars()
                                .any(|c| c.is_control() && !matches!(c, '\n' | '\t'))
                        {
                            return Err(invalid_reply("invalid UI text"));
                        }
                    }
                    if n.rect[2] < 0 || n.rect[3] < 0 {
                        return Err(invalid_reply("invalid UI rectangle"));
                    }
                }
                Ok(())
            }
            Self::File { reply } | Self::ClipboardImage { reply } => reply.validate(),
            Self::Error { code }
            | Self::Clock {
                code: Some(code), ..
            } if code.is_empty()
                || code.len() > 64
                || !code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') =>
            {
                Err(invalid_reply("invalid guest error"))
            }
            Self::Clock {
                set: true, code, ..
            } if code.is_some() => Err(invalid_reply("invalid clock reply")),
            _ => Ok(()),
        }
    }
}

fn invalid_reply(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl ToolReply {
    pub fn validate_for(&self, call: &ToolCall) -> io::Result<()> {
        self.validate()?;
        let valid = match (call, self) {
            (_, Self::Error { .. }) => true,
            (ToolCall::ExecStart { .. }, Self::Exec { .. }) => true,
            (
                ToolCall::ExecPoll { job } | ToolCall::ExecCancel { job },
                Self::Exec { job: got, .. },
            ) => job == got,
            (ToolCall::ClipboardRead, Self::Clipboard { .. }) => true,
            (
                ToolCall::ClipboardWrite { .. }
                | ToolCall::UiInvoke { .. }
                | ToolCall::TypeText { .. },
                Self::Ok,
            ) => true,
            (
                ToolCall::UiTree {
                    max_depth,
                    max_nodes,
                },
                Self::Tree { nodes, .. },
            ) => {
                let mut depths = BTreeMap::new();
                nodes.len() <= *max_nodes as usize
                    && nodes.iter().all(|node| {
                        let depth = node
                            .parent
                            .map_or(0, |p| depths.get(&p).copied().unwrap_or(32) + 1);
                        depths.insert(node.id, depth);
                        depth <= *max_depth
                    })
            }
            (ToolCall::File { request }, Self::File { reply })
            | (ToolCall::ClipboardImage { request }, Self::ClipboardImage { reply }) => {
                match (request, reply) {
                    (_, crate::ToolFileReply::Error { .. }) => true,
                    (crate::ToolFileRequest::List { .. }, crate::ToolFileReply::Entries { .. }) => {
                        true
                    }
                    (
                        crate::ToolFileRequest::Read { offset, length, .. },
                        crate::ToolFileReply::Data {
                            offset: got, data, ..
                        },
                    ) => offset == got && data.len() / 2 <= *length as usize,
                    (
                        crate::ToolFileRequest::Begin { .. },
                        crate::ToolFileReply::Transfer { .. },
                    ) => true,
                    (
                        crate::ToolFileRequest::Write { .. }
                        | crate::ToolFileRequest::Commit { .. }
                        | crate::ToolFileRequest::Cancel { .. },
                        crate::ToolFileReply::Ok,
                    ) => true,
                    _ => false,
                }
            }
            _ => false,
        };
        if valid {
            Ok(())
        } else {
            Err(invalid_reply("reply does not match request"))
        }
    }
}
impl std::fmt::Debug for ToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCall")
            .field("capability", &self.capability())
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for ToolReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exec { job, running, .. } => f
                .debug_struct("Exec")
                .field("job", job)
                .field("running", running)
                .finish_non_exhaustive(),
            Self::Ok => f.write_str("Ok"),
            Self::Clipboard { text } => f
                .debug_struct("Clipboard")
                .field("bytes", &text.len())
                .finish_non_exhaustive(),
            Self::Tree {
                tree,
                nodes,
                truncated,
            } => f
                .debug_struct("Tree")
                .field("tree", tree)
                .field("nodes", &nodes.len())
                .field("truncated", truncated)
                .finish(),
            Self::File { reply } => f.debug_tuple("File").field(reply).finish(),
            Self::ClipboardImage { reply } => f.debug_tuple("ClipboardImage").field(reply).finish(),
            Self::Error { code } => f.debug_tuple("Error").field(code).finish(),
            Self::Committed { size, verified, .. } => f
                .debug_struct("Committed")
                .field("size", size)
                .field("verified", verified)
                .finish_non_exhaustive(),
            Self::Aborted { transfers } => f
                .debug_struct("Aborted")
                .field("transfers", transfers)
                .finish(),
            Self::Clock {
                drift_ms,
                set,
                code,
            } => f
                .debug_struct("Clock")
                .field("drift_ms", drift_ms)
                .field("set", set)
                .field("code", code)
                .finish(),
        }
    }
}
