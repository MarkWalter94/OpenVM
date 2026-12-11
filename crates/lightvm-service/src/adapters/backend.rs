//! QEMU backend adapters (`qemu-backend`):
//!
//! - [`QemuVmBackend`]: the `vm_core::ports::VmBackend` port (plus the
//!   [`BackendPort`] observations) over [`qemu_backend::QemuRun`]; it lives on
//!   the supervisor thread and uses its own tokio runtime for the backend's
//!   asynchronous APIs;
//! - [`QemuHost`]: service host ([`crate::supervisor::Backend`]) with the
//!   Emergency Stop priority path: a shared registry of
//!   [`qemu_backend::EmergencyStop`] handlers (Job Object on Windows), usable
//!   from any thread without going through the supervisor or QMP (ADR-0009);
//! - [`UnavailableBackend`] / [`UnavailableHost`]: QEMU not configured; the
//!   core stays real and starting is rejected (`unsupported`) with audit.
//!
//! Gaps in the current API, covered here as thinly as possible and reported
//! in the F1-03/F1-04 verification files:
//! - the primary disk (`vms/<vm_id>/primary.qcow2`) is created or grown here
//!   with `qemu-img` on first start, without going through the catalog
//!   journal (F3);
//! - the run directory is created here; the private socket directory (QMP,
//!   VNC, TPM, screendumps) gets the explicit user-only ACL, mode 0700 on
//!   Unix (`qemu_backend::prepare::prepare_run_dirs`, F2); the private directory
//!   is removed when the run is released, the run directory (`runs/<run_id>/`,
//!   QEMU log) stays for diagnostics until the VM is deleted and does not
//!   count towards the VM storage budget (it counts in `disk_used_bytes`);
//! - the UEFI variables are per VM (`vms/<vm_id>/firmware/primary.vars.fd`),
//!   copied from the firmware template of the profile on the first start
//!   (x86: OVMF of the QEMU distribution; Windows 11 ARM64: the Secure Boot
//!   template of the project's AArch64 firmware, ADR-0028) and reused
//!   afterwards ([`ensure_vm_vars`], F2); a legacy BIOS VM
//!   (SeaBIOS, ADR-0027) has none, and runs with the SeaBIOS image verified
//!   by the probe;
//! - each VM runs with the hardware profile of its declared guest and
//!   firmware (`DeviceProfile::for_guest`, ADR-0027/0028) on the newest
//!   machine of the profile's family; the accelerator is probed with that
//!   family and firmware before the first start that needs them (ADR-0007),
//!   the host reference at service start (q35 + UEFI on x86 hosts, `virt` +
//!   AArch64 UEFI with `-cpu host` under HVF on Apple Silicon);
//! - a TPM guest (Windows 11 ARM64) gets its swtpm state directory
//!   `vms/<vm_id>/tpm` (0700) and the approved swtpm, started by the backend
//!   in the run's container before QEMU (ADR-0028);
//! - QEMU distribution folder (`--qemu-dir`, the desktop's Settings): either
//!   the flat layout of the Windows build (binaries and `share/` together)
//!   or a Unix prefix (`bin/` + `share/qemu/`, for example Homebrew's
//!   `/opt/homebrew`, or its `bin/` folder); symbolic links of the binaries
//!   are resolved once here ([`resolve_qemu_layout`]) and the resolved files
//!   are hashed and run;
//! - the graceful stop runs in the background on the backend runtime
//!   ([`BackendPort::begin_shutdown`]): the supervisor thread is free during
//!   the ACPI wait and a forced stop can overtake it (F2); a stop whose
//!   escalation times out without observing the exit leaves the run
//!   **awaiting exit**: it is not released and its exit is reported by
//!   [`BackendPort::drain_observations`] whatever the exit cause (the
//!   escalation's own termination included);
//! - exits caused by the **priority path** (Emergency Stop) are told apart
//!   from the escalation's termination: the priority handler marks the run
//!   before terminating it, and such runs are left to the core's
//!   `after_emergency_stop` (`force_stop` confirms the end), never reported
//!   as an ordinary stop or exit, even when a graceful stop was pending;
//! - the private directory of a run is removed on every failed start path
//!   ([`PrivateDirGuard`]);
//! - screenshot (`screendump`, metadata only over IPC), input
//!   (`input-send-event`), reset and the display socket of the run (for the
//!   console proxy, `crate::display`) are connected (F2);
//! - F3: a VM restored from a baseline starts on its current overlay
//!   ([`BackendPort::set_start_disks`]): overlay and UEFI variables of the
//!   current state, the baseline's base disk as an explicit read-only
//!   backing node, base and baseline variables protected read-only for the
//!   whole run, the catalog guard kept until the run is released; the
//!   standalone disk is neither created nor used. `qemu-img` operations for
//!   baselines ([`QemuImageTool`]) run in their own Job Object, cancellable.
//!   The end of every run is reported with its cause
//!   ([`BackendPort::take_exits`]: clean only for an observed guest shutdown).
//! - the handles through which the approved media were hashed for a start
//!   ([`BackendPort::set_start_media`], `crate::start`) are kept with the
//!   catalog guard until the run is released: while the run lives the media
//!   copies cannot be written, renamed or deleted, so QEMU reads the bytes
//!   that were verified.
//! - a Windows guest with UEFI firmware that starts from its installation
//!   media onto a disk without an installed system gets the key of the
//!   "Press any key to boot from CD or DVD" prompt pressed for it during
//!   the first seconds of the run (`qemu_backend::boot_prompt`), in a task
//!   on the backend runtime that ends on its own, stops with the run and
//!   never fails the start; start and outcome go to the service log.
//! - a guest whose virtual CPUs stop on an unrecoverable error (QEMU
//!   `internal-error`, for example a triple fault under WHPX) is reset and
//!   resumed by the run itself, as hardware would, at most 3 times in 120 s
//!   (`qemu_backend::vcpu_fault`); every decision goes to the service log
//!   and to the audit (`vm_auto_reset`, actor `system`). Past the limit the
//!   guest is left stopped: the VM summary reports it (`vcpu_halt`), input
//!   is refused with a reason (`state_conflict`, `vcpu_halted`) instead of
//!   QEMU's `VM not running`, and a reset resumes it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lightvm_proto::ipc::{StopReason, VcpuHalt};
use lightvm_proto::{
    AuditOutcome, BackendObservation, DisplayGeometry, ErrorCode, HostCapacity, InputEvent,
    MediaId, NetworkProfile, PublicError, RunId, Screenshot, VmId, VmRecord,
};
use qemu_backend::cmdline::{DiskFormat, DiskSpec};
use qemu_backend::probe::{
    AcceleratorStatus, ProbeConfig, UnavailableReason, probe_accelerator, probe_accelerator_for,
    probe_host,
};
use qemu_backend::{
    Accelerator, BackendError, CpuModel, CpuPolicy, DeviceProfile, ExitCause, FirmwareKind,
    GuestNetwork, HostCapabilities, JobLimits, MachineType, ManagedPath, ManagedPaths,
    ProcessState, QemuRun, RunConfig, ShutdownPolicy, VcpuFaultEvent, VmLaunchSpec, boot_prompt,
    image, prepare,
};
use vm_core::media::VerifiedMedia;
use vm_core::ports::VmBackend;
use vm_storage::CatalogLayout;

use crate::engine::{AutoReset, BackendPort, GuardedMedia, ImageTool, StartDisks};
use crate::supervisor::{Backend, EmergencyOutcome, EmergencyStop, ParentLossPolicy};

type Registry = Arc<
    Mutex<
        BTreeMap<
            VmId,
            (
                RunId,
                qemu_backend::EmergencyStop,
                Option<crate::tools::Stop>,
            ),
        >,
    >,
>;

/// Runs terminated by the priority path (Emergency Stop), marked before the
/// termination: their exit belongs to the core's `after_emergency_stop`.
type PriorityKilled = Arc<Mutex<BTreeSet<(VmId, RunId)>>>;

/// Stop policy imposed when the UI is lost (`shutdown_vms`): replaces the
/// ordinary one for the stops that follow.
type StopOverride = Arc<Mutex<Option<ShutdownPolicy>>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Public backend error; the detail (with paths) stays on stderr.
fn public(e: &BackendError) -> PublicError {
    crate::diag!("lightvm-service: QEMU backend: {e}");
    e.to_public()
}

fn io_public(what: &str, e: &std::io::Error) -> PublicError {
    crate::diag!("lightvm-service: QEMU backend: {what}: {e}");
    PublicError::infrastructure(format!("QEMU backend: {what}"))
}

/// Name of the QEMU system emulator of this host in the distribution
/// (`qemu-system-aarch64` on Apple Silicon, ADR-0028).
const QEMU_SYSTEM: &str = if cfg!(windows) {
    "qemu-system-x86_64.exe"
} else {
    qemu_backend::probe::QEMU_SYSTEM_NAME
};
const QEMU_IMG: &str = if cfg!(windows) {
    "qemu-img.exe"
} else {
    "qemu-img"
};
const SWTPM: &str = if cfg!(windows) { "swtpm.exe" } else { "swtpm" };

/// Executables of a QEMU distribution folder, symbolic links resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuLayout {
    /// QEMU system emulator of this host.
    pub qemu_system: PathBuf,
    /// `qemu-img`.
    pub qemu_img: PathBuf,
    /// swtpm next to the binaries (or in the prefix `bin/`), if present.
    pub swtpm: Option<PathBuf>,
}

/// A path whose last component is a symbolic link is replaced by its
/// target (Homebrew's `bin/` links into the `Cellar`); other paths are kept
/// as they are (no `\\?\` form on Windows).
fn resolve_link(p: &Path) -> std::io::Result<PathBuf> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => std::fs::canonicalize(p),
        Ok(_) => Ok(p.to_path_buf()),
        Err(e) => Err(e),
    }
}

/// Executables of the QEMU distribution folder chosen by the user:
/// `<dir>/<qemu-system>` (Windows distribution, or a `bin/` folder chosen
/// directly) or `<dir>/bin/<qemu-system>` (Unix prefix such as
/// `/opt/homebrew`). `qemu-img` and `swtpm` are taken from the same folder.
/// Links are resolved so that the files hashed and run are the real ones;
/// the QEMU data folder is then found next to the resolved binary
/// (`share/` or `../share/qemu`, `qemu_backend::probe::qemu_share_dir`).
pub fn resolve_qemu_layout(dir: &Path) -> Result<QemuLayout, PublicError> {
    let exists = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    let bin = if exists(&dir.join(QEMU_SYSTEM)) {
        dir.to_path_buf()
    } else if exists(&dir.join("bin").join(QEMU_SYSTEM)) {
        dir.join("bin")
    } else {
        return Err(PublicError::unsupported(format!(
            "{QEMU_SYSTEM} not found in the QEMU distribution folder (nor in its bin folder)"
        )));
    };
    let real = |name: &str| {
        resolve_link(&bin.join(name))
            .map_err(|e| io_public(&format!("QEMU distribution: {name}"), &e))
    };
    let swtpm = exists(&bin.join(SWTPM)).then(|| real(SWTPM)).transpose()?;
    Ok(QemuLayout {
        qemu_system: real(QEMU_SYSTEM)?,
        qemu_img: real(QEMU_IMG)?,
        swtpm,
    })
}

/// Kinds of approved hashes a development approvals file can extend.
const APPROVAL_KINDS: [&str; 6] = [
    "win11-bundle",
    "qemu-system",
    "qemu-img",
    "firmware",
    "swtpm",
    "storage-helper",
];

/// Extends the approved hash lists of `probe` with a development approvals
/// file: one entry per line, `<sha256> <kind> [comment]`, `kind` one of
/// `qemu-system`, `qemu-img`, `firmware`, `swtpm`, `storage-helper`; empty lines and lines
/// starting with `#` are skipped. Any other line is an error: the file is
/// refused whole rather than partly applied. Returns the number of entries.
///
/// These approvals are for development (ADR-0028: the AArch64 firmware
/// hashes are pinned only when it is released; the macOS QEMU build is not
/// an ADR-0010 build): they never skip a verification, they only say which
/// files pass it.
pub fn load_approvals(probe: &mut ProbeConfig, text: &str) -> Result<usize, String> {
    let mut n = 0;
    let mut add: Vec<(&str, String)> = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.split_whitespace();
        let (Some(hash), Some(kind)) = (it.next(), it.next()) else {
            return Err(format!("line {}: expected `<sha256> <kind>`", i + 1));
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("line {}: not a SHA-256", i + 1));
        }
        let Some(kind) = APPROVAL_KINDS.iter().find(|k| **k == kind) else {
            return Err(format!(
                "line {}: unknown kind `{kind}` (expected {})",
                i + 1,
                APPROVAL_KINDS.join(", ")
            ));
        };
        add.push((kind, hash.to_ascii_lowercase()));
        n += 1;
    }
    for (kind, hash) in add {
        let list = match kind {
            "win11-bundle" => &mut probe.approved_win11_bundle_sha256,
            "qemu-system" => &mut probe.approved_qemu_system_sha256,
            "qemu-img" => &mut probe.approved_qemu_img_sha256,
            "firmware" => &mut probe.approved_firmware_sha256,
            "storage-helper" => &mut probe.approved_storage_helper_sha256,
            _ => &mut probe.approved_swtpm_sha256,
        };
        if !list.contains(&hash) {
            list.push(hash);
        }
    }
    Ok(n)
}

/// Configuration of the real QEMU backend.
#[derive(Debug, Clone)]
pub struct QemuSetup {
    /// Separate project QEMU/TPM/firmware bundle for Windows 11 x64.
    /// Default: `win11` below the ordinary QEMU directory.
    pub win11_dir: Option<PathBuf>,
    /// Directory of the approved QEMU distribution (binaries and `share/`).
    pub qemu_dir: PathBuf,
    /// Catalog root (`runs/` directory and managed media copies).
    pub catalog_root: PathBuf,
    /// Root of the private directories for the QMP/VNC sockets: it must be short
    /// (107-byte limit of a Unix socket path).
    pub private_root: PathBuf,
    /// Named CPU model. Default `Skylake-Client-v4`: with `qemu64` the
    /// reference guest (Ubuntu 26.04) does not reach the desktop (deviation
    /// D-1); `Skylake-Client-v4` is the model verified for live boot,
    /// installation and boot from disk (F1-17, F2-01). `-cpu host` stays
    /// refused (ADR-0011). Hosts whose CPU lacks the model's features are not
    /// verified (single reference host).
    pub cpu_model: String,
    /// Ordinary stop policy (`system_powerdown` â†’ `quit` â†’ kill).
    pub stop_policy: ShutdownPolicy,
    /// Maximum wait for the Emergency Stop and the forced stop.
    pub emergency_timeout: Duration,
    /// Run configuration.
    pub run_config: RunConfig,
    /// Probe configuration (hashes of the approved binaries, timeout).
    pub probe: ProbeConfig,
    /// Free space for the catalog in GiB, used only if the measurement on the
    /// catalog volume (`prepare::host_resources`) fails. It limits `disk_gib`
    /// at creation and disk growth; a disk already created stays bootable even
    /// with less free space.
    pub free_storage_gib: u64,
    /// Directory of the project's AArch64 firmware (ADR-0028:
    /// `lightvm-aarch64-code.fd`, `lightvm-aarch64-vars-blank.fd`,
    /// `lightvm-aarch64-vars-win.fd`); `None`: not looked for.
    pub firmware_dir: Option<PathBuf>,
    /// swtpm executable; `None`: the one in the QEMU distribution folder,
    /// if any ([`resolve_qemu_layout`]).
    pub swtpm: Option<PathBuf>,
    /// Folder of the storage helper (ADR-0030,
    /// `qemu_backend::storage_helper`); `None`: not looked for (Windows
    /// guests moved to another controller are then prepared by hand).
    pub storage_helper_dir: Option<PathBuf>,
}

