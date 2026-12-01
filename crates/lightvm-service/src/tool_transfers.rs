//! Host bookkeeping of guest inbox uploads (who began them, declared size
//! and SHA-256, progress, last activity) and the mapping of guest Tools
//! failures to stable public errors.
//!
//! The guest keeps at most a few upload slots and frees them only on
//! commit, cancel or when its control connection closes. The registry lets
//! the supervisor cancel what an agent left behind (idle expiry, `file_abort`)
//! and refuse chunks for transfers the guest no longer has.
//!
//! Error details: `reason` is a stable machine-readable string
//! (`already_exists`, `transfer_unknown`, `tools_disconnected`, `tools_timeout`,
//! `commit_not_visible`, `invalid_request` or the guest code); `guest_code`
//! is the raw code returned by the guest, when there is one.

use std::collections::BTreeMap;
use std::io;
use std::time::{Duration, Instant};

use lightvm_proto::{ErrorCode, PublicError, RunId, SessionId, VmId};

/// An upload without any call for this long is cancelled in the guest.
pub const TRANSFER_IDLE: Duration = Duration::from_secs(120);
/// Uploads one caller may keep open on a VM (the guest has 8 slots).
pub const MAX_TRANSFERS_PER_CALLER: usize = 8;

/// One guest inbox upload, from `begin` to `commit` or `cancel`.
#[derive(Clone, Debug)]
pub struct HostTransfer {
    pub run: RunId,
    /// Agent session that began it (`None`: the user interface).
    pub owner: Option<SessionId>,
    /// Control connection generation at `begin`.
    pub generation: Option<u64>,
    pub path: Vec<String>,
    pub size: u64,
    pub sha256: String,
    /// Bytes acknowledged by the guest (the next expected offset).
    pub written: u64,
    pub last: Instant,
    pub replace: bool,
    /// The target existed when the upload began.
    pub target_existed: bool,
    /// A chunk or commit failed without a guest answer (timeout): the guest
    /// state is unknown, so only `cancel`/`file_abort` (or expiry) remain.
    pub failed: bool,
}

/// Open uploads by VM and guest transfer id.
#[derive(Debug, Default)]
pub struct TransferRegistry {
    map: BTreeMap<(VmId, String), HostTransfer>,
}

fn unknown_transfer() -> PublicError {
    PublicError::not_found(
        "unknown upload: it was committed, cancelled, expired after 120 s idle, aborted, or the guest Tools reconnected; begin it again",
    )
    .with_detail("reason", "transfer_unknown")
}

