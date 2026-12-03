//! Fake implementations for headless tests: no QEMU process, no VM files.
//! The core (`vm_core::Core`) is real; the VM backend, the host (Emergency
//! Stop, agent sessions) and, optionally, the catalog and audit in memory are
//! fake. They are not part of the product: the binary always uses the real
//! adapters ([`crate::adapters`]).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use lightvm_proto::ipc::StopReason;
use lightvm_proto::{
    AuditEvent, BackendObservation, BaselineId, Caller, DisplayGeometry, GuestOs, HostCapacity,
    ImageFormat, InputEvent, Label, MediaEntry, MediaId, MediaKind, MediaLocation, MediaRecord,
    NetworkProfile, OperationId, OperationRecord, PublicError, RunEndReason, RunId, RunRecord,
    Screenshot, Sha256Digest, UtcTimestamp, VmConfig, VmId, VmName, VmRecord, VmState,
};
use vm_core::media::{ObservedMediaFacts, VerifiedMedia};
use vm_core::ports::{AuditSink, CatalogStore, MediaInspector, StoredStandingGrant, VmBackend};

use crate::engine::{
    BackendPort, BaselinePort, CoreEngine, GuardedMedia, ImageTool, ImportCopied, ImportJob,
    MediaGuardPort, MediaImportPort, StartDisks, VmEngine, core_config,
};
use crate::supervisor::{Backend, EmergencyOutcome, EmergencyStop, ParentLossPolicy};

/// Log of the calls received by the fake implementations.
pub type Calls = Arc<Mutex<Vec<String>>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn push(calls: &Calls, s: impl Into<String>) {
    lock(calls).push(s.into());
}

/// Gate that blocks the fake backend until it is opened (queue tests).
#[derive(Debug, Default)]
pub struct Gate {
    open: Mutex<bool>,
    cv: Condvar,
}

impl Gate {
    /// Closed gate.
    pub fn closed() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Opens the gate.
    pub fn open(&self) {
        *lock(&self.open) = true;
        self.cv.notify_all();
    }

    /// Closes the gate again: the fake backend blocks at its next
    /// observation (a stuck supervisor, F4 stop-latency tests).
    pub fn close(&self) {
        *lock(&self.open) = false;
    }

    /// `true` once opened.
    pub fn is_open(&self) -> bool {
        *lock(&self.open)
    }