impl QemuSetup {
    /// Default values for a distribution and a catalog.
    pub fn new(qemu_dir: PathBuf, catalog_root: PathBuf, private_root: PathBuf) -> Self {
        Self {
            win11_dir: None,
            qemu_dir,
            catalog_root,
            private_root,
            cpu_model: "Skylake-Client-v4".into(),
            stop_policy: ShutdownPolicy::default(),
            emergency_timeout: Duration::from_secs(10),
            run_config: RunConfig::default(),
            probe: ProbeConfig::default(),
            free_storage_gib: 256,
            firmware_dir: None,
            swtpm: None,
            storage_helper_dir: None,
        }
    }
}

/// Total physical memory in MiB, if detectable.
fn total_memory_mib() -> Option<u64> {
    let b = prepare::total_memory_bytes().ok()?;
    (b > 0).then_some(b / (1024 * 1024))
}

/// Logical processors of the host.
fn logical_cpus() -> u32 {
    std::thread::available_parallelism()
        .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX))
        .unwrap_or(1)
}

/// Job Object limits from the VM limits (ADR-0017):
/// - CPU cap: `cpu_max_percent` of the capacity of the assigned vCPUs,
///   expressed as a share of the whole machine in hundredths of a percentage
///   point (`vcpus × percent × 100 / logical processors`); 100 % = no cap;
/// - job memory: guest RAM plus `memory_margin_mib`.
pub fn job_limits(config: &lightvm_proto::VmConfig, logical: u32) -> JobLimits {
    let l = config.limits;
    let cpu_rate = (l.cpu_max_percent < 100).then(|| {
        let rate = u64::from(config.vcpus) * u64::from(l.cpu_max_percent) * 100
            / u64::from(logical.max(1));
        u32::try_from(rate.clamp(1, 10_000)).unwrap_or(10_000)
    });
    let job_memory_bytes = config
        .memory_mib
        .checked_add(u64::from(l.memory_margin_mib))
        .and_then(|m| m.checked_mul(1 << 20));
    JobLimits {
        cpu_rate,
        job_memory_bytes,
    }
}

/// Bytes used by the files under `dir` (recursive, without following links),
/// excluding `excluded`.
fn dir_usage(dir: &Path, excluded: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    rd.filter_map(Result::ok)
        .map(|e| {
            let p = e.path();
            match std::fs::symlink_metadata(&p) {
                Ok(m) if m.is_dir() => dir_usage(&p, excluded),
                Ok(m) if m.is_file() && p != excluded => m.len(),
                _ => 0,
            }
        })
        .sum()
}

/// Whether the firmware (and the TPM emulator) of the host reference
/// profile passed the probe's verification.
fn reference_ready(caps: &HostCapabilities) -> bool {
    let reference = DeviceProfile::host_reference();
    let firmware = match reference.firmware() {
        FirmwareKind::Uefi => caps.firmware.is_some(),
        FirmwareKind::SeaBios => caps.verified_seabios().is_ok(),
        FirmwareKind::UefiAarch64 => caps.verified_aarch64_firmware().is_ok(),
    };
    let tpm = !reference.needs_tpm() || caps.verified_swtpm().is_ok();
    firmware
        && tpm
        && caps
            .recommended_machine(reference.machine_family())
            .is_some()
}

/// Host capacity for the core, derived from the probe.
fn host_capacity(caps: &HostCapabilities, free_storage_gib: u64) -> HostCapacity {
    HostCapacity {
        logical_cpus: logical_cpus(),
        total_memory_mib: total_memory_mib().unwrap_or(4096),
        reserved_memory_mib: 2048,
        free_storage_gib,
        reserved_storage_gib: 16,
        accelerator_available: caps.accelerator.is_available() && reference_ready(caps),
        // `screendump` and `input-send-event` through QMP (F2).
        screenshot_available: true,
        input_available: true,
        // `qemu-img` image operations and overlays (F3).
        baseline_available: true,
    }
}

/// Free space the catalog volume must have for a VM to start (F6): the
/// overlay grows while the guest writes, and the reports, audit and
/// manifests need their reserve (ROADMAP 8). Below it the start is refused
/// with a clear `resource_limit` instead of the guest stopping on a full
/// disk shortly after.
pub const START_FREE_MIN: u64 = 2 << 30;

/// Start-time free-space check; an unmeasurable volume is not refused.
fn check_start_space(free_bytes: Option<u64>) -> Result<(), PublicError> {
    match free_bytes {
        Some(free) if free < START_FREE_MIN => Err(PublicError::resource_limit(
            "not enough free space in the catalog to start the VM: free some space first",
        )
        .with_detail("free_mib", (free >> 20).to_string())
        .with_detail("required_mib", (START_FREE_MIN >> 20).to_string())),
        _ => Ok(()),
    }
}

/// Hardware profile of a VM (ADR-0027): from its declared guest and
/// firmware, with the disk controller and display of a VM imported from
/// VMware (ADR-0030).
fn profile_for(config: &lightvm_proto::VmConfig) -> Result<DeviceProfile, PublicError> {
    DeviceProfile::for_config(config.guest_os, config.firmware, config.imported.as_ref()).map_err(
        |e| {
            crate::diag!("lightvm-service: hardware profile: {e}");
            PublicError::invalid_argument(
                "the firmware of the VM is not supported by its operating system",
            )
        },
    )
}

/// CPU model of a run with `profile`: `host` for the AArch64 profile under
/// HVF (ADR-0028), the configured nominal model otherwise.
fn cpu_for(profile: &DeviceProfile, nominal: Option<&CpuModel>) -> Result<CpuModel, PublicError> {
    match profile.cpu_policy() {
        CpuPolicy::Host => {
            CpuModel::host_for(profile, Accelerator::for_current_host()).map_err(|e| public(&e))
        }
        CpuPolicy::Nominal => nominal.cloned().ok_or_else(|| {
            PublicError::unsupported("no CPU model for this hardware profile on this host")
        }),
    }
}

/// Machine type for `profile`: the newest versioned machine of its family
/// (q35 for Linux and Windows Vista to 10, i440fx for Windows XP, virt for
/// Windows 11 ARM64).
fn machine_for(
    caps: &HostCapabilities,
    profile: &DeviceProfile,
) -> Result<MachineType, PublicError> {
    let family = profile.machine_family();
    caps.recommended_machine(family).cloned().ok_or_else(|| {
        PublicError::unsupported(format!(
            "the QEMU binary has no versioned {} machine type, required by the hardware profile of this VM",
            family.label()
        ))
    })
}

/// SeaBIOS image of the run: only the file found and hashed by the probe,
/// with the hash of the verified QEMU build (ADR-0027).
fn verified_seabios(caps: &HostCapabilities) -> Result<ManagedPath, PublicError> {
    let bios = caps.verified_seabios().map_err(|e| {
        crate::diag!("lightvm-service: SeaBIOS: {e}");
        PublicError::unsupported(format!(
            "legacy BIOS VMs need the SeaBIOS image of the approved QEMU build: {} not found or not the verified build; reinstall the approved QEMU distribution",
            qemu_backend::probe::SEABIOS_FILE
        ))
    })?;
    ManagedPath::verify(bios.path.clone()).map_err(|e| public(&e))
}

/// AArch64 firmware of the run: only the files hashed by the probe with an
/// approved hash (ADR-0028).
fn verified_aarch64_firmware(
    caps: &HostCapabilities,
) -> Result<&qemu_backend::Aarch64FirmwareInfo, PublicError> {
    caps.verified_aarch64_firmware().map_err(|e| {
        crate::diag!("lightvm-service: AArch64 firmware: {e}");
        PublicError::unsupported(
            "Windows 11 ARM64 VMs need the LightVM AArch64 firmware with an approved hash: firmware missing from the firmware folder or not approved",
        )
    })
}

/// swtpm of the run: only the executable hashed by the probe with an
/// approved hash (ADR-0028).
fn verified_swtpm(caps: &HostCapabilities) -> Result<&qemu_backend::SwtpmInfo, PublicError> {
    caps.verified_swtpm().map_err(|e| {
        crate::diag!("lightvm-service: swtpm: {e}");
        PublicError::unsupported(
            "VMs with a TPM need the swtpm TPM emulator with an approved hash: swtpm not found or not approved",
        )
    })
}

/// Static probe of the approved binaries (hashes checked before running
/// them) and real accelerator probe with the machine and CPU model of the
/// host reference profile (ADR-0007). Returns the capabilities, the
/// reference machine and the nominal CPU model of the x86 profiles (`None`
/// on Apple Silicon, where every profile runs with `-cpu host`).
fn probe_caps(
    setup: &QemuSetup,
    rt: &tokio::runtime::Runtime,
) -> Result<(HostCapabilities, MachineType, Option<CpuModel>), PublicError> {
    let layout = resolve_qemu_layout(&setup.qemu_dir)?;
    let qemu_system = ManagedPath::verify(layout.qemu_system).map_err(|e| public(&e))?;
    let qemu_img = ManagedPath::verify(layout.qemu_img).map_err(|e| public(&e))?;
    let mut cfg = setup.probe.clone();
    cfg.firmware_dir.clone_from(&setup.firmware_dir);
    cfg.swtpm = setup.swtpm.clone().or(layout.swtpm);
    let mut caps = probe_host(&qemu_system, &qemu_img, &cfg).map_err(|e| public(&e))?;
    let reference = DeviceProfile::host_reference();
    let machine = caps
        .recommended_machine(reference.machine_family())
        .cloned()
        .ok_or_else(|| {
            PublicError::unsupported(format!(
                "no versioned {} machine in the binary",
                reference.machine_family().label()
            ))
        })?;
    let nominal = match reference.cpu_policy() {
        CpuPolicy::Nominal => Some(caps.cpu_model(&setup.cpu_model).map_err(|e| public(&e))?),
        CpuPolicy::Host => None,
    };
    let cpu = cpu_for(&reference, nominal.as_ref())?;
    for d in caps.diagnostics() {
        crate::diag!("lightvm-service: QEMU probe: {}: {}", d.code, d.message);
    }
    let probe_dir = setup.private_root.join("probe");
    std::fs::create_dir_all(&probe_dir).map_err(|e| io_public("probe directory", &e))?;
    let probe_dir = ManagedPath::verify(probe_dir).map_err(|e| public(&e))?;
    caps.accelerator = rt.block_on(probe_accelerator(
        &caps,
        Accelerator::for_current_host(),
        &machine,
        reference.firmware(),
        &cpu,
        &probe_dir,
        &cfg,
    ));
    if !caps.accelerator.is_available() {
        // Local log: the full detail (paths included), which the public
        // message abbreviates.
        crate::diag!(
            "lightvm-service: accelerator not available: {}",
            caps.accelerator
        );
    }
    Ok((caps, machine, nominal))
}

/// Probe of the approved binaries and of the accelerator; returns the host,
/// the VM backend and the host capacity for the core.
///
/// Must be called outside a tokio runtime (it uses `block_on` on the backend's
/// own runtime).
pub fn probe(setup: QemuSetup) -> Result<(QemuHost, QemuVmBackend, HostCapacity), PublicError> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("lightvm-qemu")
        .enable_all()
        .build()
        .map_err(|e| io_public("runtime", &e))?;
    let (caps, machine, cpu) = probe_caps(&setup, &rt)?;
    let free_storage_gib = ManagedPath::verify(setup.catalog_root.clone())
        .and_then(|root| prepare::host_resources(&root))
        .map(|r| r.free_disk_bytes >> 30)
        .unwrap_or_else(|e| {
            crate::diag!(
                "lightvm-service: catalog free space not measured ({e}): using {} GiB",
                setup.free_storage_gib
            );
            setup.free_storage_gib
        });
    let capacity = host_capacity(&caps, free_storage_gib);
    // Private directory for the outputs of the `qemu-img` commands (F3).
    let img_dir = setup.private_root.join("img");
    std::fs::create_dir_all(&img_dir).map_err(|e| io_public("image log directory", &e))?;
    // Outputs left by `qemu-img` commands of a previous service that died
    // (prudent cleanup: only our own file names, regular files).
    if let Ok(rd) = std::fs::read_dir(&img_dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let ours =
                name.starts_with("img-") && (name.ends_with(".out") || name.ends_with(".err"));
            if ours && e.file_type().is_ok_and(|t| t.is_file()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let img_dir = ManagedPath::verify(img_dir).map_err(|e| public(&e))?;
    prepare::restrict_to_current_user(&img_dir).map_err(|e| public(&e))?;
    let helper = storage_helper(&setup, &caps, &machine, cpu.as_ref());
    let image_tool = Arc::new(QemuImageTool {
        qemu_img: caps.qemu_img.clone(),
        log_dir: img_dir,
        vars_template: caps.firmware.as_ref().map(|f| f.vars_template.clone()),
        helper,
    });
    let registry: Registry = Arc::default();
    let priority_killed: PriorityKilled = Arc::default();
    let stop_override: StopOverride = Arc::default();
    let host = QemuHost {
        version: caps.version.to_string(),
        accelerator: caps
            .accelerator
            .is_available()
            .then(|| Accelerator::for_current_host().qemu_name().to_owned()),
        // The probe's reason (QEMU's message, host paths reduced to file
        // names), not just "not detected".
        accelerator_problem: (!caps.accelerator.is_available())
            .then(|| caps.accelerator.public_message()),
        registry: registry.clone(),
        priority_killed: priority_killed.clone(),
        emergency_timeout: setup.emergency_timeout,
        stop_override: stop_override.clone(),
    };
    let backend = QemuVmBackend {
        rt,
        caps,
        machine,
        cpu,
        setup,
        runs: BTreeMap::new(),
        stops: BTreeMap::new(),
        private_dirs: BTreeMap::new(),
        registry,
        priority_killed,
        stop_override,
        start_disks: BTreeMap::new(),
        start_media: BTreeMap::new(),
        guards: BTreeMap::new(),
        exits: Vec::new(),
        image_tool,
        last_shots: BTreeMap::new(),
        boot_keys: BTreeMap::new(),
        nets: BTreeMap::new(),
        net_records: Vec::new(),
        tools: BTreeMap::new(),
        tools_records: Vec::new(),
        relaunch: BTreeMap::new(),
    };
    Ok((host, backend, capacity))
}

/// `qemu-img` operations for baselines (F3), each in its own Job Object
/// (`qemu_backend::image`). Paths are catalog paths decided by the storage.
#[derive(Debug)]
pub struct QemuImageTool {
    qemu_img: ManagedPath,
    log_dir: ManagedPath,
    vars_template: Option<PathBuf>,
    /// Approved storage helper and the machine it runs on (ADR-0030).
    helper: Option<(
        qemu_backend::storage_helper::HelperImage,
        qemu_backend::storage_helper::HelperMachine,
    )>,
}

impl QemuImageTool {
    fn cmd(&self, long: bool) -> image::ImageCommand<'_> {
        image::ImageCommand {
            qemu_img: &self.qemu_img,
            log_dir: &self.log_dir,
            timeout: if long {
                image::LONG_IMAGE_TIMEOUT
            } else {
                image::SHORT_IMAGE_TIMEOUT
            },
        }
    }
}