impl TransferRegistry {
    pub fn insert(&mut self, vm: VmId, id: String, transfer: HostTransfer) {
        self.map.insert((vm, id), transfer);
    }
    /// The caller's open upload `id` in this run.
    pub fn owned(
        &mut self,
        vm: VmId,
        run: RunId,
        owner: Option<SessionId>,
        id: &str,
    ) -> Result<&mut HostTransfer, PublicError> {
        match self.map.get_mut(&(vm, id.to_owned())) {
            Some(t) if t.run == run && t.owner == owner => Ok(t),
            Some(t) if t.run == run => Err(PublicError::permission_denied(
                "the upload belongs to another caller",
            )),
            _ => Err(unknown_transfer()),
        }
    }
    /// `true` if `id` is an upload of another caller.
    pub fn foreign(&self, vm: VmId, owner: Option<SessionId>, id: &str) -> bool {
        self.map
            .get(&(vm, id.to_owned()))
            .is_some_and(|t| t.owner != owner)
    }
    pub fn get(&self, vm: VmId, id: &str) -> Option<&HostTransfer> {
        self.map.get(&(vm, id.to_owned()))
    }
    pub fn get_mut(&mut self, vm: VmId, id: &str) -> Option<&mut HostTransfer> {
        self.map.get_mut(&(vm, id.to_owned()))
    }
    pub fn remove(&mut self, vm: VmId, id: &str) -> Option<HostTransfer> {
        self.map.remove(&(vm, id.to_owned()))
    }
    /// Uploads of one caller in one run.
    pub fn ids_of(&self, vm: VmId, run: RunId, owner: Option<SessionId>) -> Vec<String> {
        self.map
            .iter()
            .filter(|((v, _), t)| *v == vm && t.run == run && t.owner == owner)
            .map(|((_, id), _)| id.clone())
            .collect()
    }
    /// Removes every upload of a VM (Tools reset).
    pub fn clear_vm(&mut self, vm: VmId) -> usize {
        let before = self.map.len();
        self.map.retain(|(v, _), _| *v != vm);
        before - self.map.len()
    }
    /// Removes and returns the uploads `keep` rejects.
    pub fn take_unless(
        &mut self,
        mut keep: impl FnMut(VmId, &HostTransfer) -> bool,
    ) -> Vec<(VmId, String, HostTransfer)> {
        let gone: Vec<(VmId, String)> = self
            .map
            .iter()
            .filter(|((v, _), t)| !keep(*v, t))
            .map(|(k, _)| k.clone())
            .collect();
        gone.into_iter()
            .filter_map(|(v, id)| {
                let t = self.map.remove(&(v, id.clone()))?;
                Some((v, id, t))
            })
            .collect()
    }
    /// VMs with open uploads.
    pub fn vms(&self) -> std::collections::BTreeSet<VmId> {
        self.map.keys().map(|(vm, _)| *vm).collect()
    }
    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// Failure of the guest Tools control channel.
pub fn channel_error(e: io::Error) -> PublicError {
    match e.kind() {
        io::ErrorKind::PermissionDenied => PublicError::permission_denied("Tools permission denied"),
        io::ErrorKind::NotConnected => PublicError::state_conflict(
            "LightVM Tools are not connected in the guest (tools_disconnected); open uploads are gone: wait for the guest to reconnect and begin them again",
        )
        .with_detail("reason", "tools_disconnected"),
        io::ErrorKind::TimedOut => PublicError::infrastructure(
            "guest Tools did not answer in time (tools_timeout); the outcome is unknown",
        )
        .with_detail("reason", "tools_timeout")
        .with_retryable(false),
        io::ErrorKind::WouldBlock => {
            PublicError::vm_busy("guest Tools request queue is full; retry")
        }
        io::ErrorKind::InvalidData => {
            PublicError::infrastructure("guest Tools returned invalid data")
        }
        _ => PublicError::infrastructure("guest Tools request failed"),
    }
}

/// A request refused before anything reached the guest; the message names
/// the violated limit.
pub fn invalid_request(e: io::Error) -> PublicError {
    PublicError::invalid_argument(format!("invalid Tools request: {e}"))
        .with_detail("reason", "invalid_request")
}

/// The target already exists in the guest inbox.
pub fn already_exists() -> PublicError {
    PublicError::state_conflict(
        "the file already exists in the guest inbox (already_exists); pass replace=true to overwrite it or choose another name",
    )
    .with_detail("reason", "already_exists")
}

/// A guest file operation answered with an error code. `op` names the
/// request (`list`, `read`, `begin`, `write`, `commit`, `cancel`, `image`).
pub fn guest_file_error(code: &str, op: &str) -> PublicError {
    let (kind, message) = match code {
        "already_exists" => (
            ErrorCode::StateConflict,
            "the file already exists in the guest inbox; pass replace=true to overwrite it",
        ),
        "not_found" => (ErrorCode::NotFound, "guest file or folder not found"),
        "permission_denied" | "access_denied" => (
            ErrorCode::PermissionDenied,
            "the guest refused access to the file",
        ),
        "checksum_mismatch" | "sha256_mismatch" | "size_mismatch" => (
            ErrorCode::InvalidArgument,
            "the uploaded data does not match the declared size or sha256",
        ),
        "no_space" | "disk_full" | "resource_limit" | "directory_limit" | "too_many_transfers" => (
            ErrorCode::ResourceLimit,
            "a guest Tools limit was reached",
        ),
        "file_transfer_active" | "busy" => (
            ErrorCode::VmBusy,
            "the guest Tools are busy with a file transfer",
        ),
        _ => (
            ErrorCode::StateConflict,
            "the guest refused the file operation",
        ),
    };
    let tail = match op {
        "write" | "commit" => "; the guest cancelled the upload: begin it again",
        _ => "",
    };
    PublicError::new(kind, format!("{message} ({code}, {op}){tail}"))
        .with_detail("reason", code)
        .with_detail("guest_code", code)
        .with_detail("operation", op)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_codes_map_to_stable_errors_with_details() {
        for (code, expected) in [
            ("already_exists", ErrorCode::StateConflict),
            ("not_found", ErrorCode::NotFound),
            ("permission_denied", ErrorCode::PermissionDenied),
            ("checksum_mismatch", ErrorCode::InvalidArgument),
            ("directory_limit", ErrorCode::ResourceLimit),
            ("file_transfer_active", ErrorCode::VmBusy),
            ("file_operation_refused", ErrorCode::StateConflict),
        ] {
            let e = guest_file_error(code, "commit");
            assert_eq!(e.code, expected, "{code}");
            let details = e.details.unwrap();
            assert_eq!(details["guest_code"], code);
            assert_eq!(details["operation"], "commit");
            assert!(e.message.contains(code) && e.message.contains("begin it again"));
        }
    }

    #[test]
    fn channel_errors_are_stable() {
        let e = channel_error(io::ErrorKind::NotConnected.into());
        assert_eq!(e.code, ErrorCode::StateConflict);
        assert!(e.message.contains("tools_disconnected"));
        assert_eq!(e.details.unwrap()["reason"], "tools_disconnected");
        let e = channel_error(io::ErrorKind::TimedOut.into());
        assert_eq!(e.code, ErrorCode::InfrastructureError);
        assert!(!e.retryable);
        assert_eq!(e.details.unwrap()["reason"], "tools_timeout");
    }
}