    fn wait(&self) {
        let mut g = lock(&self.open);
        while !*g {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Fake host capacity: accelerator, capture and input available.
pub fn host_capacity() -> HostCapacity {
    HostCapacity {
        logical_cpus: 8,
        total_memory_mib: 16 * 1024,
        reserved_memory_mib: 2 * 1024,
        free_storage_gib: 512,
        reserved_storage_gib: 16,
        accelerator_available: true,
        screenshot_available: true,
        input_available: true,
        baseline_available: false,
    }
}

/// Geometry of the fake display.
pub const FAKE_GEOMETRY: DisplayGeometry = DisplayGeometry {
    width: 1280,
    height: 800,
};

/// Test configuration valid for the MVP limits.
pub fn sample_config(name: &str) -> VmConfig {
    VmConfig {
        tools: Default::default(),
        name: VmName::parse(name).expect("valid test name"),
        guest_os: GuestOs::UbuntuLtsX86_64,
        vcpus: 2,
        memory_mib: 2048,
        disk_gib: 16,
        network: NetworkProfile::Offline,
        endpoints: Vec::new(),
        install_media: None,
        data_media: None,
        firmware: lightvm_proto::Firmware::Uefi,
        limits: Default::default(),
        imported: None,
    }
}

/// Test configuration for `guest_os` with `firmware` (ADR-0027) and the
/// suggested resources of that guest (within the MVP limits).
pub fn sample_guest_config(
    name: &str,
    guest_os: GuestOs,
    firmware: lightvm_proto::Firmware,
) -> VmConfig {
    let (vcpus, memory_mib, disk_gib) = guest_os.suggested_resources();
    VmConfig {
        guest_os,
        firmware,
        vcpus,
        memory_mib,
        disk_gib,
        ..sample_config(name)
    }
}

#[derive(Debug, Default)]
struct MemoryInner {
    vms: BTreeMap<VmId, VmRecord>,
    media: BTreeMap<MediaId, MediaEntry>,
    ops: BTreeMap<OperationId, OperationRecord>,
    runs: BTreeMap<RunId, RunRecord>,
    standing: Vec<StoredStandingGrant>,
    standing_baselines: BTreeMap<lightvm_proto::StandingGrantId, BTreeSet<BaselineId>>,
}

/// In-memory catalog.
#[derive(Debug, Default)]
pub struct MemoryStore(MemoryInner);

impl CatalogStore for MemoryStore {
    fn insert_vm(&mut self, vm: &VmRecord) -> Result<(), PublicError> {
        self.0.vms.insert(vm.id, vm.clone());
        Ok(())
    }
    fn get_vm(&self, id: VmId) -> Result<Option<VmRecord>, PublicError> {
        Ok(self.0.vms.get(&id).cloned())
    }
    fn update_vm(&mut self, vm: &VmRecord, expected_revision: u64) -> Result<(), PublicError> {
        match self.0.vms.get_mut(&vm.id) {
            Some(v) if v.config_revision == expected_revision => {
                *v = vm.clone();
                Ok(())
            }
            Some(_) => Err(PublicError::state_conflict("different revision")),
            None => Err(PublicError::not_found("VM not found")),
        }
    }
    fn list_vms(&self) -> Result<Vec<VmRecord>, PublicError> {
        Ok(self.0.vms.values().cloned().collect())
    }
    fn set_persisted_state(&mut self, id: VmId, state: VmState) -> Result<(), PublicError> {
        if let Some(v) = self.0.vms.get_mut(&id) {
            v.persisted_state = state;
        }
        Ok(())
    }
    fn insert_media(&mut self, entry: &MediaEntry) -> Result<(), PublicError> {
        self.0.media.insert(entry.record.id, entry.clone());
        Ok(())
    }
    fn get_media(&self, id: MediaId) -> Result<Option<MediaEntry>, PublicError> {
        Ok(self.0.media.get(&id).cloned())
    }
    fn upsert_operation(&mut self, op: &OperationRecord) -> Result<(), PublicError> {
        self.0.ops.insert(op.id, op.clone());
        Ok(())
    }
    fn get_operation(&self, id: OperationId) -> Result<Option<OperationRecord>, PublicError> {
        Ok(self.0.ops.get(&id).cloned())
    }
    fn insert_run(&mut self, run: &RunRecord) -> Result<(), PublicError> {
        self.0.runs.insert(run.id, run.clone());
        Ok(())
    }
    fn finish_run(
        &mut self,
        id: RunId,
        ended_at: UtcTimestamp,
        reason: RunEndReason,
    ) -> Result<(), PublicError> {
        if let Some(r) = self.0.runs.get_mut(&id) {
            r.ended_at = Some(ended_at);
            r.end_reason = Some(reason);
        }
        Ok(())
    }
    fn list_media(&self) -> Result<Vec<MediaRecord>, PublicError> {
        Ok(self.0.media.values().map(|e| e.record.clone()).collect())
    }
    fn remove_media(&mut self, id: MediaId) -> Result<(), PublicError> {
        self.0
            .media
            .remove(&id)
            .map(|_| ())
            .ok_or_else(|| PublicError::not_found("medium not found"))
    }
    fn remove_vm(&mut self, id: VmId) -> Result<(), PublicError> {
        self.0.vms.remove(&id);
        self.0.runs.retain(|_, r| r.vm_id != id);
        self.0.ops.retain(|_, o| o.vm_id != id);
        // ADR-0039: its live standing grant is revoked with it.
        for g in &mut self.0.standing {
            if g.grant.vm_id == id && g.grant.state.is_live() {
                g.grant.state = lightvm_proto::StandingGrantState::Revoked {
                    cause: lightvm_proto::StandingRevokeCause::VmDeleted,
                    at: UtcTimestamp::now(),
                };
            }
        }
        Ok(())
    }
    fn vm_disk_usage(&self, id: VmId) -> Option<u64> {
        self.0.vms.contains_key(&id).then_some(0)
    }
    fn last_run(&self, id: VmId) -> Option<RunId> {
        self.0
            .runs
            .values()
            .filter(|r| r.vm_id == id)
            .map(|r| r.id)
            .max()
    }
    fn live_standing_grant(&self) -> Result<Option<StoredStandingGrant>, PublicError> {
        Ok(self
            .0
            .standing
            .iter()
            .find(|g| g.grant.state.is_live())
            .cloned())
    }
    fn insert_standing_grant(&mut self, g: &StoredStandingGrant) -> Result<(), PublicError> {
        if g.grant.state.is_live() && self.live_standing_grant()?.is_some() {
            return Err(PublicError::state_conflict(
                "a standing grant is already live",
            ));
        }
        self.0.standing.push(g.clone());
        Ok(())
    }
    fn update_standing_grant(
        &mut self,
        g: &lightvm_proto::StandingGrant,
    ) -> Result<(), PublicError> {
        let Some(s) = self
            .0
            .standing
            .iter_mut()
            .find(|s| s.grant.grant_id == g.grant_id)
        else {
            return Err(PublicError::not_found("standing grant not found"));
        };
        if !s.grant.state.is_live() && g.state.is_live() {
            return Err(PublicError::not_found("standing grant not found"));
        }
        s.grant = g.clone();
        Ok(())
    }
    fn standing_grant_baselines(
        &self,
        id: lightvm_proto::StandingGrantId,
    ) -> Result<BTreeSet<BaselineId>, PublicError> {
        Ok(self
            .0
            .standing_baselines
            .get(&id)
            .cloned()
            .unwrap_or_default())
    }
    fn add_standing_grant_baseline(
        &mut self,
        id: lightvm_proto::StandingGrantId,
        baseline: BaselineId,
    ) -> Result<(), PublicError> {
        self.0
            .standing_baselines
            .entry(id)
            .or_default()
            .insert(baseline);
        Ok(())
    }
}

/// No baselines in memory: listings empty, operations `unsupported` (the
/// baseline tests use the SQLite catalog with [`FakeImageTool`]).
impl BaselinePort for MemoryStore {}

/// No VMware imports in memory (the import tests use the SQLite catalog).
impl crate::engine::VmImportPort for MemoryStore {}

/// Image tool without `qemu-img` for the baseline tests (F3): files with a
/// minimal QCOW2 v3 header (4 KiB) followed by the "guest data". `convert`
/// writes the guest-visible content of the source (an overlay without data
/// shows its base's) as a standalone image; `compare` compares contents;
/// `create_overlay` writes a header with the backing reference. Optional
/// delay per `convert` (cancellation tests) and failure injection.
#[derive(Debug, Default)]
pub struct FakeImageTool {
    /// Delay of `convert`, polled for cancellation every 10 ms.
    pub convert_delay: std::time::Duration,
    /// Calls received.
    pub calls: Calls,
    /// F6 disk-full injection: while set, `convert` writes part of the
    /// output and fails as `qemu-img` does on a full volume (ENOSPC).
    pub disk_full: Arc<std::sync::atomic::AtomicBool>,
    /// VMware import tests (ADR-0030): the real `qemu-img` of the approved
    /// build and a private directory for its outputs; the VMware operations
    /// (`info`, `convert -p`) and the `check`/`virtual_size` of their
    /// results then run on real images. `None` = VMware import unsupported.
    pub vmdk_tool: Option<Arc<crate::adapters::backend::QemuImageTool>>,
    /// Delay before each VMware conversion, polled for cancellation every
    /// 10 ms (cancellation and crash tests).
    pub vmdk_delay: std::time::Duration,
    /// Free bytes reported for the catalog volume (budget tests); `None` =
    /// the real free space when `vmdk_tool` is set.
    pub free_bytes: Option<u64>,
    /// User snapshot tests (ADR-0032): while set, `internal_snapshot`
    /// fails without touching the disk.
    pub snapshot_fail: Arc<std::sync::atomic::AtomicBool>,
    /// Delay of `internal_snapshot`, polled for cancellation every 10 ms.
    pub snapshot_delay: std::time::Duration,
    /// Scripted storage helper (ADR-0030); `None` = not available.
    pub storage_helper: Option<Arc<FakeStorageHelper>>,
}

/// Storage helper of the tests: each run returns the next scripted report
/// and records its job.
#[derive(Debug, Default)]
pub struct FakeStorageHelper {
    /// Reports returned in order (an exhausted list is an error).
    pub reports: Mutex<VecDeque<Result<qemu_backend::storage_helper::HelperReport, PublicError>>>,
    /// Jobs received: `(keys, reg)`.
    pub jobs: Mutex<Vec<(Vec<String>, Option<String>)>>,
}

/// Fake disk with internal snapshots for the user snapshot tests
/// (ADR-0032), without `qemu-img`: a minimal QCOW2 v3 image whose snapshot
/// table and L1 tables are real (the catalog settles snapshot operations by
/// reading them), the guest content after [`SNAP_DISK_DATA`] and the content
/// of each snapshot in a sidecar file `<disk>.<tag>`. A guest write
/// changes the content and points the active L1 table to a new cluster, as
/// a copy on write would.
pub mod snapshot_disk {
    use std::path::{Path, PathBuf};

    use lightvm_proto::PublicError;

    use crate::engine::DiskSnapshotAction;

    /// Offset of the guest content.
    pub const SNAP_DISK_DATA: usize = 0x60000;
    const MAGIC: [u8; 4] = [0x51, 0x46, 0x49, 0xfb];
    const SIZE: u64 = 32 << 30;

    struct Disk {
        active: u64,
        snaps: Vec<(String, u64)>,
        content: Vec<u8>,
    }

    fn err(what: &str) -> PublicError {
        PublicError::infrastructure(format!("fake snapshot disk: {what}"))
    }

    fn be64(b: &[u8], o: usize) -> u64 {
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[o..o + 8]);
        u64::from_be_bytes(a)
    }

    fn load(path: &Path) -> Result<Disk, PublicError> {
        let raw = std::fs::read(path).map_err(|_| err("read"))?;
        let info = vm_storage::qcow2_read_info(path).map_err(|_| err("not a fake disk"))?;
        let l1 = |off: u64| be64(&raw, usize::try_from(off).unwrap_or(0));
        Ok(Disk {
            active: l1(info.l1_offset),
            snaps: info
                .snapshots
                .iter()
                .map(|s| (s.name.clone(), l1(s.l1_offset)))
                .collect(),
            content: raw.get(SNAP_DISK_DATA..).unwrap_or_default().to_vec(),
        })
    }

    fn save(path: &Path, d: &Disk) -> Result<(), PublicError> {
        let mut img = vec![0u8; SNAP_DISK_DATA];
        img[0..4].copy_from_slice(&MAGIC);
        img[4..8].copy_from_slice(&3u32.to_be_bytes());
        img[20..24].copy_from_slice(&16u32.to_be_bytes());
        img[24..32].copy_from_slice(&SIZE.to_be_bytes());
        img[36..40].copy_from_slice(&1u32.to_be_bytes());
        img[40..48].copy_from_slice(&0x10000u64.to_be_bytes());
        img[60..64].copy_from_slice(&u32::try_from(d.snaps.len()).unwrap_or(0).to_be_bytes());
        img[64..72].copy_from_slice(&0x20000u64.to_be_bytes());
        img[100..104].copy_from_slice(&104u32.to_be_bytes());
        img[0x10000..0x10008].copy_from_slice(&d.active.to_be_bytes());
        let mut pos = 0x20000usize;
        for (k, (name, l1)) in d.snaps.iter().enumerate() {
            let l1_off = 0x30000 + k * 8;
            if l1_off + 8 > 0x40000 || pos + 64 + name.len() > 0x30000 {
                return Err(err("too many snapshots"));
            }
            img[l1_off..l1_off + 8].copy_from_slice(&l1.to_be_bytes());
            let id = format!("{}", k + 1);
            img[pos..pos + 8].copy_from_slice(&(l1_off as u64).to_be_bytes());
            img[pos + 8..pos + 12].copy_from_slice(&1u32.to_be_bytes());
            img[pos + 12..pos + 14].copy_from_slice(&(id.len() as u16).to_be_bytes());
            img[pos + 14..pos + 16].copy_from_slice(&(name.len() as u16).to_be_bytes());
            img[pos + 36..pos + 40].copy_from_slice(&16u32.to_be_bytes());
            img[pos + 48..pos + 56].copy_from_slice(&SIZE.to_be_bytes());
            let ids = pos + 56;
            img[ids..ids + id.len()].copy_from_slice(id.as_bytes());
            let ns = ids + id.len();
            img[ns..ns + name.len()].copy_from_slice(name.as_bytes());
            pos = (ns + name.len()).div_ceil(8) * 8;
        }
        img.extend_from_slice(&d.content);
        std::fs::write(path, img).map_err(|_| err("write"))
    }

    fn sidecar(path: &Path, tag: &str) -> PathBuf {
        let mut p = path.as_os_str().to_owned();
        p.push(format!(".{tag}"));
        PathBuf::from(p)
    }

    /// New fake disk with `content`.
    pub fn create(path: &Path, content: &[u8]) -> Result<(), PublicError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|_| err("directory"))?;
        }
        save(
            path,
            &Disk {
                active: 0x10_0000,
                snaps: Vec::new(),
                content: content.to_vec(),
            },
        )
    }

    /// Guest content of the disk.
    pub fn content(path: &Path) -> Result<Vec<u8>, PublicError> {
        Ok(load(path)?.content)
    }

    /// The guest writes `content`.
    pub fn guest_write(path: &Path, content: &[u8]) -> Result<(), PublicError> {
        let mut d = load(path)?;
        d.active += 0x10000;
        d.content = content.to_vec();
        save(path, &d)
    }

    /// Names of the internal snapshots.
    pub fn tags(path: &Path) -> Result<Vec<String>, PublicError> {
        Ok(load(path)?.snaps.into_iter().map(|(n, _)| n).collect())
    }

    /// `qemu-img snapshot -c/-a/-d` (and the QMP equivalents).
    pub fn apply(path: &Path, action: DiskSnapshotAction, tag: &str) -> Result<(), PublicError> {
        let mut d = load(path)?;
        let side = sidecar(path, tag);
        match action {
            DiskSnapshotAction::Create => {
                if d.snaps.iter().any(|(n, _)| n == tag) {
                    return Err(err("duplicate tag"));
                }
                std::fs::write(&side, &d.content).map_err(|_| err("sidecar"))?;
                d.snaps.push((tag.to_owned(), d.active));
            }
            DiskSnapshotAction::Apply => {
                let l1 = d
                    .snaps
                    .iter()
                    .find(|(n, _)| n == tag)
                    .map(|(_, l)| *l)
                    .ok_or_else(|| err("snapshot not found"))?;
                d.content = std::fs::read(&side).map_err(|_| err("sidecar"))?;
                d.active = l1;
            }
            DiskSnapshotAction::Delete => {
                let before = d.snaps.len();
                d.snaps.retain(|(n, _)| n != tag);
                if d.snaps.len() == before {
                    return Err(err("snapshot not found"));
                }
                let _ = std::fs::remove_file(&side);
            }
        }
        save(path, &d)
    }
}