fn image_error(e: &BackendError) -> PublicError {
    match e {
        BackendError::StateConflict(m) if m.contains("cancelled") => {
            PublicError::state_conflict("operation cancelled")
        }
        other => public(other),
    }
}

fn verified(p: &Path) -> Result<ManagedPath, PublicError> {
    ManagedPath::verify(p).map_err(|e| public(&e))
}

impl ImageTool for QemuImageTool {
    fn convert(
        &self,
        src: &Path,
        dst: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), PublicError> {
        image::convert_standalone(&self.cmd(true), &verified(src)?, &verified(dst)?, cancel)
            .map_err(|e| image_error(&e))
    }
    fn compare(&self, a: &Path, b: &Path, cancel: &dyn Fn() -> bool) -> Result<bool, PublicError> {
        image::images_identical(&self.cmd(true), &verified(a)?, &verified(b)?, cancel)
            .map_err(|e| image_error(&e))
    }
    fn check(&self, p: &Path, cancel: &dyn Fn() -> bool) -> Result<(), PublicError> {
        image::check_image(&self.cmd(true), &verified(p)?, cancel).map_err(|e| image_error(&e))
    }
    fn virtual_size(&self, p: &Path) -> Result<u64, PublicError> {
        image::virtual_size(&self.cmd(false), &verified(p)?).map_err(|e| image_error(&e))
    }
    fn create_overlay(&self, backing_ref: &str, size: u64, dst: &Path) -> Result<(), PublicError> {
        image::create_overlay_ref(&self.cmd(false), backing_ref, size, &verified(dst)?)
            .map_err(|e| image_error(&e))
    }
    fn firmware_vars_template(&self) -> Option<PathBuf> {
        self.vars_template.clone()
    }
    fn vmdk_chain_info(
        &self,
        top: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> Result<String, PublicError> {
        image::vmdk_chain_info(&self.cmd(false), &verified(top)?, cancel)
            .map_err(|e| image_error(&e))
    }
    fn convert_vmdk(
        &self,
        src: &Path,
        dst: &Path,
        cancel: &dyn Fn() -> bool,
        progress: &mut dyn FnMut(u8),
    ) -> Result<(), PublicError> {
        image::convert_vmdk(
            &self.cmd(true),
            &verified(src)?,
            &verified(dst)?,
            cancel,
            progress,
        )
        .map_err(|e| image_error(&e))
    }
    fn free_bytes(&self, dir: &Path) -> Option<u64> {
        let dir = ManagedPath::verify(dir).ok()?;
        prepare::host_resources(&dir)
            .ok()
            .map(|r| r.free_disk_bytes)
    }
    fn internal_snapshot(
        &self,
        disk: &Path,
        action: crate::engine::DiskSnapshotAction,
        tag: &str,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), PublicError> {
        use crate::engine::DiskSnapshotAction as A;
        let action = match action {
            A::Create => image::SnapshotAction::Create,
            A::Apply => image::SnapshotAction::Apply,
            A::Delete => image::SnapshotAction::Delete,
        };
        image::internal_snapshot(&self.cmd(true), action, &verified(disk)?, tag, cancel)
            .map_err(|e| image_error(&e))
    }
    fn convert_snapshot(
        &self,
        src: &Path,
        tag: &str,
        dst: &Path,
        cancel: &dyn Fn() -> bool,
    ) -> Result<(), PublicError> {
        image::convert_snapshot(
            &self.cmd(true),
            &verified(src)?,
            tag,
            &verified(dst)?,
            cancel,
        )
        .map_err(|e| image_error(&e))
    }
    fn storage_helper_available(&self) -> bool {
        self.helper.is_some()
    }
    fn run_storage_helper(
        &self,
        disk: &Path,
        keys: &[String],
        reg: Option<&str>,
        cancel: &dyn Fn() -> bool,
    ) -> Result<qemu_backend::storage_helper::HelperReport, PublicError> {
        let Some((image, machine)) = &self.helper else {
            return Err(PublicError::unsupported("storage helper not available"));
        };
        let job = qemu_backend::storage_helper::HelperJob {
            keys: keys.to_vec(),
            reg: reg.map(str::to_owned),
        };
        qemu_backend::storage_helper::run_helper(
            machine,
            image,
            &verified(disk)?,
            &job,
            &self.log_dir,
            cancel,
        )
        .map_err(|e| image_error(&e))
    }
}

impl QemuImageTool {
    /// Image tool over an approved `qemu-img` with a private directory for
    /// its outputs (tests and tools; the service builds it in [`probe`]).
    #[must_use]
    pub fn new(qemu_img: ManagedPath, log_dir: ManagedPath) -> Self {
        Self {
            qemu_img,
            log_dir,
            vars_template: None,
            helper: None,
        }
    }
}

/// The storage helper of the installation (ADR-0030), when its folder is
/// configured, both files are there with an approved SHA-256 and the probe
/// verified the accelerator: it runs on the host reference machine (q35),
/// the nominal CPU model and SeaBIOS of the approved build. Anything else
/// leaves Windows guests moved to another controller to the manual
/// preparation (with a diagnostic).
fn storage_helper(
    setup: &QemuSetup,
    caps: &HostCapabilities,
    machine: &MachineType,
    cpu: Option<&CpuModel>,
) -> Option<(
    qemu_backend::storage_helper::HelperImage,
    qemu_backend::storage_helper::HelperMachine,
)> {
    let dir = setup.storage_helper_dir.as_ref()?;
    let image = match qemu_backend::storage_helper::HelperImage::locate(
        dir,
        &setup.probe.approved_storage_helper_sha256,
    ) {
        Ok(Some(i)) => i,
        Ok(None) => {
            crate::diag!(
                "lightvm-service: storage helper not installed ({}): imported Windows guests moved to another disk controller need the manual preparation",
                dir.display()
            );
            return None;
        }
        Err(e) => {
            crate::diag!("lightvm-service: storage helper not used: {e}");
            return None;
        }
    };
    let cpu = cpu?.clone();
    if !caps.accelerator.is_available()
        || machine.family() != qemu_backend::cmdline::MachineFamily::Q35
    {
        return None;
    }
    let bios = verified_seabios(caps).ok();
    Some((
        image,
        qemu_backend::storage_helper::HelperMachine {
            qemu_system: caps.qemu_system.clone(),
            machine: machine.clone(),
            accelerator: Accelerator::for_current_host(),
            cpu,
            bios,
        },
    ))
}

/// Paths of a run for `qemu-backend`, all decided by the service.
#[derive(Debug)]
struct RunPaths {
    tools_iso: Option<ManagedPath>,
    run_id: RunId,
    qemu_system: ManagedPath,
    /// OVMF code (UEFI profiles only).
    firmware_code: Option<ManagedPath>,
    /// UEFI variables of the VM (UEFI profiles only: SeaBIOS has no NVRAM).
    firmware_vars: Option<ManagedPath>,
    /// SeaBIOS image verified by the probe (SeaBIOS profiles only).
    seabios: Option<ManagedPath>,
    /// swtpm verified by the probe (TPM profiles only).
    swtpm: Option<ManagedPath>,
    /// swtpm state directory of the VM (TPM profiles only).
    tpm_state: Option<ManagedPath>,
    disk: ManagedPath,
    /// Base of the overlay (F3), explicit backing node.
    backing: Option<ManagedPath>,
    /// Base and baseline variables, protected read-only (F3).
    readonly: Vec<ManagedPath>,
    run_dir: ManagedPath,
    private_dir: ManagedPath,
    media: BTreeMap<MediaId, ManagedPath>,
}

impl RunPaths {
    fn check(&self, run: &RunId) -> qemu_backend::error::Result<()> {
        if *run == self.run_id {
            Ok(())
        } else {
            Err(BackendError::invalid("run_id", "different run"))
        }
    }
}

impl ManagedPaths for RunPaths {
    fn tools_iso(&self, run: &RunId) -> qemu_backend::error::Result<Option<ManagedPath>> {
        self.check(run)?;
        Ok(self.tools_iso.clone())
    }
    fn qemu_system(&self) -> qemu_backend::error::Result<ManagedPath> {
        Ok(self.qemu_system.clone())
    }
    fn firmware_code(&self) -> qemu_backend::error::Result<ManagedPath> {
        self.firmware_code
            .clone()
            .ok_or_else(|| BackendError::Unsupported {
                what: "UEFI firmware".into(),
                hint: "no UEFI firmware prepared for this run".into(),
            })
    }
    fn firmware_vars(&self, run: &RunId) -> qemu_backend::error::Result<Option<ManagedPath>> {
        self.check(run)?;
        Ok(self.firmware_vars.clone())
    }
    fn seabios(&self) -> qemu_backend::error::Result<ManagedPath> {
        self.seabios
            .clone()
            .ok_or_else(|| BackendError::Unsupported {
                what: "SeaBIOS firmware".into(),
                hint: "no SeaBIOS image prepared for this run".into(),
            })
    }
    fn disk(&self, run: &RunId) -> qemu_backend::error::Result<Option<ManagedPath>> {
        self.check(run)?;
        Ok(Some(self.disk.clone()))
    }
    fn protected_readonly(&self, run: &RunId) -> qemu_backend::error::Result<Vec<ManagedPath>> {
        self.check(run)?;
        Ok(self
            .readonly
            .iter()
            .cloned()
            .chain(self.tools_iso.iter().cloned())
            .collect())
    }
    fn disk_backing(&self, run: &RunId) -> qemu_backend::error::Result<Option<ManagedPath>> {
        self.check(run)?;
        Ok(self.backing.clone())
    }
    fn media(&self, media: &MediaId) -> qemu_backend::error::Result<ManagedPath> {
        self.media
            .get(media)
            .cloned()
            .ok_or_else(|| BackendError::invalid("media", "medium not verified by the core"))
    }
    fn run_dir(&self, run: &RunId) -> qemu_backend::error::Result<ManagedPath> {
        self.check(run)?;
        Ok(self.run_dir.clone())
    }
    fn private_dir(&self, run: &RunId) -> qemu_backend::error::Result<ManagedPath> {
        self.check(run)?;
        Ok(self.private_dir.clone())
    }
    fn swtpm(&self) -> qemu_backend::error::Result<ManagedPath> {
        self.swtpm.clone().ok_or_else(|| BackendError::Unsupported {
            what: "TPM emulator".into(),
            hint: "no swtpm prepared for this run".into(),
        })
    }
    fn tpm_state_dir(&self, run: &RunId) -> qemu_backend::error::Result<Option<ManagedPath>> {
        self.check(run)?;
        Ok(self.tpm_state.clone())
    }
}

/// Absolute path of a managed copy (`ManagedRelPath`, `/` separator).
fn managed_abs(root: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(root.to_path_buf(), |p, c| p.join(c))
}

/// Graceful stop of a run in progress on the backend runtime.
type StopTask = (
    RunId,
    tokio::task::JoinHandle<qemu_backend::error::Result<qemu_backend::ExitReport>>,
);

/// VM backend over `qemu-backend`.
pub struct QemuVmBackend {
    rt: tokio::runtime::Runtime,
    caps: HostCapabilities,
    machine: MachineType,
    /// Nominal CPU model of the x86 profiles (`None` on Apple Silicon).
    cpu: Option<CpuModel>,
    setup: QemuSetup,
    runs: BTreeMap<VmId, Arc<QemuRun>>,
    /// Graceful stops running in the background (escalation of
    /// `QemuRun::shutdown`), per VM.
    stops: BTreeMap<VmId, StopTask>,
    /// Private (socket) directory of each run, removed on release.
    private_dirs: BTreeMap<VmId, PathBuf>,
    registry: Registry,
    priority_killed: PriorityKilled,
    stop_override: StopOverride,
    /// Current-state files for the next start of a VM (F3), by run.
    start_disks: BTreeMap<VmId, (RunId, StartDisks)>,
    /// Protected handles of the media verified for the next start of a VM.
    start_media: BTreeMap<VmId, (RunId, Vec<Box<dyn GuardedMedia>>)>,
    /// Guards of the running VMs (catalog guard of the current state, F3;
    /// handles of the verified media), dropped on release.
    guards: BTreeMap<VmId, Vec<Box<dyn Send>>>,
    /// Ends of runs not yet reported (`true` = observed guest shutdown).
    exits: Vec<(VmId, RunId, bool)>,
    /// Image operations for baselines.
    image_tool: Arc<QemuImageTool>,
    /// Last screenshot of each VM (PNG in memory, at most the byte limit of
    /// the request), taken once by the engine for an agent session (F4).
    last_shots: BTreeMap<VmId, qemu_backend::screenshot::CapturedScreenshot>,
    /// Presses of the key at the CD prompt of the Windows UEFI media
    /// (`qemu_backend::boot_prompt`), per VM; aborted when the run is
    /// released.
    boot_keys: BTreeMap<VmId, tokio::task::JoinHandle<()>>,
    /// Supervisor network of the runs on the endpoint allowlist (ADR-0033).
    nets: BTreeMap<VmId, super::network::NetRun>,
    /// Network records of runs already released, not yet taken.
    net_records: Vec<crate::engine::NetworkRecord>,
    tools: BTreeMap<VmId, crate::tools::ToolsRun>,
    tools_records: Vec<crate::engine::ToolsRecord>,
    /// What a cold reboot of a running VM needs (WHPX runs: QEMU ends on
    /// every reset and the run starts again with new processes).
    relaunch: BTreeMap<VmId, Relaunch>,
}

/// Launch inputs kept for a cold reboot within the same run (R6-05 §15,
/// R6-07b).
#[derive(Debug)]
struct Relaunch {
    vm: VmRecord,
    caps: HostCapabilities,
    spec: VmLaunchSpec,
    paths: RunPaths,
    /// Cold reboots in the last [`COLD_REBOOT_WINDOW`].
    recent: Vec<Instant>,
}

/// At most [`COLD_REBOOTS`] cold reboots within this window; the next reset
/// ends the run (a guest rebooting in a loop is stopped, as a halt).
const COLD_REBOOT_WINDOW: Duration = Duration::from_secs(300);
const COLD_REBOOTS: usize = 10;

/// Route of a graceful stop task that ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FinishedStop {
    /// The run was terminated by the priority path: not reported, the run is
    /// kept for the core's `after_emergency_stop` (`force_stop`).
    LeaveToEmergency,
    /// Exit observed: run released, stop reported as completed.
    Released,
    /// Escalation timed out with the process still alive: stop reported as
    /// failed, run kept "awaiting exit" (its exit is reported later by
    /// `drain_observations`, whatever the cause).
    AwaitingExit,
}

fn finished_stop_route(priority_killed: bool, stop_ok: bool, exited: bool) -> FinishedStop {
    if priority_killed {
        FinishedStop::LeaveToEmergency
    } else if stop_ok || exited {
        FinishedStop::Released
    } else {
        FinishedStop::AwaitingExit
    }
}

/// `true` if the exit of a run is to be reported as an observation: the
/// process exited, no graceful stop is in progress for it (that one reports
/// through `finished_shutdowns`) and the priority path did not terminate it.
/// Any other exit cause is reported, the escalation's termination included.
fn exit_to_report(state: &ProcessState, graceful_in_progress: bool, priority_killed: bool) -> bool {
    !graceful_in_progress && !priority_killed && matches!(state, ProcessState::Exited { .. })
}

/// Removes a run's private directory when dropped, unless disarmed: every
/// error path of a start (preparation, firmware, disk, launch) cleans it up.
struct PrivateDirGuard(Option<PathBuf>);

impl PrivateDirGuard {
    fn new(dir: PathBuf) -> Self {
        Self(Some(dir))
    }

    /// The run started: the directory now belongs to the run.
    fn disarm(mut self) -> PathBuf {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for PrivateDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            remove_private_dir(&dir);
        }
    }
}

impl std::fmt::Debug for QemuVmBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QemuVmBackend")
            .field("machine", &self.machine)
            .field("cpu", &self.cpu)
            .field("runs", &self.runs.len())
            .finish_non_exhaustive()
    }
}

impl QemuVmBackend {
    /// [`VmBackend::start`] without the log of a refusal.
    fn start_run(
        &mut self,
        vm: &VmRecord,
        run_id: RunId,
        media: &[VerifiedMedia],
    ) -> Result<(), PublicError> {
        // F3: files of the current state for this run, if the catalog gave
        // them (with its guard, kept until the run is released). Taken
        // first: every early error below drops them (and the handles on the
        // baseline, overlay and media) instead of leaving them held until
        // the next start.
        let current = self
            .start_disks
            .remove(&vm.id)
            .filter(|(r, _)| *r == run_id)
            .map(|(_, d)| d);
        // Handles of the media verified for this run: kept from before the
        // hash until the run is released (dropped here if the start fails).
        let media_guards = self
            .start_media
            .remove(&vm.id)
            .filter(|(r, _)| *r == run_id)
            .map(|(_, g)| g)
            .unwrap_or_default();
        if self.exited(vm.id) {
            // Previous run exited but never released (for example a stop that
            // completed after the escalation timeout).
            self.release(vm.id);
        }
        if self.runs.contains_key(&vm.id) {
            return Err(PublicError::state_conflict("run already active for the VM"));
        }
        self.ensure_current_probe()?;
        // ADR-0027: hardware profile of the declared guest and firmware, the
        // newest machine of its family, accelerator probed for both.
        let profile = profile_for(&vm.config)?;
        let (mut caps, bundle_guard) = if vm.config.guest_os == lightvm_proto::GuestOs::Windows11X64
        {
            let (caps, guard) = self.windows11_capabilities()?;
            (caps, Some(guard))
        } else {
            (self.caps.clone(), None)
        };
        let machine = machine_for(&caps, &profile)?;
        self.ensure_profile_probe(&mut caps, &profile, &machine)?;
        if vm.config.guest_os != lightvm_proto::GuestOs::Windows11X64 {
            self.caps = caps.clone();
        }
        check_start_space(
            ManagedPath::verify(self.setup.catalog_root.clone())
                .and_then(|r| prepare::host_resources(&r))
                .ok()
                .map(|r| r.free_disk_bytes),
        )?;
        if let Some(budget) = vm.config.limits.storage_budget_gib {
            let vm_dir = managed_abs(
                &self.setup.catalog_root,
                CatalogLayout::vm_dir(&vm.id).as_str(),
            );
            let primary = managed_abs(
                &self.setup.catalog_root,
                CatalogLayout::primary_disk(&vm.id).as_str(),
            );
            let used = dir_usage(&vm_dir, &primary);
            if used > budget << 30 {
                return Err(PublicError::resource_limit("VM storage budget exceeded")
                    .with_detail("used_mib", (used >> 20).to_string())
                    .with_detail("budget_gib", budget.to_string()));
            }
        }
        // From here on every error path removes the private directory.
        let private_guard = PrivateDirGuard::new(self.private_dir_for(run_id));
        let mut paths = self.prepare(&caps, vm, run_id, media, current.as_ref(), &profile)?;
        let tools = if vm.config.tools.enabled {
            let binaries = crate::tools::ToolsRun::load_binaries()?;
            let journal = ManagedPath::verify(
                self.setup
                    .catalog_root
                    .join("vms")
                    .join(vm.id.to_string())
                    .join("tools-journal"),
            )
            .map_err(|e| public(&e))?;
            prepare::restrict_to_current_user(&journal).map_err(|e| public(&e))?;
            let t = crate::tools::ToolsRun::start(
                vm.id,
                run_id,
                &vm.config.tools,
                paths.private_dir.as_path(),
                journal.as_path(),
                &binaries,
            )?;
            paths.tools_iso = Some(
                ManagedPath::verify(paths.private_dir.as_path().join("tools.iso"))
                    .map_err(|e| public(&e))?,
            );
            Some(t)
        } else {
            None
        };
        let spec = VmLaunchSpec {
            run_id,
            machine,
            profile,
            accelerator: Accelerator::for_current_host(),
            cpu: cpu_for(&profile, self.cpu.as_ref())?,
            vcpus: vm.config.vcpus,
            // Imported VMs keep the CPU topology of the source (ADR-0030).
            cores_per_socket: vm.config.imported.and_then(|h| h.cores_per_socket),
            memory_mib: u32::try_from(vm.config.memory_mib)
                .map_err(|_| PublicError::resource_limit("memory out of range"))?,
            disk: Some(DiskSpec {
                format: DiskFormat::Qcow2,
            }),
            install_media: vm.config.install_media,
            data_media: vm.config.data_media,
            limits: job_limits(&vm.config, logical_cpus()),
            network: match vm.config.network {
                NetworkProfile::Offline if tools.is_some() => GuestNetwork::Supervisor,
                NetworkProfile::Nat if tools.is_some() => GuestNetwork::NatTools,
                NetworkProfile::Offline => GuestNetwork::None,
                NetworkProfile::Nat => GuestNetwork::Nat,
                NetworkProfile::Endpoints | NetworkProfile::FilteredInternet => {
                    GuestNetwork::Supervisor
                }
            },
        };
        // Windows UEFI media on a disk without an installed system: the CD
        // prompt is answered by the backend (read before QEMU opens the disk;
        // an overlay of a baseline is never blank).
        let boot_key = boot_prompt::boot_prompt_key_needed(
            vm.config.guest_os,
            spec.profile.firmware(),
            boot_prompt::install_media_boots_first(&spec),
            boot_prompt::inspect_disk(paths.disk.as_path(), paths.backing.is_some()),
        );
        let run = self
            .rt
            .block_on(QemuRun::start(
                &caps,
                &spec,
                &paths,
                self.setup.run_config.clone(),
            ))
            .map_err(|e| public(&e))?;
        if spec.accelerator == Accelerator::Whpx {
            self.relaunch.insert(
                vm.id,
                Relaunch {
                    vm: vm.clone(),
                    caps: caps.clone(),
                    spec: spec.clone(),
                    paths,
                    recent: Vec::new(),
                },
            );
        }
        if boot_key {
            crate::diag!(
                "lightvm-service: Windows UEFI setup on a blank disk: pressing `{}` at the CD boot prompt every {:?} for {:?}",
                boot_prompt::BOOT_PROMPT_KEY,
                boot_prompt::BOOT_PROMPT_INTERVAL,
                boot_prompt::BOOT_PROMPT_WINDOW
            );
            let presses = run.boot_prompt_keys();
            let task = self.rt.spawn(async move {
                let r = presses.await;
                crate::diag!(
                    "lightvm-service: CD boot prompt key: {} sent, {} failed, end {:?}",
                    r.sent,
                    r.failed,
                    r.end
                );
            });
            self.boot_keys.insert(vm.id, task);
        }
        // ADR-0033: the network of the run (the plan's mode, decided by the
        // core); for the endpoint allowlist the supervisor's stack attaches
        // to QEMU's netdev socket, with nothing allowed until the engine
        // applies the allowed endpoints.
        let (net, records) = super::network::setup(vm, run_id, run.net_socket(), tools.as_ref());
        self.net_records.extend(records);
        if let Some(n) = net {
            self.nets.insert(vm.id, n);
        }
        lock(&self.registry).insert(
            vm.id,
            (
                run_id,
                run.emergency_stop_handle(),
                tools.as_ref().map(crate::tools::ToolsRun::stop_handle),
            ),
        );
        if let Some(t) = tools {
            self.tools.insert(vm.id, t);
        }
        self.runs.insert(vm.id, Arc::new(run));
        self.private_dirs.insert(vm.id, private_guard.disarm());
        let mut held: Vec<Box<dyn Send>> = Vec::new();
        if let Some(guard) = bundle_guard {
            held.push(Box::new(guard));
        }
        if let Some(d) = current {
            held.push(Box::new(d.guard));
        }
        held.extend(
            media_guards
                .into_iter()
                .map(|g| Box::new(g) as Box<dyn Send>),
        );
        self.guards.insert(vm.id, held);
        Ok(())
    }

    /// A fresh, isolated probe of the project bundle. Ordinary profiles keep
    /// using the upstream capabilities, binary and firmware.
    pub fn windows11_capabilities(
        &self,
    ) -> Result<(HostCapabilities, qemu_backend::storage_guard::StorageGuards), PublicError> {
        let root = self
            .setup
            .win11_dir
            .clone()
            .unwrap_or_else(|| self.setup.qemu_dir.join("win11"));
        let bundle = super::win11::open(&root, &self.setup.probe.approved_win11_bundle_sha256)?;
        let mut cfg = self.setup.probe.clone();
        cfg.approved_qemu_system_sha256
            .push(bundle.hashes["qemu/qemu-system-x86_64.exe"].clone());
        cfg.approved_swtpm_sha256
            .push(bundle.hashes["swtpm/swtpm.exe"].clone());
        cfg.swtpm = Some(root.join("swtpm/swtpm.exe"));
        let exe = ManagedPath::verify(root.join("qemu/qemu-system-x86_64.exe"))
            .map_err(|e| public(&e))?;
        let mut caps = probe_host(&exe, &self.caps.qemu_img, &cfg).map_err(|e| public(&e))?;
        caps.firmware = Some(qemu_backend::probe::FirmwareInfo {
            code: bundle.root.join("firmware/lightvm-x64-code.fd"),
            code_sha256: bundle.hashes["firmware/lightvm-x64-code.fd"].clone(),
            vars_template: bundle.root.join("firmware/lightvm-x64-vars-win.fd"),
            vars_sha256: bundle.hashes["firmware/lightvm-x64-vars-win.fd"].clone(),
            matches_verified: true,
        });
        Ok((caps, bundle.guard))
    }
    /// F6: before every start the files the probe depends on (QEMU binaries,
    /// firmware) are hashed again; if they changed since the probe (QEMU
    /// updated or replaced, firmware changed while the service runs) the
    /// probe is repeated and the capabilities refreshed, or the start is
    /// refused with the probe's reason (for example an unapproved binary).
    fn ensure_current_probe(&mut self) -> Result<(), PublicError> {
        let recorded = self.caps.fingerprint();
        let now = qemu_backend::probe::current_fingerprint(&self.caps).map_err(|e| public(&e))?;
        let (setup, rt) = (&self.setup, &self.rt);
        let fresh =
            qemu_backend::probe::reprobe_if_changed(&recorded, &now, || Ok(probe_caps(setup, rt)))
                .map_err(|e| public(&e))?;
        let Some((probed, changed)) = fresh else {
            return Ok(());
        };
        crate::diag!(
            "lightvm-service: {} changed since the probe: probing again",
            changed.join(", ")
        );
        let (caps, machine, cpu) = probed.map_err(|e| {
            PublicError::unsupported(format!(
                "QEMU or its firmware changed since LightVM checked them ({}), and the new files did not pass the check: {}",
                changed.join(", "),
                e.message
            ))
        })?;
        let available = caps.accelerator.is_available();
        self.caps = caps;
        self.machine = machine;
        self.cpu = cpu;
        if !available {
            return Err(PublicError::unsupported(
                "QEMU or its firmware changed and the accelerator probe failed with the new files",
            ));
        }
        Ok(())
    }