/// Minimal QCOW2 v3 header with an optional backing reference (format
/// `qcow2`), followed by `payload`.
pub fn fake_qcow2(backing: Option<&str>, payload: &[u8]) -> Vec<u8> {
    let mut h = vec![0u8; 4096];
    h[0..4].copy_from_slice(&[0x51, 0x46, 0x49, 0xfb]);
    h[4..8].copy_from_slice(&3u32.to_be_bytes());
    h[100..104].copy_from_slice(&104u32.to_be_bytes());
    if let Some(name) = backing {
        let fmt = b"qcow2";
        h[104..108].copy_from_slice(&0xe279_2acau32.to_be_bytes());
        h[108..112].copy_from_slice(&5u32.to_be_bytes());
        h[112..117].copy_from_slice(fmt);
        let off = 128usize;
        h[8..16].copy_from_slice(&(off as u64).to_be_bytes());
        let len = u32::try_from(name.len()).unwrap_or(0);
        h[16..20].copy_from_slice(&len.to_be_bytes());
        h[off..off + name.len()].copy_from_slice(name.as_bytes());
    }
    h.extend_from_slice(payload);
    h
}

/// `true` for a QCOW2 file written by the real `qemu-img` (a fake image is
/// a bare 4 KiB header followed by its payload, without a cluster size).
fn is_real_qcow2(p: &Path) -> bool {
    use std::io::Read as _;
    let mut h = [0u8; 24];
    std::fs::File::open(p)
        .and_then(|mut f| f.read_exact(&mut h))
        .is_ok_and(|()| h[..4] == [0x51, 0x46, 0x49, 0xfb] && h[20..24] != [0, 0, 0, 0])
}

/// Guest-visible content of a fake image (see [`FakeImageTool`]).
pub fn fake_content(p: &Path) -> Result<Vec<u8>, PublicError> {
    let bytes = std::fs::read(p).map_err(|_| PublicError::infrastructure("fake image read"))?;
    let payload = bytes.get(4096..).unwrap_or_default().to_vec();
    if !payload.is_empty() {
        return Ok(payload);
    }
    match vm_storage::qcow2_backing(p) {
        Ok(Some((r, _))) => {
            let base = r
                .split('/')
                .fold(p.parent().unwrap_or(p).to_path_buf(), |b, c| b.join(c));
            fake_content(&base)
        }
        _ => Ok(payload),
    }
}