    /// ADR-0007 per profile: the accelerator must have been probed with the
    /// machine family and firmware of `profile` (q35 + UEFI is probed at
    /// service start; the others on the first start that needs them, then
    /// cached until QEMU or its firmware change). Before probing, the
    /// profile's devices and firmware are checked so that the refusal says
    /// what is missing.
    fn ensure_profile_probe(
        &mut self,
        caps: &mut HostCapabilities,
        profile: &DeviceProfile,
        machine: &MachineType,
    ) -> Result<(), PublicError> {
        let missing = caps.missing_devices(profile);
        if !missing.is_empty() {
            return Err(PublicError::unsupported(format!(
                "the QEMU binary lacks devices of the hardware profile of this VM: {}",
                missing.join(", ")
            )));
        }
        if !profile.runs_on_this_host() {
            return Err(PublicError::unsupported(
                "this host cannot run the VM's operating system with hardware acceleration",
            ));
        }
        match profile.firmware() {
            FirmwareKind::SeaBios => {
                verified_seabios(caps)?;
            }
            FirmwareKind::UefiAarch64 => {
                verified_aarch64_firmware(caps)?;
            }
            FirmwareKind::Uefi => {}
        }
        if profile.needs_tpm() {
            verified_swtpm(caps)?;
        }
        let cpu = cpu_for(profile, self.cpu.as_ref())?;
        let target = profile.probe_target();
        // A probe that did not complete (timeout, launch error) is not a
        // verdict on the host: it is retried at the next start.
        if target != qemu_backend::ProbeTarget::host_reference()
            && matches!(
                caps.accelerator_for(target),
                AcceleratorStatus::Unavailable {
                    reason: UnavailableReason::ProbeFailed { .. },
                    ..
                }
            )
        {
            caps.record_accelerator(target, AcceleratorStatus::NotProbed);
        }
        let probe_dir = self.setup.private_root.join("probe");
        std::fs::create_dir_all(&probe_dir).map_err(|e| io_public("probe directory", &e))?;
        let probe_dir = ManagedPath::verify(probe_dir).map_err(|e| public(&e))?;
        let status = self.rt.block_on(probe_accelerator_for(
            caps,
            Accelerator::for_current_host(),
            profile,
            machine,
            &cpu,
            &probe_dir,
            &self.setup.probe,
        ));
        if status.is_available() {
            Ok(())
        } else {
            crate::diag!(
                "lightvm-service: accelerator with the {} machine and {} firmware: {status}",
                target.family.label(),
                target.firmware.label()
            );
            Err(public(&BackendError::AcceleratorUnavailable(status)))
        }
    }

    fn run(&self, vm_id: VmId, run_id: RunId) -> Result<&Arc<QemuRun>, PublicError> {
        match self.runs.get(&vm_id) {
            Some(r) if r.run_id() == run_id => Ok(r),
            Some(_) => Err(PublicError::state_conflict(
                "run differs from the active one",
            )),
            None => Err(PublicError::state_conflict("no active run")),
        }
    }

    /// Releases a terminated run: QMP, sockets, protected files, Job Object,
    /// private directory.
    fn release(&mut self, vm_id: VmId) {
        // F3: only an observed guest shutdown is a clean end.
        let ended = self.runs.get(&vm_id).map(|run| {
            let clean = matches!(
                run.state(),
                ProcessState::Exited {
                    cause: ExitCause::GuestShutdown,
                    ..
                }
            );
            (run.run_id(), clean)
        });
        self.release_ended(vm_id, ended);
    }

    /// [`Self::release`] of the run `ended` (`(run, clean end)`), also when
    /// its processes are already gone from `runs` (failed cold reboot).
    fn release_ended(&mut self, vm_id: VmId, ended: Option<(RunId, bool)>) {
        self.relaunch.remove(&vm_id);
        if let Some(mut t) = self.tools.remove(&vm_id) {
            t.stop_handle().close();
            t.files.stop();
            if let Some((run_id, _)) = ended {
                self.tools_records.extend(
                    t.records()
                        .into_iter()
                        .map(|r| crate::engine::ToolsRecord::file(vm_id, run_id, r)),
                );
            }
        }
        lock(&self.registry).remove(&vm_id);
        // ADR-0033: the run's network ends with it (proxied connections
        // reset, records kept for the audit).
        if let Some(mut n) = self.nets.remove(&vm_id) {
            let r = n.stop(vm_id);
            self.net_records.extend(r);
            // One summary of what the allowlist refused during the run.
            self.net_records.extend(n.summary_record(vm_id));
        }
        if let Some(task) = self.boot_keys.remove(&vm_id) {
            task.abort();
        }
        self.last_shots.remove(&vm_id);
        lock(&self.priority_killed).retain(|(vm, _)| *vm != vm_id);
        // A graceful stop still running ends as soon as it sees the exit
        // (the process is gone when a run is released).
        if let Some((_, task)) = self.stops.remove(&vm_id) {
            let _ = self.rt.block_on(task);
        }
        if let Some((run_id, clean)) = ended {
            self.exits.push((vm_id, run_id, clean));
        }
        if let Some(run) = self.runs.remove(&vm_id) {
            let Ok(run) = Arc::try_unwrap(run) else {
                crate::diag!("lightvm-service: run still referenced, not closed");
                return;
            };
            match self.rt.block_on(run.close()) {
                Ok(r) if r.active_at_close > 0 => crate::diag!(
                    "lightvm-service: {} processes still active when closing the run",
                    r.active_at_close
                ),
                Ok(_) => {}
                Err(e) => crate::diag!("lightvm-service: closing the run: {e}"),
            }
        }
        if let Some(dir) = self.private_dirs.remove(&vm_id) {
            remove_private_dir(&dir);
        }
        // Catalog guard released after QEMU has closed the files.
        self.guards.remove(&vm_id);
    }

    /// The priority path (Emergency Stop) terminated this run.
    fn priority_killed(&self, vm_id: VmId, run_id: RunId) -> bool {
        lock(&self.priority_killed).contains(&(vm_id, run_id))
    }

    /// Private directory of a run: last 12 hexadecimal characters of the run
    /// (random part of the UUID v7), for a short socket path.
    fn private_dir_for(&self, run_id: RunId) -> PathBuf {
        let short: String = run_id
            .to_string()
            .chars()
            .filter(char::is_ascii_hexdigit)
            .rev()
            .take(12)
            .collect();
        self.setup.private_root.join(short)
    }

    /// Reset of a WHPX guest: its QEMU ended (`-action reboot=shutdown`).
    /// The same run starts again with new QEMU (and swtpm) processes on the
    /// same disk, UEFI variables and TPM state, as a power cycle would; the
    /// network is attached again with the endpoints last applied and the
    /// Tools of the run stay. The core sees no exit: the VM
    /// stays running in the same run. At most [`COLD_REBOOTS`] in
    /// [`COLD_REBOOT_WINDOW`].
    fn cold_reboot(&mut self, vm_id: VmId) -> Result<(), String> {
        let mut r = self
            .relaunch
            .remove(&vm_id)
            .ok_or("not a cold-reboot profile")?;
        let now = Instant::now();
        r.recent
            .retain(|t| now.duration_since(*t) < COLD_REBOOT_WINDOW);
        if r.recent.len() >= COLD_REBOOTS {
            return Err(format!(
                "{} reboots within {:?}",
                r.recent.len(),
                COLD_REBOOT_WINDOW
            ));
        }
        r.recent.push(now);
        // The stopped network stays until the new one replaces it: what it
        // refused carries over, and a failed reboot still reports it.
        let applied = self.nets.get_mut(&vm_id).and_then(|n| {
            let records = n.stop(vm_id);
            self.net_records.extend(records);
            n.applied.clone()
        });
        if let Some(task) = self.boot_keys.remove(&vm_id) {
            task.abort();
        }
        self.last_shots.remove(&vm_id);
        let run_id = r.spec.run_id;
        let old = self.runs.remove(&vm_id).ok_or("no run")?;
        // Still referenced: put back, the run ends through the ordinary
        // release (which reports the case).
        let old = Arc::try_unwrap(old).map_err(|old| {
            self.runs.insert(vm_id, old);
            "run still referenced".to_owned()
        })?;
        // From here on a failure leaves no run: `drain_observations` reports
        // the exit of `run_id` and releases the rest (`release_ended`).
        match self.rt.block_on(old.close()) {
            Ok(c) if c.active_at_close > 0 => {
                return Err(format!(
                    "{} processes still active after the reset",
                    c.active_at_close
                ));
            }
            Ok(_) => {}
            Err(e) => return Err(format!("closing the run: {e}")),
        }
        // An Emergency Stop that marked the run while it was rebooting: no
        // new processes (it already reported the run terminated).
        if self.priority_killed(vm_id, run_id) {
            return Err("Emergency Stop during the cold reboot".to_owned());
        }
        let run = self
            .rt
            .block_on(QemuRun::start(
                &r.caps,
                &r.spec,
                &r.paths,
                self.setup.run_config.clone(),
            ))
            .map_err(|e| format!("starting again: {e}"))?;
        // The new processes are registered for the Emergency Stop under the
        // registry lock, after checking that no Emergency Stop marked the
        // run meanwhile: the priority path marks its runs under the same
        // lock (`emergency_stop_all`), so it either sees the new handle or
        // has marked the run before this check.
        {
            let mut registry = lock(&self.registry);
            if self.priority_killed(vm_id, run_id) {
                drop(registry);
                let timeout = self.setup.emergency_timeout;
                if let Err(e) = self.rt.block_on(run.emergency_stop(timeout)) {
                    crate::diag!("lightvm-service: terminating the rebooted run: {e}");
                }
                if let Err(e) = self.rt.block_on(run.close()) {
                    crate::diag!("lightvm-service: closing the rebooted run: {e}");
                }
                return Err("Emergency Stop during the cold reboot".to_owned());
            }
            registry.insert(
                vm_id,
                (
                    run_id,
                    run.emergency_stop_handle(),
                    self.tools
                        .get(&vm_id)
                        .map(crate::tools::ToolsRun::stop_handle),
                ),
            );
        }
        if let Some(t) = self.tools.get_mut(&vm_id) {
            t.guest_restarted();
        }
        let tools = self.tools.get(&vm_id);
        let (net, records) = super::network::setup(&r.vm, r.spec.run_id, run.net_socket(), tools);
        self.net_records.extend(records);
        let before = self.nets.remove(&vm_id);
        if let Some(mut n) = net {
            if let Some(a) = &applied {
                n.set_allowed(a);
            }
            if let Some(b) = before {
                n.refused_before = b.refused_before;
            }
            self.nets.insert(vm_id, n);
        }
        self.runs.insert(vm_id, Arc::new(run));
        crate::diag!(
            "lightvm-service: guest reset: run {} started again from cold ({} in {:?})",
            r.spec.run_id,
            r.recent.len(),
            COLD_REBOOT_WINDOW
        );
        self.relaunch.insert(vm_id, r);
        Ok(())
    }

    /// Run already exited (also through the final termination of the stop
    /// escalation, recorded as an Emergency Stop by the backend): it can be
    /// released without waiting any further.
    fn exited(&self, vm_id: VmId) -> bool {
        self.runs
            .get(&vm_id)
            .is_some_and(|r| matches!(r.state(), ProcessState::Exited { .. }))
    }