impl ImageTool for FakeImageTool {
    fn convert(
        &self,
        src: &Path,
        dst: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), PublicError> {
        push(&self.calls, "convert");
        let t0 = std::time::Instant::now();
        while t0.elapsed() < self.convert_delay {
            if cancel() {
                return Err(PublicError::state_conflict("operation cancelled"));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if cancel() {
            return Err(PublicError::state_conflict("operation cancelled"));
        }
        let content = fake_content(src)?;
        if self.disk_full.load(std::sync::atomic::Ordering::SeqCst) {
            // Partial output, then the error of the real tool for
            // "No space left on device".
            let _ = std::fs::write(dst, &fake_qcow2(None, &content)[..2048]);
            return Err(qemu_backend::BackendError::ResourceLimit(
                "not enough free space on the catalog volume (qemu-img convert)".into(),
            )
            .to_public());
        }
        std::fs::write(dst, fake_qcow2(None, &content))
            .map_err(|_| PublicError::infrastructure("fake convert"))
    }
    fn compare(&self, a: &Path, b: &Path, _cancel: &dyn Fn() -> bool) -> Result<bool, PublicError> {
        push(&self.calls, "compare");
        Ok(fake_content(a)? == fake_content(b)?)
    }
    fn check(&self, p: &Path, cancel: &dyn Fn() -> bool) -> Result<(), PublicError> {
        push(&self.calls, "check");
        match &self.vmdk_tool {
            Some(t) if is_real_qcow2(p) => t.check(p, cancel),
            _ => Ok(()),
        }
    }
    fn virtual_size(&self, p: &Path) -> Result<u64, PublicError> {
        match &self.vmdk_tool {
            Some(t) if is_real_qcow2(p) => t.virtual_size(p),
            _ => Ok(32 << 30),
        }
    }
    fn vmdk_chain_info(
        &self,
        top: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> Result<String, PublicError> {
        push(&self.calls, "vmdk_info");
        match &self.vmdk_tool {
            Some(t) => t.vmdk_chain_info(top, cancel),
            None => Err(PublicError::unsupported("no qemu-img in this test")),
        }
    }
    fn convert_vmdk(
        &self,
        src: &Path,
        dst: &Path,
        cancel: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(u8),
    ) -> Result<(), PublicError> {
        push(&self.calls, "convert_vmdk");
        let t0 = std::time::Instant::now();
        while t0.elapsed() < self.vmdk_delay {
            if cancel() {
                return Err(PublicError::state_conflict("operation cancelled"));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        match &self.vmdk_tool {
            Some(t) => t.convert_vmdk(src, dst, cancel, progress),
            None => Err(PublicError::unsupported("no qemu-img in this test")),
        }
    }
    fn free_bytes(&self, dir: &Path) -> Option<u64> {
        self.free_bytes
            .or_else(|| self.vmdk_tool.as_ref().and_then(|t| t.free_bytes(dir)))
    }
    fn storage_helper_available(&self) -> bool {
        self.storage_helper.is_some()
    }
    fn run_storage_helper(
        &self,
        _disk: &Path,
        keys: &[String],
        reg: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<qemu_backend::storage_helper::HelperReport, PublicError> {
        push(&self.calls, "storage_helper");
        let Some(h) = &self.storage_helper else {
            return Err(PublicError::unsupported("storage helper not available"));
        };
        if cancel() {
            return Err(PublicError::state_conflict("operation cancelled"));
        }
        if let Ok(mut j) = h.jobs.lock() {
            j.push((keys.to_vec(), reg.map(str::to_owned)));
        }
        h.reports
            .lock()
            .ok()
            .and_then(|mut r| r.pop_front())
            .unwrap_or_else(|| Err(PublicError::infrastructure("no scripted helper report")))
    }
    fn create_overlay(&self, backing_ref: &str, _size: u64, dst: &Path) -> Result<(), PublicError> {
        push(&self.calls, "create_overlay");
        std::fs::write(dst, fake_qcow2(Some(backing_ref), b""))
            .map_err(|_| PublicError::infrastructure("fake overlay"))
    }
    fn internal_snapshot(
        &self,
        disk: &Path,
        action: crate::engine::DiskSnapshotAction,
        tag: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), PublicError> {
        push(&self.calls, format!("snapshot_{action:?}").to_lowercase());
        let t0 = std::time::Instant::now();
        while t0.elapsed() < self.snapshot_delay {
            if cancel() {
                return Err(PublicError::state_conflict("operation cancelled"));
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if cancel() {
            return Err(PublicError::state_conflict("operation cancelled"));
        }
        if self.snapshot_fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(PublicError::infrastructure("qemu-img snapshot failed"));
        }
        snapshot_disk::apply(disk, action, tag)
    }
    fn convert_snapshot(
        &self,
        src: &Path,
        tag: &str,
        dst: &Path,
        _cancel: &dyn Fn() -> bool,
    ) -> Result<(), PublicError> {
        push(&self.calls, "convert_snapshot");
        let mut side = src.as_os_str().to_owned();
        side.push(format!(".{tag}"));
        let content = std::fs::read(PathBuf::from(side))
            .map_err(|_| PublicError::infrastructure("fake snapshot content"))?;
        std::fs::write(dst, fake_qcow2(None, &content))
            .map_err(|_| PublicError::infrastructure("fake convert"))
    }
}

/// Import without a managed copy: hash and size of the source computed on
/// the worker thread, registry row in memory.
impl MediaImportPort for MemoryStore {
    fn begin_import(
        &mut self,
        source: &Path,
        kind: MediaKind,
        declared_origin: &Label,
    ) -> Result<ImportJob, PublicError> {
        let source = source.to_path_buf();
        let origin = declared_origin.clone();
        Ok(ImportJob::new(move || {
            let r = fake_entry(&source, kind, origin);
            ImportCopied(Box::new(r))
        }))
    }

    fn finish_import(&mut self, copied: ImportCopied) -> Result<MediaEntry, PublicError> {
        let r = copied
            .0
            .downcast::<Result<MediaEntry, PublicError>>()
            .map_err(|_| PublicError::infrastructure("foreign import"))?;
        let entry = (*r)?;
        self.insert_media(&entry)?;
        Ok(entry)
    }

    fn abort_import(&mut self, copied: ImportCopied) -> Result<(), PublicError> {
        copied
            .0
            .downcast::<Result<MediaEntry, PublicError>>()
            .map(|_| ())
            .map_err(|_| PublicError::infrastructure("foreign import"))
    }
}

fn fake_entry(
    source: &Path,
    kind: MediaKind,
    declared_origin: Label,
) -> Result<MediaEntry, PublicError> {
    let size = std::fs::metadata(source)
        .map_err(|_| PublicError::not_found("media file not found"))?
        .len();
    let hex = qemu_backend::probe::sha256_file(source)
        .map_err(|_| PublicError::infrastructure("hash"))?;
    let id = MediaId::new_v7();
    Ok(MediaEntry {
        record: MediaRecord {
            id,
            kind,
            sha256: Sha256Digest::parse_hex(&hex)
                .map_err(|_| PublicError::infrastructure("hash"))?,
            size_bytes: size,
            declared_origin,
            approved_at: UtcTimestamp::now(),
            detected_guest: None,
            location: Some(source.to_string_lossy().into_owned()),
            missing: false,
        },
        // ADR-0029: the file is used where it is.
        location: MediaLocation::Referenced(source.to_path_buf()),
        file_identity: None,
    })
}

/// In-memory audit, shared with the test.
#[derive(Debug, Clone, Default)]
pub struct MemoryAudit(pub Arc<Mutex<Vec<AuditEvent>>>);

impl MemoryAudit {
    /// Copy of the recorded events.
    pub fn events(&self) -> Vec<AuditEvent> {
        lock(&self.0).clone()
    }
}

impl AuditSink for MemoryAudit {
    fn append(&mut self, event: &AuditEvent) -> Result<(), PublicError> {
        lock(&self.0).push(event.clone());
        Ok(())
    }
}

/// Fake media inspector: reports the registered facts (no file). For the
/// start checks ([`MediaGuardPort`]) the "hash" can take time (`delay`),
/// wait for a gate, and report a tampered copy; every step is logged in
/// `calls` (`media_open`, `media_hash_done`, `media_hash_cancelled`,
/// `media_guard_dropped`).
#[derive(Debug, Default, Clone)]
pub struct FakeInspector {
    /// Duration of the hash of each medium (cancellation polled every 5 ms).
    pub delay: std::time::Duration,
    /// Gate the hash waits for before ending (cancellation polled).
    pub gate: Option<Arc<Gate>>,
    /// Raised: the copy is observed with a hash different from the registry.
    pub tampered: Arc<std::sync::atomic::AtomicBool>,
    /// Calls received.
    pub calls: Calls,
}

impl FakeInspector {
    fn facts(&self, entry: &MediaEntry) -> ObservedMediaFacts {
        let mut sha256 = entry.record.sha256;
        if self.tampered.load(std::sync::atomic::Ordering::SeqCst) {
            sha256 = Sha256Digest::from_bytes([0xee; 32]);
        }
        ObservedMediaFacts {
            sha256,
            size_bytes: entry.record.size_bytes,
            file_identity: entry.file_identity,
            read_only: true,
        }
    }
}

impl MediaInspector for FakeInspector {
    fn inspect(&mut self, entry: &MediaEntry) -> Result<ObservedMediaFacts, PublicError> {
        Ok(self.facts(entry))
    }
}

/// Medium "held open" by the fake inspector for a start.
#[derive(Debug)]
struct FakeGuardedMedia {
    entry: MediaEntry,
    cfg: FakeInspector,
}

impl Drop for FakeGuardedMedia {
    fn drop(&mut self) {
        push(&self.cfg.calls, "media_guard_dropped");
    }
}

impl GuardedMedia for FakeGuardedMedia {
    fn size_bytes(&self) -> u64 {
        self.entry.record.size_bytes
    }

    fn observe(
        &mut self,
        cancel: &dyn Fn() -> bool,
        progress: &dyn Fn(u64),
    ) -> Result<ObservedMediaFacts, PublicError> {
        let t0 = std::time::Instant::now();
        loop {
            if cancel() {
                push(&self.cfg.calls, "media_hash_cancelled");
                return Err(PublicError::state_conflict("verification cancelled"));
            }
            let gate_open = self.cfg.gate.as_ref().is_none_or(|g| g.is_open());
            if gate_open && t0.elapsed() >= self.cfg.delay {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        progress(self.entry.record.size_bytes);
        push(&self.cfg.calls, "media_hash_done");
        Ok(self.cfg.facts(&self.entry))
    }
}

impl MediaGuardPort for FakeInspector {
    fn open_for_start(&mut self, entry: &MediaEntry) -> Result<Box<dyn GuardedMedia>, PublicError> {
        push(&self.calls, "media_open");
        Ok(Box::new(FakeGuardedMedia {
            entry: entry.clone(),
            cfg: self.clone(),
        }))
    }
}

/// Display of [`FakeVmBackend::screen`]: a real PNG and its geometry.
#[derive(Clone, Debug)]
pub struct FakeScreen {
    /// Geometry reported with the capture.
    pub geometry: DisplayGeometry,
    /// PNG returned by the capture.
    pub png: Vec<u8>,
}

impl FakeScreen {
    /// Screen of `width` x `height` pixels painted by `pixel` (RGB).
    pub fn paint(width: u32, height: u32, pixel: impl Fn(u32, u32) -> [u8; 3]) -> Self {
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        for y in 0..height {
            for x in 0..width {
                rgb.extend_from_slice(&pixel(x, y));
            }
        }
        let mut png_bytes = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut png_bytes, width, height);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()
                .and_then(|mut w| w.write_image_data(&rgb))
                .expect("PNG of the fake screen");
        }
        Self {
            geometry: DisplayGeometry { width, height },
            png: png_bytes,
        }
    }
}

/// Fake VM backend: logs the calls and simulates processes that are always
/// ready. An optional gate blocks reading the observations (done on every
/// request that touches the engine) for queue tests.
#[derive(Debug, Default)]
pub struct FakeVmBackend {
    /// Received calls (shared with [`FakeHost`]).
    pub calls: Calls,
    /// Optional gate.
    pub gate: Option<Arc<Gate>>,
    /// Observations to deliver to the core (simulated exits).
    pub observations: Arc<Mutex<Vec<(VmId, BackendObservation)>>>,
    /// Display socket returned for every run (a fake RFB server in tests).
    pub display_socket: Option<PathBuf>,
    /// Graceful stops in the background (like QEMU): `stop` returns at
    /// once and the outcome is injected by the test in `stop_results`.
    pub async_stop: bool,
    /// Outcomes of the background stops, injected by the test.
    pub stop_results: StopResults,
    /// Background stops in progress (filled by the backend).
    pub stopping: BTreeMap<VmId, RunId>,
    /// VMs whose process the test declares terminated by the priority path
    /// (Emergency Stop): as with QEMU, their stop outcome and exit are not
    /// reported, they are left to `after_emergency_stop` (`force_stop`).
    pub emergency_killed: Arc<Mutex<BTreeSet<VmId>>>,
    /// Image tool for baselines (F3); `None` = baselines unsupported.
    pub image_tool: Option<Arc<FakeImageTool>>,
    /// Ends of runs to report (`true` = clean guest shutdown): a graceful
    /// stop is clean, a forced stop is not.
    pub exits: Vec<(VmId, RunId, bool)>,
    /// Current-state files received for the next start, with their guard,
    /// kept like the real backend until the next stop.
    pub start_disks: BTreeMap<VmId, (RunId, StartDisks)>,
    /// Media handles received for the next start, kept like the real
    /// backend until the next stop.
    pub start_media: BTreeMap<VmId, (RunId, Vec<Box<dyn GuardedMedia>>)>,
    /// Bytes of every screenshot (a stand-in for the PNG; F4 chunked read).
    pub screenshot_png: Vec<u8>,
    /// Display the test can change between captures (screen observations,
    /// item 18): when set, screenshots take its PNG and geometry instead of
    /// `screenshot_png` and [`FAKE_GEOMETRY`].
    pub screen: Option<Arc<Mutex<FakeScreen>>>,
    /// Last screenshot per VM, taken once by the engine.
    pub last_shots: BTreeMap<VmId, (Screenshot, Vec<u8>)>,
    /// Delay of every input forwarding (stop-latency measurements: a slow
    /// backend keeps the supervisor busy).
    pub input_delay: Option<std::time::Duration>,
    /// Guests stopped on a vCPU error, injected by the test; cleared by a
    /// reset, as the QEMU backend does.
    pub vcpu_halts: Arc<Mutex<BTreeMap<VmId, lightvm_proto::ipc::VcpuHalt>>>,
    /// Automatic resets to report, injected by the test.
    pub auto_resets: Arc<Mutex<Vec<crate::engine::AutoReset>>>,
    /// Catalog root for snapshots of running VMs (ADR-0032): the "QMP"
    /// internal snapshot is applied to the fake disk
    /// `vms/<vm_id>/primary.qcow2` ([`snapshot_disk`]); `None` = unsupported.
    pub snapshot_root: Option<PathBuf>,
    /// ADR-0033: allowed endpoints applied per VM on the endpoint allowlist
    /// (run, last set; `None` = not applied yet).
    pub net_allowed: NetAllowed,
    /// ADR-0033: network records to report, injected by the test.
    pub net_records: Arc<Mutex<Vec<crate::engine::NetworkRecord>>>,
    /// ADR-0033: summary of refused attempts reported for a run on the
    /// endpoint allowlist, injected by the test.
    pub net_refused: Arc<Mutex<Option<lightvm_proto::NetworkRefusedSummary>>>,
    /// Guest Tools of every run (`None`: Tools unavailable).
    pub guest_tools: Option<Arc<Mutex<FakeGuestTools>>>,
}

/// One upload held by [`FakeGuestTools`].
#[derive(Clone, Debug, Default)]
pub struct FakeTransfer {
    /// Inbox path.
    pub path: Vec<String>,
    /// Declared size.
    pub size: u64,
    /// Declared SHA-256 (hex).
    pub sha256: String,
    /// Bytes received.
    pub data: Vec<u8>,
    /// `replace` asked at begin.
    pub replace: bool,
}

/// Guest Tools of a run, in memory, behaving like the deployed TOOLS.EXE:
/// 8 upload slots, sequential chunks, the SHA-256 checked at commit, an
/// existing target refused at commit (`replace` ignored unless
/// `honors_replace`), the generic `file_operation_refused` code for every
/// file failure (the upload is then cancelled), uploads dropped on reset.
#[derive(Debug, Default)]
pub struct FakeGuestTools {
    /// `false`: calls fail as `tools_disconnected`.
    pub connected: bool,
    /// Control connection generation (bumped by a reset or a reconnect).
    pub generation: u64,
    /// Inbox files by path.
    pub inbox: BTreeMap<Vec<String>, Vec<u8>>,
    /// Open uploads by transfer id.
    pub transfers: BTreeMap<String, FakeTransfer>,
    /// A newer guest that overwrites when asked.
    pub honors_replace: bool,
    /// Commits acknowledged without publishing the file.
    pub lose_commits: bool,
    /// Delay of every call (deadline tests).
    pub delay: Option<std::time::Duration>,
    /// Resets received.
    pub resets: u32,
    /// Operations received, in order (`list`, `begin`, `write`, ...).
    pub log: Vec<String>,
    /// Last transfer id handed out.
    pub next: u64,
    /// Texts received by `type_text`, in order (the focused control).
    pub typed: Vec<String>,
    /// Latest clock check of the run, as the control channel reports it.
    pub clock: Option<lightvm_proto::ToolsClockStatus>,
}

impl FakeGuestTools {
    fn call(
        &mut self,
        command: lightvm_tools::control::Command,
    ) -> Result<lightvm_proto::ToolReply, PublicError> {
        use lightvm_proto::{ToolFileEntry, ToolFileReply as R, ToolFileRequest as Q, ToolReply};
        use sha2::Digest;
        if let Some(d) = self.delay {
            std::thread::sleep(d);
        }
        if !self.connected {
            return Err(crate::tool_transfers::channel_error(
                std::io::ErrorKind::NotConnected.into(),
            ));
        }
        if let lightvm_tools::control::Command::TypeText { text } = command {
            self.log.push("type_text".into());
            self.typed.push(text);
            return Ok(ToolReply::Ok);
        }
        let lightvm_tools::control::Command::File { request } = command else {
            self.log.push("other".into());
            return Ok(ToolReply::Error {
                code: "unsupported".into(),
            });
        };
        let refused = || ToolReply::File {
            reply: R::Error {
                code: "file_operation_refused".into(),
            },
        };
        let file = |reply| ToolReply::File { reply };
        Ok(match request {
            Q::List { path, .. } => {
                self.log.push("list".into());
                let parent = path.components();
                file(R::Entries {
                    entries: self
                        .inbox
                        .iter()
                        .filter(|(p, _)| p.len() == parent.len() + 1 && p.starts_with(parent))
                        .map(|(p, data)| ToolFileEntry {
                            name: p[parent.len()].clone(),
                            directory: false,
                            size: data.len() as u64,
                        })
                        .collect(),
                })
            }
            Q::Read {
                path,
                offset,
                length,
                ..
            } => {
                self.log.push("read".into());
                match self.inbox.get(path.components()) {
                    Some(data) if offset <= data.len() as u64 => {
                        let start = offset as usize;
                        let end = (start + length as usize).min(data.len());
                        file(R::Data {
                            offset,
                            data: lightvm_tools::protocol::encode(&data[start..end]),
                            eof: end == data.len(),
                        })
                    }
                    _ => refused(),
                }
            }
            Q::Begin {
                path,
                size,
                sha256,
                replace,
                ..
            } => {
                self.log.push("begin".into());
                if self.transfers.len() >= 8 {
                    return Ok(refused());
                }
                self.next += 1;
                let id = format!("{:064x}", self.next);
                self.transfers.insert(
                    id.clone(),
                    FakeTransfer {
                        path: path.components().to_vec(),
                        size,
                        sha256,
                        data: Vec::new(),
                        replace,
                    },
                );
                file(R::Transfer { transfer: id })
            }
            Q::Write {
                transfer,
                offset,
                data,
            } => {
                self.log.push("write".into());
                let bytes = lightvm_tools::protocol::decode(&data, 64 * 1024);
                match (self.transfers.get_mut(&transfer), bytes) {
                    (Some(t), Ok(bytes))
                        if offset == t.data.len() as u64
                            && bytes.len() as u64 <= t.size - offset =>
                    {
                        t.data.extend(bytes);
                        file(R::Ok)
                    }
                    _ => {
                        self.transfers.remove(&transfer);
                        refused()
                    }
                }
            }
            Q::Commit { transfer } => {
                self.log.push("commit".into());
                let Some(t) = self.transfers.remove(&transfer) else {
                    return Ok(refused());
                };
                let digest = lightvm_tools::protocol::encode(&sha2::Sha256::digest(&t.data));
                if t.data.len() as u64 != t.size
                    || !digest.eq_ignore_ascii_case(&t.sha256)
                    || (self.inbox.contains_key(&t.path) && !(self.honors_replace && t.replace))
                {
                    return Ok(refused());
                }
                if !self.lose_commits {
                    self.inbox.insert(t.path, t.data);
                }
                file(R::Ok)
            }
            Q::Cancel { transfer } => {
                self.log.push("cancel".into());
                match self.transfers.remove(&transfer) {
                    Some(_) => file(R::Ok),
                    None => refused(),
                }
            }
            _ => refused(),
        })
    }
}

/// Allowed endpoints applied per VM by [`FakeVmBackend`].
pub type NetAllowed = Arc<Mutex<BTreeMap<VmId, (RunId, Option<BTreeSet<String>>)>>>;

/// Outcomes of background graceful stops injected by a test.
pub type StopResults = Arc<Mutex<Vec<(VmId, Result<(), PublicError>)>>>;

impl VmBackend for FakeVmBackend {
    fn start(
        &mut self,
        vm: &VmRecord,
        run_id: RunId,
        media: &[VerifiedMedia],
    ) -> Result<(), PublicError> {
        let disks = self
            .start_disks
            .get(&vm.id)
            .filter(|(r, _)| *r == run_id)
            .map(|(_, d)| d);
        // A current state without UEFI variables (legacy BIOS VM, ADR-0027).
        let no_vars = disks.is_some_and(|d| d.vars.is_none());
        push(
            &self.calls,
            format!(
                "vm_start:{}:media={}{}{}",
                vm.config.name,
                media.len(),
                if no_vars { ":no_vars" } else { "" },
                if disks.is_some() { ":overlay" } else { "" }
            ),
        );
        // Logged only for a run with a network adapter: the call logs of
        // the other tests stay as they were.
        if vm.config.network != NetworkProfile::Offline {
            push(
                &self.calls,
                format!("vm_network:{:?}", vm.config.network).to_lowercase(),
            );
        }
        if vm.config.network.is_restricted() {
            self.net_allowed
                .lock()
                .unwrap()
                .insert(vm.id, (run_id, None));
        } else {
            self.net_allowed.lock().unwrap().remove(&vm.id);
        }
        Ok(())
    }
    fn shutdown(&mut self, vm_id: VmId, run_id: RunId) -> Result<(), PublicError> {
        push(&self.calls, "vm_shutdown");
        self.start_disks.remove(&vm_id);
        self.start_media.remove(&vm_id);
        self.exits.push((vm_id, run_id, true));
        Ok(())
    }
    fn force_stop(&mut self, vm_id: VmId, run_id: RunId) -> Result<(), PublicError> {
        push(&self.calls, "vm_force_stop");
        self.start_disks.remove(&vm_id);
        self.start_media.remove(&vm_id);
        self.exits.push((vm_id, run_id, false));
        self.stopping.remove(&vm_id);
        lock(&self.emergency_killed).remove(&vm_id);
        Ok(())
    }
    fn reset(&mut self, vm_id: VmId, _run_id: RunId) -> Result<(), PublicError> {
        push(&self.calls, "vm_reset");
        lock(&self.vcpu_halts).remove(&vm_id);
        Ok(())
    }
    fn screenshot(
        &mut self,
        vm_id: VmId,
        run_id: RunId,
        max_bytes: u64,
    ) -> Result<Screenshot, PublicError> {
        push(&self.calls, "vm_screenshot");
        let (geometry, png) = match &self.screen {
            Some(s) => {
                let s = lock(s);
                (s.geometry, s.png.clone())
            }
            None => (FAKE_GEOMETRY, self.screenshot_png.clone()),
        };
        if png.len() as u64 > max_bytes {
            return Err(PublicError::resource_limit(
                "screenshot over the byte limit",
            ));
        }
        let shot = Screenshot {
            vm_id,
            run_id,
            geometry,
            format: ImageFormat::Png,
            sha256: {
                use sha2::Digest as _;
                Sha256Digest::from_bytes(sha2::Sha256::digest(&png).into())
            },
            byte_len: png.len() as u64,
            captured_at: UtcTimestamp::now(),
        };
        self.last_shots.insert(vm_id, (shot.clone(), png));
        Ok(shot)
    }
    fn send_input(
        &mut self,
        _vm_id: VmId,
        _run_id: RunId,
        geometry: DisplayGeometry,
        events: &[InputEvent],
    ) -> Result<(), PublicError> {
        if let Some(d) = self.input_delay {
            std::thread::sleep(d);
        }
        push(
            &self.calls,
            format!(
                "vm_input:{}x{}:{}",
                geometry.width,
                geometry.height,
                events.len()
            ),
        );
        Ok(())
    }
}

impl BackendPort for FakeVmBackend {
    fn tools_call(
        &mut self,
        _vm: VmId,
        _run: RunId,
        command: lightvm_tools::control::Command,
    ) -> Result<lightvm_proto::ToolReply, PublicError> {
        match &self.guest_tools {
            Some(tools) => tools.lock().unwrap().call(command),
            None => Err(PublicError::unsupported(
                "guest Tools channel is not available",
            )),
        }
    }
    fn tools_generation(&self, _vm: VmId, _run: RunId) -> Option<u64> {
        self.guest_tools
            .as_ref()
            .map(|t| t.lock().unwrap().generation)
    }
    fn tools_clock(&self, _vm: VmId, _run: RunId) -> Option<lightvm_proto::ToolsClockStatus> {
        self.guest_tools
            .as_ref()
            .and_then(|t| t.lock().unwrap().clock.clone())
    }
    fn tools_reset(&mut self, _vm: VmId, _run: RunId) -> Result<(), PublicError> {
        let tools = self
            .guest_tools
            .as_ref()
            .ok_or_else(|| PublicError::unsupported("guest Tools channel is not available"))?;
        let mut t = tools.lock().unwrap();
        t.resets += 1;
        t.generation += 1;
        t.transfers.clear();
        Ok(())
    }
    /// The fake runs every guest, whatever the host (service tests create
    /// x86 VMs on Apple Silicon too).
    fn guest_support(&self) -> vm_core::resources::GuestSupport {
        vm_core::resources::any_guest
    }
    fn image_tool(&self) -> Option<Arc<dyn ImageTool>> {
        self.image_tool.clone().map(|t| t as Arc<dyn ImageTool>)
    }
    fn set_network_allowed(
        &mut self,
        vm_id: VmId,
        run_id: RunId,
        allowed: &BTreeSet<String>,
    ) -> bool {
        let mut m = self.net_allowed.lock().unwrap();
        match m.get_mut(&vm_id) {
            Some((run, last)) if *run == run_id && last.as_ref() != Some(allowed) => {
                *last = Some(allowed.clone());
                push(
                    &self.calls,
                    format!(
                        "net_allowed:{}",
                        allowed.iter().cloned().collect::<Vec<_>>().join(",")
                    ),
                );
                true
            }
            _ => false,
        }
    }
    fn take_network_records(&mut self) -> Vec<crate::engine::NetworkRecord> {
        std::mem::take(&mut *self.net_records.lock().unwrap())
    }
    fn network_refused(
        &self,
        vm_id: VmId,
        run_id: RunId,
    ) -> Option<lightvm_proto::NetworkRefusedSummary> {
        let on_allowlist = matches!(
            self.net_allowed.lock().unwrap().get(&vm_id),
            Some((run, _)) if *run == run_id
        );
        if on_allowlist {
            self.net_refused.lock().unwrap().clone()
        } else {
            None
        }
    }
    fn set_start_disks(&mut self, vm_id: VmId, run_id: RunId, disks: StartDisks) {
        push(&self.calls, "vm_start_disks");
        self.start_disks.insert(vm_id, (run_id, disks));
    }
    fn set_start_media(&mut self, vm_id: VmId, run_id: RunId, guards: Vec<Box<dyn GuardedMedia>>) {
        push(&self.calls, format!("vm_start_media:{}", guards.len()));
        self.start_media.insert(vm_id, (run_id, guards));
    }
    fn take_exits(&mut self) -> Vec<(VmId, RunId, bool)> {
        std::mem::take(&mut self.exits)
    }
    fn vcpu_halt(&self, vm_id: VmId, _run_id: RunId) -> Option<lightvm_proto::ipc::VcpuHalt> {
        lock(&self.vcpu_halts).get(&vm_id).copied()
    }
    fn take_auto_resets(&mut self) -> Vec<crate::engine::AutoReset> {
        std::mem::take(&mut *lock(&self.auto_resets))
    }
    fn drain_observations(&mut self) -> Vec<(VmId, BackendObservation)> {
        if let Some(g) = &self.gate {
            g.wait();
        }
        let killed = lock(&self.emergency_killed).clone();
        let mut obs = lock(&self.observations);
        let (keep, out): (Vec<_>, Vec<_>) = obs.drain(..).partition(|(vm, _)| killed.contains(vm));
        *obs = keep;
        out
    }
    fn display_socket(&self, _vm_id: VmId, _run_id: RunId) -> Option<PathBuf> {
        self.display_socket.clone()
    }
    fn refresh_geometry(&mut self, _vm_id: VmId, _run_id: RunId) -> Option<DisplayGeometry> {
        push(&self.calls, "vm_refresh_geometry");
        Some(FAKE_GEOMETRY)
    }
    fn release_input(&mut self, _vm_id: VmId, _run_id: RunId) {
        push(&self.calls, "vm_release_input");
    }
    fn qemu_log(&mut self, _vm_id: VmId, run_id: RunId) -> Option<String> {
        // A host path, as a real QEMU message would carry: the service must
        // remove it before an agent sees it (F5 `vm.logs`).
        Some(format!(
            "C:\\lightvm\\qemu\\qemu-system-x86_64.exe: fake run {run_id} started\n\
             qemu-system-x86_64.exe: warning: C:\\Users\\someone\\catalog\\vms\\disk.qcow2 opened\n"
        ))
    }
    fn snapshot_disk(&mut self, vm_id: VmId, _run_id: RunId, tag: &str) -> Result<(), PublicError> {
        push(&self.calls, "vm_snapshot_disk");
        let root = self
            .snapshot_root
            .clone()
            .ok_or_else(|| PublicError::unsupported("no snapshots in this fake"))?;
        let disk = root
            .join("vms")
            .join(vm_id.to_string())
            .join("primary.qcow2");
        snapshot_disk::apply(&disk, crate::engine::DiskSnapshotAction::Create, tag)
    }
    fn delete_disk_snapshot(
        &mut self,
        vm_id: VmId,
        _run_id: RunId,
        tag: &str,
    ) -> Result<(), PublicError> {
        push(&self.calls, "vm_delete_disk_snapshot");
        let root = self
            .snapshot_root
            .clone()
            .ok_or_else(|| PublicError::unsupported("no snapshots in this fake"))?;
        let disk = root
            .join("vms")
            .join(vm_id.to_string())
            .join("primary.qcow2");
        snapshot_disk::apply(&disk, crate::engine::DiskSnapshotAction::Delete, tag)
    }
    fn snapshot_thumbnail(&mut self, _vm_id: VmId, _run_id: RunId) -> Option<Vec<u8>> {
        push(&self.calls, "vm_snapshot_thumbnail");
        Some(b"\x89PNG fake thumbnail".to_vec())
    }
    fn take_screenshot(&mut self, vm_id: VmId, run_id: RunId) -> Option<(Screenshot, Vec<u8>)> {
        let (meta, png) = self.last_shots.remove(&vm_id)?;
        (meta.run_id == run_id).then_some((meta, png))
    }
    fn begin_shutdown(&mut self, vm_id: VmId, run_id: RunId) -> Option<Result<(), PublicError>> {
        if !self.async_stop {
            return None;
        }
        push(&self.calls, "vm_shutdown_begin");
        self.stopping.insert(vm_id, run_id);
        Some(Ok(()))
    }
    fn finished_shutdowns(&mut self) -> Vec<(VmId, RunId, Result<(), PublicError>)> {
        let killed = lock(&self.emergency_killed).clone();
        let injected = std::mem::take(&mut *lock(&self.stop_results));
        injected
            .into_iter()
            .filter_map(|(vm, r)| {
                let run = self.stopping.remove(&vm)?;
                // Overtaken by the Emergency Stop: left to `force_stop`.
                (!killed.contains(&vm)).then_some((vm, run, r))
            })
            .collect()
    }
}

/// Fake host (service): logs the calls.
#[derive(Debug, Default)]
pub struct FakeHost {
    /// Received calls.
    pub calls: Calls,
}

#[derive(Debug)]
struct FakeEmergency {
    calls: Calls,
}

impl EmergencyStop for FakeEmergency {
    fn emergency_stop_all(&self) -> EmergencyOutcome {
        push(&self.calls, "emergency_stop_all");
        EmergencyOutcome {
            processes_terminated: 0,
            completed: true,
        }
    }
}

impl Backend for FakeHost {
    fn name(&self) -> String {
        "fake".into()
    }
    fn accelerator(&self) -> Option<String> {
        None
    }
    fn emergency_handle(&self) -> Arc<dyn EmergencyStop> {
        Arc::new(FakeEmergency {
            calls: self.calls.clone(),
        })
    }
    fn stop_agent_sessions(&mut self, reason: StopReason) {
        push(&self.calls, format!("stop_agent_sessions:{reason:?}"));
    }
    fn on_parent_lost(&mut self, policy: ParentLossPolicy) {
        push(&self.calls, format!("on_parent_lost:{policy:?}"));
    }
    fn shutdown(&mut self) {
        push(&self.calls, "shutdown");
    }
}

/// Engine with a real core, in-memory catalog and audit, fake backend.
pub type MemoryEngine = CoreEngine<MemoryStore, MemoryAudit, FakeVmBackend, FakeInspector>;

/// In-memory engine with a powered-off sample VM (`sample`).
pub fn sample_engine(backend: FakeVmBackend, audit: MemoryAudit) -> MemoryEngine {
    let mut e = CoreEngine::new(
        MemoryStore::default(),
        audit,
        backend,
        FakeInspector::default(),
        core_config(host_capacity()),
    )
    .expect("in-memory core");
    e.create_vm(&Caller::User, sample_config("sample"))
        .expect("sample VM");
    let _ = e.state_changes();
    e
}