    /// Primary disk of the VM (`vms/<vm_id>/primary.qcow2`, `vm-storage`
    /// layout): created with `qemu-img` on first start with the size of
    /// `disk_gib`, then reused. Creation does not go through the catalog
    /// journal yet (F3): a pre-existing file is used as is.
    fn primary_disk(&self, vm: &VmRecord) -> Result<ManagedPath, PublicError> {
        let path = managed_abs(
            &self.setup.catalog_root,
            CatalogLayout::primary_disk(&vm.id).as_str(),
        );
        let disk = ManagedPath::verify(&path).map_err(|e| public(&e))?;
        let size_mib = vm
            .config
            .disk_gib
            .checked_mul(1024)
            .ok_or_else(|| PublicError::resource_limit("disk out of range"))?;
        if std::fs::symlink_metadata(&path).is_ok() {
            self.grow(vm, &disk)?;
            return Ok(disk);
        }
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| io_public("VM directory", &e))?;
        }
        prepare::create_disk(
            &self.caps.qemu_img,
            &disk,
            DiskFormat::Qcow2,
            size_mib,
            prepare::QEMU_IMG_TIMEOUT,
        )
        .map_err(|e| public(&e))?;
        Ok(disk)
    }

    /// Existing disk (standalone or overlay): brought to the configured size
    /// if it was increased in the VM settings (never shrunk).
    fn grow(&self, vm: &VmRecord, disk: &ManagedPath) -> Result<(), PublicError> {
        let size_mib = vm
            .config
            .disk_gib
            .checked_mul(1024)
            .ok_or_else(|| PublicError::resource_limit("disk out of range"))?;
        if prepare::grow_disk(
            &self.caps.qemu_img,
            disk,
            DiskFormat::Qcow2,
            size_mib,
            prepare::QEMU_IMG_TIMEOUT,
        )
        .map_err(|e| public(&e))?
        {
            crate::diag!(
                "lightvm-service: VM disk grown to {} GiB",
                vm.config.disk_gib
            );
        }
        Ok(())
    }

    /// Firmware files of a run for `kind`: OVMF code (UEFI), the AArch64
    /// code verified by the probe (ADR-0028) or the SeaBIOS image verified
    /// by the probe (SeaBIOS).
    fn firmware_files(
        &self,
        caps: &HostCapabilities,
        kind: FirmwareKind,
    ) -> Result<(Option<ManagedPath>, Option<ManagedPath>), PublicError> {
        match kind {
            FirmwareKind::Uefi => {
                let fw = caps.firmware.as_ref().ok_or_else(|| {
                    PublicError::unsupported(
                        "UEFI firmware (edk2-x86_64-code.fd) not found in the QEMU distribution: reinstall the approved QEMU build",
                    )
                })?;
                let code = ManagedPath::verify(fw.code.clone()).map_err(|e| public(&e))?;
                Ok((Some(code), None))
            }
            FirmwareKind::SeaBios => {
                let path = verified_seabios(caps)?;
                Ok((None, Some(path)))
            }
            FirmwareKind::UefiAarch64 => {
                let fw = verified_aarch64_firmware(caps)?;
                let code = ManagedPath::verify(fw.code.path.clone()).map_err(|e| public(&e))?;
                Ok((Some(code), None))
            }
        }
    }

    /// Template of the per-VM UEFI variables of `profile`: OVMF's for the
    /// x86 UEFI profiles, the Secure Boot template with the Windows db for
    /// Windows 11 ARM64 (ADR-0028).
    fn vars_template(
        &self,
        caps: &HostCapabilities,
        profile: &DeviceProfile,
    ) -> Result<Option<PathBuf>, PublicError> {
        Ok(match profile.firmware() {
            FirmwareKind::Uefi => caps.firmware.as_ref().map(|f| f.vars_template.clone()),
            FirmwareKind::UefiAarch64 => {
                Some(verified_aarch64_firmware(caps)?.vars_windows.path.clone())
            }
            FirmwareKind::SeaBios => None,
        })
    }

    /// swtpm and the VM's TPM state directory (`vms/<vm_id>/tpm`, created
    /// with mode 0700) for a TPM profile; `(None, None)` otherwise.
    fn tpm_files(
        &self,
        caps: &HostCapabilities,
        vm: &VmRecord,
        profile: &DeviceProfile,
        current: Option<&StartDisks>,
    ) -> Result<(Option<ManagedPath>, Option<ManagedPath>), PublicError> {
        if !profile.needs_tpm() {
            return Ok((None, None));
        }
        let swtpm = verified_swtpm(caps)?;
        let swtpm = ManagedPath::verify(swtpm.path.clone()).map_err(|e| public(&e))?;
        let dir = if let Some(current) = current {
            current
                .tpm_dir
                .clone()
                .ok_or_else(|| PublicError::state_conflict("restored VM has no TPM state"))?
        } else {
            managed_abs(
                &self.setup.catalog_root,
                CatalogLayout::tpm_state_dir(&vm.id).as_str(),
            )
        };
        let dir = ManagedPath::verify(dir).map_err(|e| public(&e))?;
        prepare::restrict_to_current_user(&dir).map_err(|e| public(&e))?;
        Ok((Some(swtpm), Some(dir)))
    }

    fn prepare(
        &self,
        caps: &HostCapabilities,
        vm: &VmRecord,
        run_id: RunId,
        media: &[VerifiedMedia],
        current: Option<&StartDisks>,
        profile: &DeviceProfile,
    ) -> Result<RunPaths, PublicError> {
        let uefi = profile.firmware().has_vars();
        let (firmware_code, seabios) = self.firmware_files(caps, profile.firmware())?;
        let run_dir = self
            .setup
            .catalog_root
            .join("runs")
            .join(run_id.to_string());
        let private_dir = self.private_dir_for(run_id);
        let run_dir_m = ManagedPath::verify(run_dir.clone()).map_err(|e| public(&e))?;
        let private_m = ManagedPath::verify(private_dir.clone()).map_err(|e| public(&e))?;
        // Run directory plus private directory with the user-only ACL
        // (Windows) or mode 0700 (Unix).
        prepare::prepare_run_dirs(&run_dir_m, &private_m).map_err(|e| public(&e))?;
        let (swtpm, tpm_state) = self.tpm_files(caps, vm, profile, current)?;
        let mut media_paths = BTreeMap::new();
        for m in media {
            // The file the start guard holds open and verified: the managed
            // copy, or the user's file used in place (ADR-0029), whose
            // path was checked for QEMU's option syntax at import and is
            // checked again here.
            let p = match &m.entry().location {
                lightvm_proto::MediaLocation::Managed(rel) => {
                    managed_abs(&self.setup.catalog_root, rel.as_str())
                }
                lightvm_proto::MediaLocation::Referenced(p) => p.clone(),
            };
            media_paths.insert(
                m.record().id,
                ManagedPath::verify(p).map_err(|e| public(&e))?,
            );
        }
        if let Some(d) = current {
            // F3: current state = overlay of a baseline, files verified and
            // guarded by the catalog; the standalone disk is not touched.
            // UEFI needs the state's variables; SeaBIOS has none (ADR-0027).
            let vars = match (uefi, d.vars.clone()) {
                (true, Some(v)) => Some(ManagedPath::verify(v).map_err(|e| public(&e))?),
                (true, None) => {
                    return Err(PublicError::state_conflict(
                        "current state without UEFI variables",
                    ));
                }
                (false, Some(_)) => {
                    return Err(PublicError::state_conflict(
                        "current state with UEFI variables for a legacy BIOS VM",
                    ));
                }
                (false, None) => None,
            };
            let disk = ManagedPath::verify(d.overlay.clone()).map_err(|e| public(&e))?;
            self.grow(vm, &disk)?;
            let mut readonly = vec![ManagedPath::verify(d.base.clone()).map_err(|e| public(&e))?];
            if let Some(bv) = &d.base_vars {
                readonly.push(ManagedPath::verify(bv.clone()).map_err(|e| public(&e))?);
            }
            return Ok(RunPaths {
                tools_iso: None,
                run_id,
                qemu_system: caps.qemu_system.clone(),
                firmware_code,
                firmware_vars: vars,
                seabios,
                swtpm,
                tpm_state,
                disk,
                backing: Some(readonly[0].clone()),
                readonly,
                run_dir: ManagedPath::verify(run_dir).map_err(|e| public(&e))?,
                private_dir: ManagedPath::verify(private_dir).map_err(|e| public(&e))?,
                media: media_paths,
            });
        }
        // Firmware state of a UEFI VM: created from the template on the
        // first start, then reused (boot entries written by an installer
        // persist). SeaBIOS keeps no state: nothing is created.
        let firmware_vars = match (uefi, self.vars_template(caps, profile)?) {
            (true, Some(template)) => {
                let vars = managed_abs(
                    &self.setup.catalog_root,
                    CatalogLayout::primary_vars(&vm.id).as_str(),
                );
                if ensure_vm_vars(&template, &vars)
                    .map_err(|e| io_public("UEFI variables of the VM", &e))?
                {
                    crate::diag!(
                        "lightvm-service: UEFI variables of the VM created from the template"
                    );
                }
                Some(ManagedPath::verify(vars).map_err(|e| public(&e))?)
            }
            // `firmware_files` already refused a UEFI VM without firmware.
            _ => None,
        };
        let disk = self.primary_disk(vm)?;
        Ok(RunPaths {
            tools_iso: None,
            run_id,
            qemu_system: caps.qemu_system.clone(),
            firmware_code,
            firmware_vars,
            seabios,
            swtpm,
            tpm_state,
            disk,
            backing: None,
            readonly: Vec::new(),
            run_dir: ManagedPath::verify(run_dir).map_err(|e| public(&e))?,
            private_dir: ManagedPath::verify(private_dir).map_err(|e| public(&e))?,
            media: media_paths,
        })
    }
}

impl VmBackend for QemuVmBackend {
    fn start(
        &mut self,
        vm: &VmRecord,
        run_id: RunId,
        media: &[VerifiedMedia],
    ) -> Result<(), PublicError> {
        let r = self.start_run(vm, run_id, media);
        if let Err(e) = &r {
            // The operation keeps only the public message: the reason of a
            // refused start also goes to the local log.
            crate::diag!(
                "lightvm-service: start of VM {} refused: {}: {}",
                vm.config.name,
                e.code.as_str(),
                e.message
            );
        }
        r
    }

    fn shutdown(&mut self, vm_id: VmId, run_id: RunId) -> Result<(), PublicError> {
        let policy = lock(&self.stop_override).unwrap_or(self.setup.stop_policy);
        let r = {
            let run = self.run(vm_id, run_id)?;
            self.rt.block_on(run.shutdown(policy))
        };
        match r {
            Ok(_) => {
                self.release(vm_id);
                Ok(())
            }
            // The process exited even though the escalation ran out of time:
            // the stop is complete anyway.
            Err(_) if self.exited(vm_id) => {
                self.release(vm_id);
                Ok(())
            }
            Err(e) => Err(public(&e)),
        }
    }

    fn force_stop(&mut self, vm_id: VmId, run_id: RunId) -> Result<(), PublicError> {
        if !self.runs.contains_key(&vm_id) {
            // No owned process: nothing to terminate.
            return Ok(());
        }
        let timeout = self.setup.emergency_timeout;
        let r = {
            let run = self.run(vm_id, run_id)?;
            self.rt.block_on(run.emergency_stop(timeout))
        };
        match r {
            Ok(_) => {
                self.release(vm_id);
                Ok(())
            }
            Err(e) => Err(public(&e)),
        }
    }

    /// `system_reset`; a guest stopped on a vCPU error is resumed (`cont`)
    /// after the reset and its halt cleared (`QemuRun::reset`).
    fn reset(&mut self, vm_id: VmId, run_id: RunId) -> Result<(), PublicError> {
        let run = self.run(vm_id, run_id)?;
        let halted = run.vcpu_halt();
        self.rt.block_on(run.reset()).map_err(|e| public(&e))?;
        if let Some(h) = halted {
            crate::diag!(
                "lightvm-service: guest stopped on a vCPU error ({:?}) reset by the user and resumed",
                h.reason
            );
        }
        Ok(())
    }

    /// `screendump` in the private directory; the metadata (geometry, hash,
    /// size) goes to the core, the PNG stays here until the engine takes it
    /// for an agent session ([`BackendPort::take_screenshot`], F4; the
    /// console uses RFB).
    fn screenshot(
        &mut self,
        vm_id: VmId,
        run_id: RunId,
        max_bytes: u64,
    ) -> Result<Screenshot, PublicError> {
        let run = self.run(vm_id, run_id)?;
        let shot = self
            .rt
            .block_on(run.screenshot_limited(max_bytes))
            .map_err(|e| public(&e))?;
        let meta = shot.metadata(vm_id);
        self.last_shots.insert(vm_id, shot);
        Ok(meta)
    }

    /// `input-send-event`. A batch without pointer movements does not depend
    /// on the geometry: it is sent with the run's current one, so a keyboard
    /// batch is never refused for a resolution change.
    fn send_input(
        &mut self,
        vm_id: VmId,
        run_id: RunId,
        geometry: DisplayGeometry,
        events: &[InputEvent],
    ) -> Result<(), PublicError> {
        let run = self.run(vm_id, run_id)?;
        if run.vcpu_halt().is_some() {
            return Err(halted_error());
        }
        let pointer = events
            .iter()
            .any(|e| matches!(e, InputEvent::PointerMove(_)));
        let g = if pointer {
            geometry
        } else {
            run.current_geometry().unwrap_or(geometry)
        };
        self.rt
            .block_on(run.send_input(run_id, g, events))
            .map_err(|e| public(&e))
    }
}

/// Persistent UEFI variables of a VM (`vms/<vm_id>/firmware/primary.vars.fd`,
/// `vm-storage` layout): if missing, copied from the firmware template into
/// a temporary file next to it, synced and published with a hard link that
/// never replaces an existing file; if present (regular file, not a link) it
/// is reused as is. Returns `true` if it was created. Like the primary disk
/// it is made by the backend, not through the catalog journal (F3); it is
/// protected during the run by the storage guard (`firmware_vars` is in the
/// no-delete set of `QemuRun::start`), counted in `disk_used_bytes` and
/// deleted with the VM (`vms/<vm_id>/`).
pub fn ensure_vm_vars(template: &Path, dest: &Path) -> std::io::Result<bool> {
    match std::fs::symlink_metadata(dest) {
        Ok(m) if m.is_file() && !crate::adapters::catalog::is_link(&m) => return Ok(false),
        Ok(_) => {
            return Err(std::io::Error::other(
                "UEFI variables of the VM: not a regular file",
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = dest.with_extension("fd.part");
    let _ = std::fs::remove_file(&tmp);
    let result = (|| {
        std::fs::copy(template, &tmp)?;
        std::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)?
            .sync_all()?;
        std::fs::hard_link(&tmp, dest)
    })();
    let _ = std::fs::remove_file(&tmp);
    result.map(|()| true)
}

/// Refusal of input to a guest stopped on a vCPU error: QEMU would refuse it
/// with `VM not running` (an infrastructure error); this says why.
fn halted_error() -> PublicError {
    PublicError::state_conflict(
        "the VM stopped on an unrecoverable virtual CPU error: reset it, or stop it and start it again",
    )
    .with_detail("reason", "vcpu_halted")
}

/// Audit entry and service log line of a decision of the vCPU fault watcher.
fn auto_reset_record(vm_id: VmId, run_id: RunId, ev: &VcpuFaultEvent) -> AutoReset {
    let (outcome, error) = match ev {
        VcpuFaultEvent::AutoReset {
            reason,
            resets_in_window,
        } => {
            crate::diag!(
                "lightvm-service: guest stopped on a vCPU error ({reason:?}, QEMU `internal-error`): reset and resumed automatically (automatic reset {resets_in_window} within the rate-limit window)"
            );
            (AuditOutcome::Succeeded, None)
        }
        VcpuFaultEvent::AutoResetFailed { reason, error } => {
            crate::diag!(
                "lightvm-service: guest stopped on a vCPU error ({reason:?}): automatic reset failed ({error}); left stopped"
            );
            (AuditOutcome::Failed, Some(ErrorCode::InfrastructureError))
        }
        VcpuFaultEvent::Halted(h) => {
            crate::diag!(
                "lightvm-service: guest stopped on a vCPU error ({:?}) after {} automatic resets: left stopped for the user (reset, or stop and start)",
                h.reason,
                h.automatic_resets
            );
            (AuditOutcome::Denied, Some(ErrorCode::ResourceLimit))
        }
    };
    AutoReset {
        vm_id,
        run_id,
        outcome,
        error,
    }
}

/// Removes the private directory of a run (sockets already closed).
fn remove_private_dir(dir: &Path) {
    if let Err(e) = std::fs::remove_dir_all(dir)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        crate::diag!(
            "lightvm-service: private directory not removed ({}): {e}",
            dir.display()
        );
    }
}

impl BackendPort for QemuVmBackend {
    fn take_tools_records(&mut self) -> Vec<crate::engine::ToolsRecord> {
        let mut records = std::mem::take(&mut self.tools_records);
        for (vm, tools) in &self.tools {
            if let Some(run) = self.runs.get(vm) {
                records.extend(
                    tools
                        .records()
                        .into_iter()
                        .map(|r| crate::engine::ToolsRecord::file(*vm, run.run_id(), r)),
                );
            }
        }
        records
    }

    fn suspend_tools(&mut self, vm: VmId) {
        if let Some(t) = self.tools.get(&vm) {
            t.stop_handle().suspend();
        }
    }
    fn set_tools_policy(&mut self, vm: VmId, run: RunId, policy: crate::tools::Policy) {
        if self.runs.get(&vm).is_some_and(|r| r.run_id() == run)
            && let Some(t) = self.tools.get_mut(&vm)
        {
            t.apply(policy);
        }
    }
    fn tools_call(
        &mut self,
        vm: VmId,
        run: RunId,
        command: lightvm_tools::control::Command,
    ) -> Result<lightvm_tools::control::Reply, PublicError> {
        self.run(vm, run)?;
        self.tools
            .get(&vm)
            .ok_or_else(|| PublicError::unsupported("Tools are disabled for this VM"))?
            .control
            .call(command)
            .map_err(crate::tool_transfers::channel_error)
    }
    fn tools_generation(&self, vm: VmId, run: RunId) -> Option<u64> {
        self.run(vm, run).ok()?;
        self.tools.get(&vm).map(|t| t.control.generation())
    }
    fn tools_clock(&self, vm: VmId, run: RunId) -> Option<lightvm_proto::ToolsClockStatus> {
        self.run(vm, run).ok()?;
        self.tools.get(&vm)?.control.clock_status()
    }
    fn tools_reset(&mut self, vm: VmId, run: RunId) -> Result<(), PublicError> {
        self.run(vm, run)?;
        self.tools
            .get(&vm)
            .ok_or_else(|| PublicError::unsupported("Tools are disabled for this VM"))?
            .reset();
        Ok(())
    }
    fn image_tool(&self) -> Option<Arc<dyn ImageTool>> {
        Some(self.image_tool.clone())
    }

    fn set_start_disks(&mut self, vm_id: VmId, run_id: RunId, disks: StartDisks) {
        self.start_disks.insert(vm_id, (run_id, disks));
    }

    fn set_start_media(&mut self, vm_id: VmId, run_id: RunId, guards: Vec<Box<dyn GuardedMedia>>) {
        self.start_media.insert(vm_id, (run_id, guards));
    }

    fn discard_start_guards(&mut self, vm_id: VmId, run_id: RunId) {
        // `start` takes them first thing: left here only if it never ran.
        if self
            .start_disks
            .get(&vm_id)
            .is_some_and(|(r, _)| *r == run_id)
        {
            self.start_disks.remove(&vm_id);
        }
        if self
            .start_media
            .get(&vm_id)
            .is_some_and(|(r, _)| *r == run_id)
        {
            self.start_media.remove(&vm_id);
        }
    }

    fn take_exits(&mut self) -> Vec<(VmId, RunId, bool)> {
        std::mem::take(&mut self.exits)
    }

    fn vcpu_halt(&self, vm_id: VmId, run_id: RunId) -> Option<VcpuHalt> {
        self.run(vm_id, run_id).ok()?.vcpu_halt()
    }

    fn take_auto_resets(&mut self) -> Vec<AutoReset> {
        self.runs
            .iter()
            .flat_map(|(vm_id, run)| {
                let run_id = run.run_id();
                run.take_vcpu_fault_events()
                    .into_iter()
                    .map(move |ev| auto_reset_record(*vm_id, run_id, &ev))
            })
            .collect()
    }

    fn set_network_allowed(
        &mut self,
        vm_id: VmId,
        run_id: RunId,
        allowed: &BTreeSet<String>,
    ) -> bool {
        match self.nets.get_mut(&vm_id) {
            Some(n) if n.run_id == run_id => n.set_allowed(allowed),
            _ => false,
        }
    }

    fn take_network_records(&mut self) -> Vec<crate::engine::NetworkRecord> {
        let mut out = std::mem::take(&mut self.net_records);
        for (vm_id, n) in &self.nets {
            out.extend(n.take(*vm_id));
        }
        out
    }

    fn network_refused(
        &self,
        vm_id: VmId,
        run_id: RunId,
    ) -> Option<lightvm_proto::NetworkRefusedSummary> {
        self.nets
            .get(&vm_id)
            .filter(|n| n.run_id == run_id)
            .and_then(super::network::NetRun::refused)
    }

    fn display_socket(&self, vm_id: VmId, run_id: RunId) -> Option<PathBuf> {
        self.run(vm_id, run_id)
            .ok()
            .and_then(|r| r.display_socket())
            .map(Path::to_path_buf)
    }

    /// `system_powerdown` and escalation (`quit`, termination) on the
    /// backend runtime: the supervisor thread is not held for the ACPI wait.
    fn begin_shutdown(&mut self, vm_id: VmId, run_id: RunId) -> Option<Result<(), PublicError>> {
        let run = match self.run(vm_id, run_id) {
            Ok(r) => r.clone(),
            Err(e) => return Some(Err(e)),
        };
        if self.stops.contains_key(&vm_id) {
            return Some(Err(PublicError::state_conflict("stop already in progress")));
        }
        let policy = lock(&self.stop_override).unwrap_or(self.setup.stop_policy);
        let task = self.rt.spawn(async move { run.shutdown(policy).await });
        self.stops.insert(vm_id, (run_id, task));
        Some(Ok(()))
    }

    fn finished_shutdowns(&mut self) -> Vec<(VmId, RunId, Result<(), PublicError>)> {
        let done: Vec<VmId> = self
            .stops
            .iter()
            .filter(|(_, (_, t))| t.is_finished())
            .map(|(vm, _)| *vm)
            .collect();
        let mut out = Vec::new();
        for vm_id in done {
            let Some((run_id, task)) = self.stops.remove(&vm_id) else {
                continue;
            };
            let joined = self.rt.block_on(task);
            let stop_ok = matches!(joined, Ok(Ok(_)));
            match finished_stop_route(
                self.priority_killed(vm_id, run_id),
                stop_ok,
                self.exited(vm_id),
            ) {
                FinishedStop::LeaveToEmergency => {
                    crate::diag!("lightvm-service: graceful stop overtaken by the Emergency Stop");
                    continue;
                }
                FinishedStop::Released | FinishedStop::AwaitingExit => {}
            }
            let r = match joined {
                Ok(Ok(report)) => {
                    crate::diag!(
                        "lightvm-service: graceful stop: phase {:?}, cause {:?}, {:?}",
                        report.phase,
                        report.cause,
                        report.elapsed
                    );
                    Ok(())
                }
                // The process exited even though the escalation ran out of
                // time: the stop is complete anyway.
                Ok(Err(_)) if self.exited(vm_id) => Ok(()),
                Ok(Err(e)) => Err(public(&e)),
                Err(e) => Err(io_public(
                    "stop task",
                    &std::io::Error::other(e.to_string()),
                )),
            };
            if r.is_ok() {
                self.release(vm_id);
            } else {
                crate::diag!(
                    "lightvm-service: graceful stop without observed exit: run awaiting exit"
                );
            }
            out.push((vm_id, run_id, r));
        }
        out
    }

    fn refresh_geometry(&mut self, vm_id: VmId, run_id: RunId) -> Option<DisplayGeometry> {
        let run = self.run(vm_id, run_id).ok()?;
        match self.rt.block_on(run.refresh_geometry()) {
            Ok(g) => Some(g),
            Err(e) => {
                crate::diag!("lightvm-service: display geometry not read: {e}");
                None
            }
        }
    }

    fn qemu_log(&mut self, vm_id: VmId, run_id: RunId) -> Option<String> {
        use std::io::{Read as _, Seek as _, SeekFrom};
        let run = self.run(vm_id, run_id).ok()?;
        let mut f = std::fs::File::open(run.command().stderr.as_path()).ok()?;
        let len = f.metadata().ok()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(16 * 1024)))
            .ok()?;
        let mut buf = Vec::new();
        f.take(16 * 1024).read_to_end(&mut buf).ok()?;
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    fn snapshot_disk(&mut self, vm_id: VmId, run_id: RunId, tag: &str) -> Result<(), PublicError> {
        let run = self.run(vm_id, run_id)?.clone();
        if let Some(tools) = self.tools.get(&vm_id) {
            tools.flush_before_snapshot()?;
        }
        self.rt
            .block_on(run.snapshot_disk(tag))
            .map_err(|e| public(&e))
    }

    fn delete_disk_snapshot(
        &mut self,
        vm_id: VmId,
        run_id: RunId,
        tag: &str,
    ) -> Result<(), PublicError> {
        let run = self.run(vm_id, run_id)?.clone();
        self.rt
            .block_on(run.delete_disk_snapshot(tag))
            .map_err(|e| public(&e))
    }

    fn snapshot_thumbnail(&mut self, vm_id: VmId, run_id: RunId) -> Option<Vec<u8>> {
        let run = self.run(vm_id, run_id).ok()?.clone();
        self.rt
            .block_on(run.thumbnail(160, 100, lightvm_proto::ipc::MAX_SNAPSHOT_THUMBNAIL_BYTES))
            .ok()
            .flatten()
    }

    fn take_screenshot(&mut self, vm_id: VmId, run_id: RunId) -> Option<(Screenshot, Vec<u8>)> {
        let shot = self.last_shots.remove(&vm_id)?;
        (shot.run_id == run_id).then(|| (shot.metadata(vm_id), shot.png))
    }

    fn release_input(&mut self, vm_id: VmId, run_id: RunId) {
        if let Ok(run) = self.run(vm_id, run_id)
            && let Err(e) = self.rt.block_on(run.release_all_input(run_id))
        {
            crate::diag!("lightvm-service: input release: {e}");
        }
    }

    fn drain_observations(&mut self) -> Vec<(VmId, BackendObservation)> {
        let exited: Vec<VmId> = self
            .runs
            .iter()
            .filter(|(vm, r)| {
                // A run with a graceful stop in progress is reported by
                // `finished_shutdowns`; one terminated by the priority path
                // is confirmed by the core with `force_stop` after it. Every
                // other exit is reported, also a run awaiting exit after a
                // stop whose escalation timed out.
                exit_to_report(
                    &r.state(),
                    self.stops.contains_key(vm),
                    self.priority_killed(**vm, r.run_id()),
                )
            })
            .map(|(id, _)| *id)
            .collect();
        let mut out = Vec::new();
        for vm_id in exited {
            let reboot = self.runs.get(&vm_id).is_some_and(|r| {
                matches!(
                    r.state(),
                    ProcessState::Exited {
                        cause: ExitCause::Reboot,
                        ..
                    }
                )
            });
            if reboot {
                // Taken before the reboot closes the old processes: if it
                // fails after that, the core still gets the end of the run.
                let ended = self.runs.get(&vm_id).map(|r| (r.run_id(), r.observation()));
                match self.cold_reboot(vm_id) {
                    Ok(()) => continue,
                    Err(e) => crate::diag!("lightvm-service: cold reboot not done, run ends: {e}"),
                }
                if !self.runs.contains_key(&vm_id) {
                    if let Some((run_id, obs)) = ended {
                        // An Emergency Stop during the reboot: its end is
                        // the core's `after_emergency_stop` (`force_stop`
                        // then finds no run), as for any priority kill.
                        if !self.priority_killed(vm_id, run_id) {
                            out.push((vm_id, obs));
                        }
                        // A reset is never a clean end (F3).
                        self.release_ended(vm_id, Some((run_id, false)));
                    }
                    continue;
                }
            }
            if let Some(run) = self.runs.get(&vm_id) {
                if let Ok(r) = run.limit_report()
                    && r.memory_limit_reached()
                {
                    crate::diag!(
                        "lightvm-service: QEMU terminated at the VM memory limit (peak {} MiB, limit {} MiB)",
                        r.peak_job_memory_bytes >> 20,
                        r.job_memory_bytes.unwrap_or(0) >> 20
                    );
                }
                out.push((vm_id, run.observation()));
            }
            self.release(vm_id);
        }
        out
    }
}

/// Service host with the QEMU backend.
#[derive(Debug)]
pub struct QemuHost {
    version: String,
    accelerator: Option<String>,
    /// Why the accelerator probe failed (public text).
    accelerator_problem: Option<String>,
    registry: Registry,
    priority_killed: PriorityKilled,
    emergency_timeout: Duration,
    stop_override: StopOverride,
}

#[derive(Debug)]
struct QemuEmergency {
    registry: Registry,
    priority_killed: PriorityKilled,
    timeout: Duration,
}

impl EmergencyStop for QemuEmergency {
    fn suspend_tools(&self, vm_id: Option<VmId>) {
        let stops: Vec<_> = lock(&self.registry)
            .iter()
            .filter(|(vm, _)| vm_id.is_none_or(|id| id == **vm))
            .filter_map(|(_, (_, _, t))| t.clone())
            .collect();
        for t in stops {
            t.suspend();
        }
    }
    fn emergency_stop_all(&self) -> EmergencyOutcome {
        self.suspend_tools(None);
        // Copy of the handlers: the registry does not stay locked during the wait.
        let handles: Vec<(VmId, RunId, qemu_backend::EmergencyStop)> = {
            let registry = lock(&self.registry);
            let handles: Vec<_> = registry
                .iter()
                .map(|(vm, (run, h, _))| (*vm, *run, h.clone()))
                .collect();
            // Marked before terminating: the exits that follow belong to the
            // Emergency Stop, never to a graceful stop or an ordinary exit.
            // Marked under the registry lock: a cold reboot registering new
            // processes for one of these runs sees the mark
            // (`QemuVmBackend::cold_reboot`).
            lock(&self.priority_killed).extend(handles.iter().map(|(vm, run, _)| (*vm, *run)));
            handles
        };
        let mut out = EmergencyOutcome {
            processes_terminated: 0,
            completed: true,
        };
        for (_, _, h) in handles {
            match h.trigger_and_wait(self.timeout) {
                Ok(_) => out.processes_terminated += 1,
                Err(e) => {
                    crate::diag!("lightvm-service: Emergency Stop: {e}");
                    out.completed = false;
                }
            }
        }
        out
    }
}

impl Backend for QemuHost {
    fn name(&self) -> String {
        format!("qemu {}", self.version)
    }
    fn accelerator(&self) -> Option<String> {
        self.accelerator.clone()
    }
    fn accelerator_problem(&self) -> Option<String> {
        self.accelerator_problem.clone()
    }
    fn emergency_handle(&self) -> Arc<dyn EmergencyStop> {
        Arc::new(QemuEmergency {
            registry: self.registry.clone(),
            priority_killed: self.priority_killed.clone(),
            timeout: self.emergency_timeout,
        })
    }
    fn stop_agent_sessions(&mut self, _reason: StopReason) {
        // No agent sessions in F1: non-UI connections and credentials are
        // already revoked by the service; the core sessions arrive with F4.
    }
    fn prepare_shutdown(&mut self) {
        // ACPI 15 s â†’ `quit` 5 s â†’ termination 5 s per VM: within the 30 s per
        // VM of the service shutdown budget. A guest that powers off earlier
        // ends earlier; a `shutdown_vms` policy already set stays.
        let mut o = lock(&self.stop_override);
        if o.is_none() {
            *o = Some(ShutdownPolicy {
                powerdown_timeout: Duration::from_secs(15),
                quit_timeout: Duration::from_secs(5),
                kill_timeout: Duration::from_secs(5),
            });
        }
    }

    fn on_parent_lost(&mut self, policy: ParentLossPolicy) {
        if let ParentLossPolicy::ShutdownVms { powerdown_s } = policy {
            *lock(&self.stop_override) = Some(ShutdownPolicy {
                powerdown_timeout: Duration::from_secs(u64::from(powerdown_s)),
                quit_timeout: Duration::from_secs(5),
                kill_timeout: Duration::from_secs(10),
            });
        }
    }
    fn shutdown(&mut self) {
        // The engine has already stopped the VMs; only unconfirmed runs remain,
        // terminated through the priority path.
        let leftover = QemuEmergency {
            registry: self.registry.clone(),
            priority_killed: self.priority_killed.clone(),
            timeout: self.emergency_timeout,
        }
        .emergency_stop_all();
        if leftover.processes_terminated > 0 {
            crate::diag!(
                "lightvm-service: {} runs terminated at shutdown",
                leftover.processes_terminated
            );
        }
    }
}

/// VM backend without a configured QEMU: every start is rejected.
#[derive(Debug, Default)]
pub struct UnavailableBackend;

fn not_configured() -> PublicError {
    PublicError::unsupported("QEMU backend not configured in this service")
}

impl VmBackend for UnavailableBackend {
    fn start(&mut self, _: &VmRecord, _: RunId, _: &[VerifiedMedia]) -> Result<(), PublicError> {
        Err(not_configured())
    }
    fn shutdown(&mut self, _: VmId, _: RunId) -> Result<(), PublicError> {
        Err(not_configured())
    }
    fn force_stop(&mut self, _: VmId, _: RunId) -> Result<(), PublicError> {
        // No process can exist without a backend.
        Ok(())
    }
    fn reset(&mut self, _: VmId, _: RunId) -> Result<(), PublicError> {
        Err(not_configured())
    }
    fn screenshot(&mut self, _: VmId, _: RunId, _: u64) -> Result<Screenshot, PublicError> {
        Err(not_configured())
    }
    fn send_input(
        &mut self,
        _: VmId,
        _: RunId,
        _: DisplayGeometry,
        _: &[InputEvent],
    ) -> Result<(), PublicError> {
        Err(not_configured())
    }
}

impl BackendPort for UnavailableBackend {
    fn drain_observations(&mut self) -> Vec<(VmId, BackendObservation)> {
        Vec::new()
    }
    /// Nothing can start without QEMU: VMs of any guest can be created and
    /// edited (the start is refused anyway with `unsupported`).
    fn guest_support(&self) -> vm_core::resources::GuestSupport {
        vm_core::resources::any_guest
    }
}

/// Host without QEMU: no process to terminate.
#[derive(Debug, Default)]
pub struct UnavailableHost;

#[derive(Debug)]
struct NoProcesses;

impl EmergencyStop for NoProcesses {
    fn emergency_stop_all(&self) -> EmergencyOutcome {
        EmergencyOutcome {
            processes_terminated: 0,
            completed: true,
        }
    }
}

impl Backend for UnavailableHost {
    fn name(&self) -> String {
        "not configured".into()
    }
    fn accelerator(&self) -> Option<String> {
        None
    }
    fn emergency_handle(&self) -> Arc<dyn EmergencyStop> {
        Arc::new(NoProcesses)
    }
    fn stop_agent_sessions(&mut self, _reason: StopReason) {}
    fn on_parent_lost(&mut self, _policy: ParentLossPolicy) {}
    fn shutdown(&mut self) {}
}

/// Host capacity without QEMU: no approved accelerator, so `vm.start` is not
/// in the effective policy (`unsupported` error, no TCG fallback).
pub fn unavailable_capacity(free_storage_gib: u64) -> HostCapacity {
    HostCapacity {
        logical_cpus: std::thread::available_parallelism()
            .map(|n| u32::try_from(n.get()).unwrap_or(u32::MAX))
            .unwrap_or(1),
        total_memory_mib: total_memory_mib().unwrap_or(4096),
        reserved_memory_mib: 2048,
        free_storage_gib,
        reserved_storage_gib: 16,
        accelerator_available: false,
        screenshot_available: false,
        input_available: false,
        baseline_available: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fakes::sample_config;
    use lightvm_proto::VmLimits;
    use qemu_backend::MachineFamily;

    /// The QEMU distribution folder: flat (Windows build or a `bin/`
    /// folder) or a Unix prefix (`/opt/homebrew`), links resolved to the
    /// real files, swtpm taken from the same folder when present.
    #[cfg(unix)]
    #[test]
    fn qemu_distribution_layouts() {
        let d = crate::test_support::temp_dir("qemu-layout");
        assert!(resolve_qemu_layout(&d).is_err());
        // Homebrew-like prefix: bin/ links into a cellar.
        let cellar = d.join("Cellar").join("qemu").join("bin");
        std::fs::create_dir_all(&cellar).unwrap();
        std::fs::create_dir_all(d.join("bin")).unwrap();
        for n in [QEMU_SYSTEM, QEMU_IMG] {
            std::fs::write(cellar.join(n), b"x").unwrap();
            std::os::unix::fs::symlink(cellar.join(n), d.join("bin").join(n)).unwrap();
        }
        let real = |p: PathBuf| std::fs::canonicalize(p).unwrap();
        let l = resolve_qemu_layout(&d).unwrap();
        assert_eq!(l.qemu_system, real(cellar.join(QEMU_SYSTEM)));
        assert_eq!(l.qemu_img, real(cellar.join(QEMU_IMG)));
        assert_eq!(l.swtpm, None);
        std::fs::write(d.join("bin").join(SWTPM), b"t").unwrap();
        // The bin/ folder chosen directly: same files.
        let b = resolve_qemu_layout(&d.join("bin")).unwrap();
        assert_eq!((b.qemu_system, b.qemu_img), (l.qemu_system, l.qemu_img));
        assert_eq!(b.swtpm, Some(d.join("bin").join(SWTPM)));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Development approvals: well-formed entries extend the lists, any
    /// malformed line refuses the whole file.
    #[test]
    fn development_approvals_file() {
        let h = |c: char| c.to_string().repeat(64);
        let mut p = ProbeConfig::default();
        let before = p.approved_qemu_system_sha256.len();
        let text = format!(
            "# development\n\n{} firmware code\n{} swtpm\n{} qemu-system Homebrew\n{} qemu-img\n",
            h('a'),
            h('B'),
            h('c'),
            h('d')
        );
        assert_eq!(load_approvals(&mut p, &text).unwrap(), 4);
        assert!(p.approved_firmware_sha256.contains(&h('a')));
        assert!(p.approved_swtpm_sha256.contains(&h('b')));
        assert_eq!(p.approved_qemu_system_sha256.len(), before + 1);
        assert!(p.approved_qemu_img_sha256.contains(&h('d')));
        for bad in [
            format!("{} kernel", h('a')),
            "abc firmware".to_owned(),
            h('a'),
            format!("{}z firmware", &h('a')[1..]),
        ] {
            let mut q = ProbeConfig::default();
            let fw = q.approved_firmware_sha256.clone();
            assert!(
                load_approvals(&mut q, &format!("{} swtpm\n{bad}", h('e'))).is_err(),
                "{bad}"
            );
            assert_eq!(q.approved_firmware_sha256, fw, "nothing applied");
            assert!(
                !q.approved_swtpm_sha256.contains(&h('e')),
                "nothing applied"
            );
        }
    }

    /// F6: a start on an almost full catalog volume is refused with a
    /// clear `resource_limit` (injected free-space readings).
    #[test]
    fn start_needs_free_space_on_the_catalog_volume() {
        assert!(check_start_space(Some(START_FREE_MIN)).is_ok());
        assert!(check_start_space(Some(64 << 30)).is_ok());
        assert!(check_start_space(None).is_ok(), "unmeasurable: not refused");
        let e = check_start_space(Some(300 << 20)).unwrap_err();
        assert_eq!(e.code, ErrorCode::ResourceLimit);
        assert!(e.message.contains("free space"), "{}", e.message);
        let d = e.details.unwrap();
        assert_eq!(d.get("free_mib").map(String::as_str), Some("300"));
    }

    /// ADR-0027: the profile follows the declared guest and firmware; a
    /// combination the guest does not allow is refused before any file is
    /// prepared.
    #[test]
    fn hardware_profile_of_the_vm() {
        use lightvm_proto::{Firmware, GuestOs};
        let cfg = |os, fw| {
            let mut c = sample_config("p");
            c.guest_os = os;
            c.firmware = fw;
            c
        };
        for (os, fw, want) in [
            (
                GuestOs::UbuntuLtsX86_64,
                Firmware::Uefi,
                DeviceProfile::LINUX,
            ),
            (
                GuestOs::Windows10,
                Firmware::Uefi,
                DeviceProfile::WINDOWS_UEFI,
            ),
            (
                GuestOs::Windows81,
                Firmware::Bios,
                DeviceProfile::WINDOWS_BIOS,
            ),
            (
                GuestOs::Windows7,
                Firmware::Bios,
                DeviceProfile::WINDOWS_VISTA_7,
            ),
            (
                GuestOs::WindowsXp,
                Firmware::Bios,
                DeviceProfile::WINDOWS_XP,
            ),
            (
                GuestOs::Windows11Arm64,
                Firmware::Uefi,
                DeviceProfile::WINDOWS11_ARM64,
            ),
        ] {
            assert_eq!(profile_for(&cfg(os, fw)).unwrap(), want, "{os:?} {fw:?}");
        }
        assert_eq!(
            DeviceProfile::WINDOWS_XP.machine_family(),
            MachineFamily::I440fx
        );
        for (os, fw) in [
            (GuestOs::Windows7, Firmware::Uefi),
            (GuestOs::OtherLinuxX86_64, Firmware::Bios),
        ] {
            let e = profile_for(&cfg(os, fw)).unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidArgument);
        }
    }

    /// A SeaBIOS run has no UEFI code nor variables, a UEFI run no SeaBIOS
    /// image: the backend refuses the missing file instead of inventing one.
    #[test]
    fn run_paths_per_firmware() {
        let d = crate::test_support::temp_dir("run-paths");
        let p = |n: &str| ManagedPath::verify(d.join(n)).unwrap();
        let run_id = RunId::new_v7();
        let paths = |uefi: bool| RunPaths {
            tools_iso: None,
            run_id,
            qemu_system: p("qemu.exe"),
            firmware_code: uefi.then(|| p("code.fd")),
            firmware_vars: uefi.then(|| p("vars.fd")),
            seabios: (!uefi).then(|| p("bios-256k.bin")),
            swtpm: None,
            tpm_state: None,
            disk: p("disk.qcow2"),
            backing: None,
            readonly: Vec::new(),
            run_dir: p("run"),
            private_dir: p("private"),
            media: BTreeMap::new(),
        };
        let bios = paths(false);
        assert_eq!(bios.firmware_vars(&run_id).unwrap(), None);
        assert!(bios.firmware_code().is_err());
        assert_eq!(bios.seabios().unwrap(), p("bios-256k.bin"));
        let uefi = paths(true);
        assert_eq!(uefi.firmware_vars(&run_id).unwrap(), Some(p("vars.fd")));
        assert_eq!(uefi.firmware_code().unwrap(), p("code.fd"));
        assert!(uefi.seabios().is_err());
        assert!(uefi.firmware_vars(&RunId::new_v7()).is_err(), "other run");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn job_limits_from_vm_limits() {
        let mut c = sample_config("limits");
        c.vcpus = 2;
        c.memory_mib = 2048;
        // Defaults: no CPU cap, memory = RAM + 1024 MiB.
        let l = job_limits(&c, 32);
        assert_eq!(l.cpu_rate, None);
        assert_eq!(l.job_memory_bytes, Some(3072 << 20));
        // 50 % of 2 vCPUs on 32 logical processors = 1 core = 3.12 % of the machine.
        c.limits = VmLimits {
            cpu_max_percent: 50,
            memory_margin_mib: 512,
            storage_budget_gib: None,
        };
        let l = job_limits(&c, 32);
        assert_eq!(l.cpu_rate, Some(312));
        assert_eq!(l.job_memory_bytes, Some(2560 << 20));
        // Never below 1 nor above 100 % of the machine.
        c.vcpus = 1;
        c.limits.cpu_max_percent = 5;
        assert_eq!(job_limits(&c, 1024).cpu_rate, Some(1));
        c.vcpus = 64;
        c.limits.cpu_max_percent = 99;
        assert_eq!(job_limits(&c, 4).cpu_rate, Some(10_000));
    }

    #[test]
    fn vm_vars_are_created_once_and_then_reused() {
        let d = std::env::temp_dir().join(format!(
            "lightvm-vm-vars-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&d).unwrap();
        let template = d.join("template.fd");
        std::fs::write(&template, b"template").unwrap();
        let vars = d
            .join("vms")
            .join("x")
            .join("firmware")
            .join("primary.vars.fd");
        assert!(ensure_vm_vars(&template, &vars).unwrap());
        assert_eq!(std::fs::read(&vars).unwrap(), b"template");
        // The guest writes boot entries during the run.
        std::fs::write(&vars, b"written by the guest").unwrap();
        // Next start: reused, never overwritten by the template.
        assert!(!ensure_vm_vars(&template, &vars).unwrap());
        assert_eq!(std::fs::read(&vars).unwrap(), b"written by the guest");
        assert!(!vars.with_extension("fd.part").exists());
        // A directory in its place is refused.
        let bad = d.join("bad.fd");
        std::fs::create_dir_all(&bad).unwrap();
        assert!(ensure_vm_vars(&template, &bad).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stop_and_exit_routing() {
        use qemu_backend::ExitCause;
        // Emergency Stop during a pending graceful stop: left to the core's
        // Emergency Stop recording, whatever the stop task returned.
        for (ok, exited) in [(true, true), (false, true), (false, false)] {
            assert_eq!(
                finished_stop_route(true, ok, exited),
                FinishedStop::LeaveToEmergency
            );
        }
        assert_eq!(
            finished_stop_route(false, true, true),
            FinishedStop::Released
        );
        assert_eq!(
            finished_stop_route(false, false, true),
            FinishedStop::Released
        );
        // Escalation timed out with the process alive: awaiting exit.
        assert_eq!(
            finished_stop_route(false, false, false),
            FinishedStop::AwaitingExit
        );
        let exited = |cause| ProcessState::Exited {
            code: Some(1),
            cause,
        };
        // The escalation's own termination is reported (awaiting exit).
        assert!(exit_to_report(
            &exited(ExitCause::EmergencyStop),
            false,
            false
        ));
        assert!(exit_to_report(
            &exited(ExitCause::GuestShutdown),
            false,
            false
        ));
        assert!(exit_to_report(&exited(ExitCause::Unexpected), false, false));
        // Priority path: left to `after_emergency_stop`.
        assert!(!exit_to_report(
            &exited(ExitCause::EmergencyStop),
            false,
            true
        ));
        // Graceful stop in progress: reported by `finished_shutdowns`.
        assert!(!exit_to_report(&exited(ExitCause::QmpQuit), true, false));
        assert!(!exit_to_report(&ProcessState::Running, false, false));
    }

    #[test]
    fn failed_start_steps_remove_the_private_dir() {
        let d = crate::test_support::temp_dir("private-guard");
        let private = d.join("abcdef012345");
        // A step after the preparation fails: the directory goes.
        std::fs::create_dir_all(&private).unwrap();
        std::fs::write(private.join("qmp.sock"), b"").unwrap();
        let start = |fail: bool| -> Result<PathBuf, PublicError> {
            let guard = PrivateDirGuard::new(private.clone());
            if fail {
                return Err(PublicError::infrastructure("QEMU backend: disk"));
            }
            Ok(guard.disarm())
        };
        assert!(start(true).is_err());
        assert!(!private.exists());
        // Successful start: the directory stays with the run.
        std::fs::create_dir_all(&private).unwrap();
        assert_eq!(start(false).unwrap(), private);
        assert!(private.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn directory_usage_excludes_the_primary_disk() {
        let d = std::env::temp_dir().join(format!(
            "lightvm-dir-usage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(d.join("overlays")).unwrap();
        std::fs::write(d.join("primary.qcow2"), vec![0u8; 4096]).unwrap();
        std::fs::write(d.join("overlays").join("a.qcow2"), vec![0u8; 1000]).unwrap();
        std::fs::write(d.join("manifest.json"), vec![0u8; 24]).unwrap();
        assert_eq!(dir_usage(&d, &d.join("primary.qcow2")), 1024);
        let _ = std::fs::remove_dir_all(&d);
    }
}
