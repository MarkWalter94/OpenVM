//! Running a VM: process, QMP, post-launch checks, state machine
//! and shutdown (ROADMAP 6.1, 6.3, 7.2, 7.3; ADR-0002, ADR-0007, ADR-0009).
//!
//! Sequence of [`QemuRun::start`]:
//!
//! 1. validation of the specification against the detected capabilities (accelerator
//!    verified by the probe and equal to the requested one, machine, CPU,
//!    devices);
//! 2. protective opening of the files ([`crate::storage_guard`]);
//! 3. removal of orphan sockets, spawn in the run's container (Job
//!    Object, or the watchdog process group on Unix): first swtpm for the
//!    TPM profiles (ADR-0028), waiting for its control socket, then QEMU
//!    with `-S`;
//! 4. QMP connection (sole client, socket in the private directory);
//! 5. verification of the active accelerator (`query-accelerators`) and of the absence
//!    of NICs (empty `info network` and no PCI device of the network class);
//!    on a negative outcome the process is terminated;
//! 6. `cont`: only now does the guest execute code.
//!
//! Process state: `Starting → Running → Stopping → Exited { code, cause }`,
//! observed by waiting on the process handle (dedicated thread) and from
//! QMP `SHUTDOWN` events. The [`EmergencyStop`] terminates the container with
//! OS primitives without going through the QMP queue. [`QemuRun::reconcile`] compares
//! process and QMP; [`QemuRun::close`] closes the Job Object after the exit.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lightvm_proto::{
    BackendObservation, DisplayGeometry, InputEvent, KeyAction, ObservationSource, ObservedState,
    QCode, RunId, UtcTimestamp, VmState, ipc::VcpuHalt,
};
use tokio::sync::{broadcast, watch};

use crate::boot_prompt::{
    BOOT_PROMPT_INTERVAL, BOOT_PROMPT_KEY, BOOT_PROMPT_WINDOW, BootKeyEnd, BootKeyReport,
    press_boot_prompt_key,
};
use crate::cmdline::{FirmwareKind, GuestNetwork, QemuCommand, TpmCommand, VmLaunchSpec};
use crate::error::{BackendError, Result};
use crate::input::{PressedInput, validate_events};
use crate::paths::{ManagedPath, ManagedPaths};
use crate::probe::{AcceleratorStatus, HostCapabilities, UnavailableReason, stderr_excerpt};
use crate::process::{
    ChildProcess, ExitCodeClass, ProcessContainer, ProcessIdentity, SpawnRequest,
    classify_exit_code, minimal_environment, new_container,
};
use crate::qmp::{
    AcceleratorsInfo, ConnectionState, CurrentMachine, EventKind, PciNetworkDevice, QmpClient,
    QmpConfig, QmpEvent, RunState, StatusInfo, VersionInfo,
};
use crate::screenshot::{CapturedScreenshot, RgbImage};
use crate::storage_guard::StorageGuards;
use crate::vcpu_fault::{
    ResetMode, VcpuFaultEvent, VcpuFaultPolicy, VcpuFaults, reset_guest, watch_vcpu_faults_with,
};

pub use crate::process::EMERGENCY_EXIT_CODE;

/// Cause of the QEMU process exit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitCause {
    /// The guest shut down (`SHUTDOWN` event with `guest: true`).
    GuestShutdown,
    /// A reset ended the process (`-action reboot=shutdown`, `SHUTDOWN`
    /// event with a reset cause: the guest's reboot or QMP `system_reset`).
    /// The run is to be started again from cold (every WHPX run).
    Reboot,
    /// Exit after `quit` requested by the backend.
    QmpQuit,
    /// Container termination requested by the backend.
    EmergencyStop,
    /// QEMU exited before completing startup.
    StartupFailed,
    /// Unrequested exit (crash, external termination).
    Unexpected,
}

/// State of the QEMU process of a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProcessState {
    /// Process created, post-launch checks in progress.
    Starting,
    /// Checks passed, vCPUs started (or left paused on request).
    Running,
    /// Shutdown requested.
    Stopping,
    /// Process exited (observed on the handle).
    Exited {
        /// Exit code.
        code: Option<u32>,
        /// Cause.
        cause: ExitCause,
    },
}

/// Configuration of a run.
#[derive(Clone, Debug)]
pub struct RunConfig {
    /// QMP configuration.
    pub qmp: QmpConfig,
    /// Maximum time between the spawn and the QMP connection.
    pub startup_timeout: Duration,
    /// `screendump` timeout.
    pub screendump_timeout: Duration,
    /// Maximum size of a screenshot PNG.
    pub max_screenshot_bytes: u64,
    /// Leaves the vCPUs paused after the checks (no `cont`).
    pub leave_paused: bool,
    /// Automatic reset of a guest whose vCPUs stop on an error
    /// ([`crate::vcpu_fault`]).
    pub vcpu_faults: VcpuFaultPolicy,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            qmp: QmpConfig::default(),
            startup_timeout: Duration::from_secs(20),
            screendump_timeout: Duration::from_secs(10),
            max_screenshot_bytes: 32 * 1024 * 1024,
            leave_paused: false,
            vcpu_faults: VcpuFaultPolicy::default(),
        }
    }
}

/// Graceful shutdown policy with escalation (F0-06, 2d): every timeout is
/// configurable.
#[derive(Clone, Copy, Debug)]
pub struct ShutdownPolicy {
    /// Wait after `system_powerdown` (zero = skip the powerdown).
    pub powerdown_timeout: Duration,
    /// Wait after `quit`.
    pub quit_timeout: Duration,
    /// Wait after the container termination.
    pub kill_timeout: Duration,
}

impl Default for ShutdownPolicy {
    fn default() -> Self {
        Self {
            powerdown_timeout: Duration::from_secs(60),
            quit_timeout: Duration::from_secs(5),
            kill_timeout: Duration::from_secs(10),
        }
    }
}

/// Phase in which the shutdown completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopPhase {
    /// The process had already exited.
    AlreadyExited,
    /// Exit after `system_powerdown`.
    Powerdown,
    /// Exit after `quit`.
    Quit,
    /// Container termination.
    Kill,
}

/// Observed outcome of a shutdown.
#[derive(Clone, Debug)]
pub struct ExitReport {
    /// Exit code.
    pub code: Option<u32>,
    /// Class of the exit code.
    pub class: ExitCodeClass,
    /// Cause.
    pub cause: ExitCause,
    /// Final phase.
    pub phase: StopPhase,
    /// Time from the request to the observed exit.
    pub elapsed: Duration,
    /// Processes still active in the container after the exit (expected 0).
    pub active_after: u32,
    /// Escalation phases that failed (QMP command rejected or timed out,
    /// no exit within the timeout), without QEMU text.
    pub notes: Vec<String>,
}

/// Outcome of [`QemuRun::close`].
#[derive(Clone, Debug)]
pub struct CloseReport {
    /// Process identity of the closed run.
    pub identity: ProcessIdentity,
    /// `true` if the process was alive and was terminated with the Emergency Stop.
    pub forced: bool,
    /// Processes active in the container at close time (expected 0).
    pub active_at_close: u32,
    /// `true` if the Job Object handle was closed here; `false` if a cloned
    /// [`EmergencyStop`] still keeps it open.
    pub job_closed: bool,
    /// `true` if at close time the backend held no process handle other
    /// than the run's one, released here.
    pub process_handle_released: bool,
    /// QMP socket file still present after closing (expected `false`).
    pub qmp_socket_left: bool,
}

/// Reconciliation of the run state from process and QMP.
#[derive(Clone, Debug)]
pub struct Reconciliation {
    /// Process state according to the handle (authoritative on liveness).
    pub process: ProcessState,
    /// Exit code read directly from the handle, if exited.
    pub handle_exit_code: Option<u32>,
    /// QMP connection state.
    pub qmp: ConnectionState,
    /// vCPU state according to `query-status`, if QMP responded.
    pub qmp_status: Option<RunState>,
    /// Derived public state.
    pub observed: ObservedState,
    /// Detected anomaly (process alive but QMP lost, guest stopped, ...).
    pub anomaly: Option<String>,
}

#[derive(Debug, Default)]
pub(crate) struct RunFlags {
    quit_requested: AtomicBool,
    stop_requested: AtomicBool,
    emergency: AtomicBool,
    /// QMP `SHUTDOWN` seen: QEMU is ending (and stops swtpm on its way out).
    shutdown_announced: AtomicBool,
}

impl RunFlags {
    /// QEMU is on its way out: `SHUTDOWN` announced or `quit` requested.
    fn qemu_exiting(&self) -> bool {
        self.shutdown_announced.load(Ordering::SeqCst) || self.quit_requested.load(Ordering::SeqCst)
    }
}

/// Wait for QEMU after swtpm ended before the TPM lifeline ends the run.
const TPM_LIFELINE_GRACE: Duration = Duration::from_millis(500);

/// Longer wait for a QEMU that announced its exit: during every orderly exit
/// QEMU itself stops swtpm (`CMD_SHUTDOWN` in its TPM cleanup) and then
/// still flushes and closes its devices.
const TPM_LIFELINE_EXIT_GRACE: Duration = Duration::from_secs(30);

/// Decision of the TPM lifeline once swtpm ended: `true` = terminate the
/// container (swtpm crashed under a running QEMU). `qemu_exits_within`
/// waits for QEMU's exit up to the given time; `qemu_exiting` tells whether
/// QEMU announced its exit.
fn tpm_lifeline_kills(
    mut qemu_exits_within: impl FnMut(Duration) -> bool,
    qemu_exiting: impl Fn() -> bool,
) -> bool {
    if qemu_exits_within(TPM_LIFELINE_GRACE) {
        return false;
    }
    !(qemu_exiting() && qemu_exits_within(TPM_LIFELINE_EXIT_GRACE))
}

/// Interval between attempts when waiting on the process handle fails.
const WAIT_RETRY: Duration = Duration::from_millis(250);

/// Exit code of the process, waiting until it is observed. A failed wait is
/// retried: it is never taken for an exit (the run stays live and the
/// Emergency Stop available).
fn wait_until_exit(mut wait: impl FnMut() -> Result<Option<u32>>, retry: Duration) -> u32 {
    loop {
        match wait() {
            Ok(Some(code)) => return code,
            Ok(None) | Err(_) => std::thread::sleep(retry),
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Started process with QMP connected (internal use: probe and runs).
pub(crate) struct Launched {
    pub(crate) tpm_identity: Option<ProcessIdentity>,
    pub(crate) container: Arc<dyn ProcessContainer>,
    pub(crate) child: Arc<ChildProcess>,
    pub(crate) qmp: QmpClient,
    pub(crate) state_tx: Arc<watch::Sender<ProcessState>>,
    pub(crate) flags: Arc<RunFlags>,
}

impl Launched {
    /// Waits for the exit up to `wait`, then terminates the container.
    pub(crate) async fn finish(self, wait: Duration) {
        let mut rx = self.state_tx.subscribe();
        let exited = tokio::time::timeout(
            wait,
            rx.wait_for(|s| matches!(s, ProcessState::Exited { .. })),
        )
        .await;
        if !matches!(exited, Ok(Ok(_))) {
            self.flags.emergency.store(true, Ordering::SeqCst);
            let _ = self.container.kill_all(EMERGENCY_EXIT_CODE);
            let child = self.child.clone();
            let _ = tokio::task::spawn_blocking(move || child.wait(Some(Duration::from_secs(10))))
                .await;
        }
    }
}

/// Removes orphan sockets (QEMU does not delete them after a forced stop or a
/// startup error, F0-02 §4.3).
fn remove_sockets(cmd: &QemuCommand) {
    for s in sockets(cmd) {
        let _ = std::fs::remove_file(s);
    }
}

/// Sockets the command makes QEMU and swtpm create.
fn sockets(cmd: &QemuCommand) -> impl Iterator<Item = &std::path::Path> {
    std::iter::once(cmd.qmp_socket.as_path())
        .chain(cmd.vnc_socket.as_ref().map(ManagedPath::as_path))
        .chain(cmd.tpm.as_ref().map(|t| t.socket.as_path()))
}

/// Removes a socket left by an earlier process; `Ok` also when there is
/// none. An error means the file is still there: QEMU would then stop with
/// "Failed to unlink socket ...: Invalid argument" (seen on Windows with
/// the AF_UNIX socket of a QEMU that did not end: error 1920).
pub(crate) fn clear_socket(path: &std::path::Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) if gone(std::fs::symlink_metadata(path)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// After a failed removal: the file went away meanwhile only if reading
/// its attributes says "not found". Any other failure means it is still
/// there: on the AF_UNIX socket of a QEMU that did not end, reading the
/// attributes fails too (error 1920), and taking that for "gone" made the
/// probe reuse a name QEMU cannot unlink.
fn gone(meta: std::io::Result<std::fs::Metadata>) -> bool {
    matches!(meta, Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Before a launch: every socket of the command removed, or the error that
/// names the one left behind (instead of QEMU's generic "Invalid argument").
fn clear_sockets(cmd: &QemuCommand) -> Result<()> {
    for s in sockets(cmd) {
        clear_socket(s).map_err(|error| BackendError::StaleSocket {
            path: s.to_path_buf(),
            error,
        })?;
    }
    Ok(())
}

/// Maximum wait for the swtpm control socket.
const SWTPM_SOCKET_TIMEOUT: Duration = Duration::from_secs(10);

/// Node name of the VM's own disk on the command line (`-blockdev
/// ...,node-name=disk0`, see `cmdline.rs`).
const PRIMARY_DISK_NODE: &str = "disk0";

/// Longest wait of an internal snapshot command: QEMU updates the reference
/// counts of every allocated cluster with the guest paused.
const INTERNAL_SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(300);

/// Name of an internal snapshot: what the supervisor generates (a UUID),
/// nothing else reaches QMP or `qemu-img`.
pub fn check_snapshot_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase() || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(BackendError::StateConflict(
            "invalid internal snapshot name".into(),
        ))
    }
}

/// Starts swtpm in `container` and waits for its control socket. The socket
/// is only checked for existence, never connected to: with `--terminate`
/// swtpm exits when its first control connection closes, which must be
/// QEMU's. A reaper thread waits for the process so that it never lingers
/// as a zombie counted as active by the container.
async fn start_swtpm(
    container: &Arc<dyn ProcessContainer>,
    run_id: RunId,
    tpm: &TpmCommand,
) -> Result<Arc<ChildProcess>> {
    let req = SpawnRequest {
        run_id,
        program: tpm.program.clone(),
        args: tpm.args.clone(),
        env: {
            let mut env = minimal_environment();
            if tpm.tcp_ports.is_some()
                && let Some(dir) = tpm.program.as_path().parent()
            {
                env.retain(|(key, _)| !key.eq_ignore_ascii_case("PATH"));
                env.push(("PATH".into(), dir.as_os_str().into()));
            }
            env
        },
        stdout: tpm.stdout.clone(),
        stderr: tpm.stderr.clone(),
    };
    // The TCP ports were held since the command was built: free them only
    // now, for swtpm to bind (`ready` then checks that swtpm owns them).
    tpm.reservation.release();
    let child = {
        let c = container.clone();
        tokio::task::spawn_blocking(move || c.spawn(&req))
            .await
            .map_err(|e| BackendError::Io(std::io::Error::other(e.to_string())))??
    };
    if let Err(e) = container.verify_membership(&child) {
        let _ = container.kill_all(EMERGENCY_EXIT_CODE);
        return Err(e);
    }
    let child = Arc::new(child);
    let deadline = Instant::now() + SWTPM_SOCKET_TIMEOUT;
    loop {
        if let Some(code) = child.try_exit_code()? {
            let mut tail = read_stderr_tail(&tpm.stderr);
            if tail.is_empty() {
                tail = read_stderr_tail(&tpm.log);
            }
            return Err(BackendError::StartupFailed {
                exit_code: Some(code),
                stderr_tail: format!("swtpm exited before QEMU started: {tail}"),
            });
        }
        if match tpm.tcp_ports {
            Some(ports) => crate::tpm_transport::ready(ports, child.identity().pid)?,
            None => tpm.socket.as_path().exists(),
        } {
            break;
        }
        if Instant::now() >= deadline {
            let _ = container.kill_all(EMERGENCY_EXIT_CODE);
            return Err(BackendError::StartupFailed {
                exit_code: None,
                stderr_tail: format!(
                    "swtpm control socket not created within {SWTPM_SOCKET_TIMEOUT:?}"
                ),
            });
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let reaper = child.clone();
    std::thread::Builder::new()
        .name("swtpm-reaper".into())
        .spawn(move || {
            let _ = reaper.wait(None);
        })
        .map_err(BackendError::Io)?;
    Ok(child)
}

fn read_stderr_tail(p: &ManagedPath) -> String {
    let bytes = std::fs::read(p.as_path()).unwrap_or_default();
    let start = bytes.len().saturating_sub(64 * 1024);
    stderr_excerpt(&String::from_utf8_lossy(&bytes[start..]))
}

/// A failed launch always terminates the whole container, including helpers.
struct StartupGuard(Option<Arc<dyn ProcessContainer>>);
impl Drop for StartupGuard {
    fn drop(&mut self) {
        if let Some(container) = &self.0 {
            let _ = container.kill_all(EMERGENCY_EXIT_CODE);
        }
    }
}

/// Starts QEMU in the container and connects QMP within `timeout`.
pub(crate) async fn launch(
    cmd: &QemuCommand,
    qmp_cfg: &QmpConfig,
    timeout: Duration,
) -> Result<Launched> {
    if !cmd.private_dir.as_path().is_dir() {
        return Err(BackendError::invalid(
            "private_dir",
            "the run's private directory does not exist",
        ));
    }
    clear_sockets(cmd)?;
    let container = new_container(&cmd.limits)?;
    // A TPM lifeline also owns the job. Merely dropping this function's Arc
    // cannot kill it on an early QEMU failure; every error must kill the job.
    let mut startup_guard = StartupGuard(Some(container.clone()));
    let tpm_child = if let Some(tpm) = &cmd.tpm {
        match start_swtpm(&container, cmd.run_id, tpm).await {
            Ok(child) => Some(child),
            Err(e) => {
                let _ = container.kill_all(EMERGENCY_EXIT_CODE);
                remove_sockets(cmd);
                return Err(e);
            }
        }
    } else {
        None
    };
    let req = SpawnRequest {
        run_id: cmd.run_id,
        program: cmd.program.clone(),
        args: cmd.args.clone(),
        env: minimal_environment(),
        stdout: cmd.stdout.clone(),
        stderr: cmd.stderr.clone(),
    };
    let child = {
        let c = container.clone();
        tokio::task::spawn_blocking(move || c.spawn(&req))
            .await
            .map_err(|e| BackendError::Io(std::io::Error::other(e.to_string())))??
    };
    if let Err(e) = container.verify_membership(&child) {
        let _ = container.kill_all(EMERGENCY_EXIT_CODE);
        return Err(e);
    }
    let child = Arc::new(child);
    let flags = Arc::new(RunFlags::default());
    let tpm_identity = tpm_child.as_ref().map(|p| p.identity());
    let has_tpm = tpm_child.is_some();
    if let Some(tpm) = tpm_child {
        let monitor_tpm = tpm.clone();
        let monitor_qemu = child.clone();
        let monitor_container = container.clone();
        let monitor_flags = flags.clone();
        std::thread::Builder::new()
            .name("tpm-lifeline".into())
            .spawn(move || {
                let _ = monitor_tpm.wait(None);
                // swtpm also ends when QEMU stops it during an orderly exit:
                // only a swtpm gone under a QEMU that keeps running is a crash.
                if tpm_lifeline_kills(
                    |t| matches!(monitor_qemu.wait(Some(t)), Ok(Some(_))),
                    || monitor_flags.qemu_exiting(),
                ) {
                    let _ = monitor_container.kill_all(EMERGENCY_EXIT_CODE);
                }
            })
            .map_err(BackendError::Io)?;
        if let Some(ports) = cmd.tpm.as_ref().and_then(|t| t.tcp_ports) {
            let deadline = Instant::now() + timeout;
            loop {
                match crate::tpm_transport::peers(ports, tpm.identity().pid, child.identity().pid) {
                    Ok(true) => break,
                    Ok(false) => (),
                    Err(e) => {
                        let _ = container.kill_all(EMERGENCY_EXIT_CODE);
                        return Err(e);
                    }
                }
                if Instant::now() >= deadline
                    || child.try_exit_code()?.is_some()
                    || tpm.try_exit_code()?.is_some()
                {
                    let _ = container.kill_all(EMERGENCY_EXIT_CODE);
                    return Err(BackendError::StateConflict(
                        "TPM peer ownership could not be verified; VM stopped".into(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }
    let state_tx = Arc::new(watch::channel(ProcessState::Starting).0);
    let deadline = Instant::now() + timeout;
    let qmp = loop {
        if let Some(code) = child.try_exit_code()? {
            let stderr_tail = read_stderr_tail(&cmd.stderr);
            remove_sockets(cmd);
            state_tx.send_replace(ProcessState::Exited {
                code: Some(code),
                cause: ExitCause::StartupFailed,
            });
            return Err(BackendError::StartupFailed {
                exit_code: Some(code),
                stderr_tail,
            });
        }
        match QmpClient::connect(&cmd.qmp_socket, qmp_cfg.clone()).await {
            Ok(q) => break q,
            Err(e) => {
                if Instant::now() >= deadline {
                    flags.emergency.store(true, Ordering::SeqCst);
                    let _ = container.kill_all(EMERGENCY_EXIT_CODE);
                    let c = child.clone();
                    let _ =
                        tokio::task::spawn_blocking(move || c.wait(Some(Duration::from_secs(10))))
                            .await;
                    remove_sockets(cmd);
                    return Err(BackendError::StartupFailed {
                        exit_code: child.try_exit_code().ok().flatten(),
                        stderr_tail: format!(
                            "QMP not reachable within {timeout:?} ({e}); {}",
                            read_stderr_tail(&cmd.stderr)
                        ),
                    });
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }
    };
    spawn_waiter(
        child.clone(),
        flags.clone(),
        state_tx.clone(),
        qmp.subscribe_events(),
        qmp.subscribe_state(),
        cmd.clone(),
    )?;
    if has_tpm {
        // Tells the TPM lifeline that QEMU announced its exit (QEMU is
        // paused with `-S` until now: no `SHUTDOWN` can be missed).
        let mut events = qmp.subscribe_events();
        let announced = flags.clone();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(e) if matches!(e.kind(), EventKind::Shutdown { .. }) => {
                        announced.shutdown_announced.store(true, Ordering::SeqCst);
                        return;
                    }
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                }
            }
        });
    }
    startup_guard.0 = None;
    Ok(Launched {
        tpm_identity,
        container,
        child,
        qmp,
        state_tx,
        flags,
    })
}

/// Thread that waits for the exit on the process handle and publishes the final
/// state with the cause. Before classifying it waits (at most 500 ms) for
/// the QMP reader to deliver the last messages, so the guest's
/// `SHUTDOWN` event is not lost.
fn spawn_waiter(
    child: Arc<ChildProcess>,
    flags: Arc<RunFlags>,
    state_tx: Arc<watch::Sender<ProcessState>>,
    mut events: broadcast::Receiver<QmpEvent>,
    qmp_state: watch::Receiver<ConnectionState>,
    cmd: QemuCommand,
) -> Result<()> {
    std::thread::Builder::new()
        .name("qemu-waiter".into())
        .spawn(move || {
            let code = Some(wait_until_exit(|| child.wait(None), WAIT_RETRY));
            // The handle is only needed for the wait: releasing it right away prevents the
            // exited process from staying referenced beyond the close.
            drop(child);
            let t0 = Instant::now();
            while matches!(*qmp_state.borrow(), ConnectionState::Ready)
                && t0.elapsed() < Duration::from_millis(500)
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let mut guest_shutdown = false;
            let mut reboot = false;
            loop {
                match events.try_recv() {
                    Ok(e) => match e.kind() {
                        EventKind::Shutdown { reason, .. } if is_reset_cause(&reason) => {
                            reboot = true;
                        }
                        EventKind::Shutdown { guest: true, .. } => guest_shutdown = true,
                        _ => {}
                    },
                    Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
            let starting = matches!(*state_tx.borrow(), ProcessState::Starting);
            let cause = if flags.emergency.load(Ordering::SeqCst) {
                ExitCause::EmergencyStop
            } else if reboot && !flags.quit_requested.load(Ordering::SeqCst) {
                ExitCause::Reboot
            } else if guest_shutdown {
                ExitCause::GuestShutdown
            } else if flags.quit_requested.load(Ordering::SeqCst) {
                ExitCause::QmpQuit
            } else if starting {
                ExitCause::StartupFailed
            } else {
                ExitCause::Unexpected
            };
            remove_sockets(&cmd);
            state_tx.send_replace(ProcessState::Exited { code, cause });
        })
        .map_err(BackendError::Io)?;
    Ok(())
}

/// QAPI `ShutdownCause` values of a reset turned into a shutdown by
/// `-action reboot=shutdown`.
fn is_reset_cause(reason: &str) -> bool {
    matches!(reason, "guest-reset" | "host-qmp-system-reset")
}

/// Emergency stop: direct path to the OS primitives, usable
/// from any thread without an async runtime and without going through QMP
/// (ADR-0009).
#[derive(Clone, Debug)]
pub struct EmergencyStop {
    container: Arc<dyn ProcessContainer>,
    child: Arc<ChildProcess>,
    flags: Arc<RunFlags>,
}

impl EmergencyStop {
    /// Requests the container termination and returns immediately.
    pub fn trigger(&self) -> Result<()> {
        self.flags.emergency.store(true, Ordering::SeqCst);
        self.container.kill_all(EMERGENCY_EXIT_CODE)
    }

    /// Terminates and waits for the observed process exit and for the container
    /// to drain. Completion is declared only after both.
    pub fn trigger_and_wait(&self, timeout: Duration) -> Result<(Option<u32>, Duration)> {
        let t0 = Instant::now();
        if self.child.try_exit_code()?.is_none() {
            self.trigger()?;
        }
        let code = self.child.wait(Some(timeout))?;
        if code.is_none() {
            return Err(BackendError::Timeout("QEMU exit after Emergency Stop"));
        }
        while self.container.active_count()? > 0 {
            if t0.elapsed() > timeout {
                return Err(BackendError::Timeout(
                    "container drain after Emergency Stop",
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok((code, t0.elapsed()))
    }

    /// Identity of the controlled process.
    pub fn identity(&self) -> ProcessIdentity {
        self.child.identity()
    }
}

/// `true` if the exit cause is an orderly shutdown (see
/// [`QemuRun::observation`]): `quit`, Emergency Stop or guest shutdown
/// reported by QMP. Failed startup and unexpected exit are not.
pub fn exit_cause_expected(cause: ExitCause) -> bool {
    match cause {
        ExitCause::EmergencyStop
        | ExitCause::QmpQuit
        | ExitCause::GuestShutdown
        | ExitCause::Reboot => true,
        ExitCause::StartupFailed | ExitCause::Unexpected => false,
    }
}

/// Check for the absence of NICs on the data of `info network` and `query-pci`
/// (F0-02 §5: `query-rx-filter` is not a reliable indicator).
pub fn check_no_nic(info_network: &str, pci_network: &[PciNetworkDevice]) -> Result<()> {
    let info = info_network.trim();
    if !info.is_empty() || !pci_network.is_empty() {
        return Err(BackendError::UnexpectedNetwork(format!(
            "info network={info:?}, network-class PCI={pci_network:?}"
        )));
    }
    Ok(())
}

/// Check of the network of a run (ADR-0033) on the data of `info network`
/// and `query-pci`: no NIC for [`GuestNetwork::None`]; otherwise exactly one
/// PCI network device, one NIC front end and one back end of the expected
/// type (`user` for NAT, `stream` for the supervisor's network) and nothing
/// else.
pub fn check_network(
    expected: GuestNetwork,
    info_network: &str,
    pci_network: &[PciNetworkDevice],
) -> Result<()> {
    let backend = match expected {
        GuestNetwork::None => return check_no_nic(info_network, pci_network),
        GuestNetwork::Nat => "type=user",
        GuestNetwork::Supervisor | GuestNetwork::NatTools => "type=stream",
    };
    let types: Vec<&str> = info_network
        .split(['\n', ','])
        .map(str::trim)
        .filter(|t| t.starts_with("type="))
        .collect();
    let ok = if expected == GuestNetwork::NatTools {
        pci_network.len() == 2
            && types.len() == 4
            && types.iter().filter(|t| **t == "type=nic").count() == 2
            && types.contains(&"type=user")
            && types.contains(&"type=stream")
    } else {
        pci_network.len() == 1
            && types.len() == 2
            && types.contains(&"type=nic")
            && types.contains(&backend)
    };
    if !ok {
        return Err(BackendError::UnexpectedNetwork(format!(
            "expected one NIC on {backend}: info network={:?}, network-class PCI={pci_network:?}",
            info_network.trim()
        )));
    }
    Ok(())
}

/// A VM run.
#[derive(Debug)]
pub struct QemuRun {
    tpm_identity: Option<ProcessIdentity>,
    run_id: RunId,
    identity: ProcessIdentity,
    /// Shared with the boot prompt presses ([`Self::boot_prompt_keys`]), which
    /// must not keep the run itself alive.
    qmp: Arc<QmpClient>,
    state_tx: Arc<watch::Sender<ProcessState>>,
    emergency: EmergencyStop,
    private_dir: ManagedPath,
    command: QemuCommand,
    geometry: Mutex<Option<DisplayGeometry>>,
    pressed: Mutex<PressedInput>,
    accelerator: AcceleratorsInfo,
    cfg: RunConfig,
    guards: StorageGuards,
    /// When the vCPUs were started (`cont`), if they were.
    vcpus_started: Option<Instant>,
    /// Faults of the guest's vCPUs ([`crate::vcpu_fault`]).
    faults: Arc<VcpuFaults>,
    /// Watcher of the vCPU faults, aborted with the run.
    fault_watch: Option<tokio::task::JoinHandle<()>>,
    /// How a reset takes effect (a WHPX run ends QEMU on a reset).
    reset_mode: ResetMode,
}

impl QemuRun {
    /// Starts a VM according to `spec`, with paths from `paths`. Returns only with
    /// the process alive, QMP ready, accelerator and absence of NICs verified.
    pub async fn start(
        caps: &HostCapabilities,
        spec: &VmLaunchSpec,
        paths: &dyn ManagedPaths,
        cfg: RunConfig,
    ) -> Result<Self> {
        // ADR-0007: the probe must have verified the machine family and
        // firmware kind of this profile.
        let probed = caps.accelerator_for(spec.profile.probe_target());
        match probed {
            AcceleratorStatus::Available { accelerator, .. }
                if *accelerator == spec.accelerator => {}
            AcceleratorStatus::Available { accelerator, .. } => {
                return Err(BackendError::AcceleratorUnavailable(
                    AcceleratorStatus::Unavailable {
                        accelerator: spec.accelerator,
                        reason: UnavailableReason::ProbeFailed {
                            detail: format!(
                                "the probe verified {} and not {}",
                                accelerator.qemu_name(),
                                spec.accelerator.qemu_name()
                            ),
                        },
                    },
                ));
            }
            AcceleratorStatus::Unavailable { .. } => {
                return Err(BackendError::AcceleratorUnavailable(probed.clone()));
            }
            AcceleratorStatus::NotProbed => {
                let t = spec.profile.probe_target();
                return Err(BackendError::StateConflict(format!(
                    "accelerator not verified with the {} machine and {} firmware: run the \
                     probe first",
                    t.family.label(),
                    t.firmware.label()
                )));
            }
        }
        caps.machine(spec.machine.as_str())?;
        caps.check_cpu(&spec.cpu)?;
        let mut missing = caps.missing_devices(&spec.profile);
        if spec.network != GuestNetwork::None
            && let Some(nic) = spec.profile.nic()
            && !caps.devices.contains(nic.qemu_name())
        {
            missing.push(nic.qemu_name());
        }
        if spec.network != GuestNetwork::None
            && spec.profile.nic().is_none()
            && paths.tools_iso(&spec.run_id)?.is_some()
            && !caps.devices.contains("virtio-net-pci")
        {
            missing.push("virtio-net-pci");
        }
        if !missing.is_empty() {
            return Err(BackendError::Unsupported {
                what: format!("devices {}", missing.join(", ")),
                hint: "the QEMU binary does not include the devices of the hardware profile".into(),
            });
        }
        if spec.profile.firmware() == FirmwareKind::SeaBios {
            // Only the image hashed by the probe, with the verified hash.
            let verified = caps.verified_seabios()?;
            if paths.seabios()?.as_path() != verified.path.as_path() {
                return Err(BackendError::StateConflict(
                    "the run's SeaBIOS image is not the one verified by the probe".into(),
                ));
            }
        }
        if spec.profile.firmware() == FirmwareKind::UefiAarch64 {
            // ADR-0028: only the firmware code hashed by the probe, with an
            // approved hash.
            let verified = caps.verified_aarch64_firmware()?;
            if paths.firmware_code()?.as_path() != verified.code.path.as_path() {
                return Err(BackendError::StateConflict(
                    "the run's AArch64 firmware is not the one verified by the probe".into(),
                ));
            }
        }
        if spec.profile.needs_tpm() {
            let verified = caps.verified_swtpm()?;
            if paths.swtpm()?.as_path() != verified.path.as_path() {
                return Err(BackendError::StateConflict(
                    "the run's swtpm is not the one verified by the probe".into(),
                ));
            }
            let state = paths.tpm_state_dir(&spec.run_id)?.ok_or_else(|| {
                BackendError::invalid("tpm_state", "the TPM profile needs the VM's TPM state")
            })?;
            if !state.as_path().is_dir() {
                return Err(BackendError::invalid(
                    "tpm_state",
                    "the VM's TPM state directory does not exist",
                ));
            }
        }
        let command = spec.build(paths)?;
        if command.program != caps.qemu_system {
            return Err(BackendError::StateConflict(
                "the run's QEMU binary is not the one verified by the probe".into(),
            ));
        }
        let run = &spec.run_id;
        let readonly = paths.protected_readonly(run)?;
        let mut no_delete: Vec<ManagedPath> = paths.firmware_vars(run)?.into_iter().collect();
        if let Some(d) = paths.disk(run)? {
            no_delete.push(d);
        }
        let guards = StorageGuards::acquire(&readonly, &no_delete)?;

        let launched = launch(&command, &cfg.qmp, cfg.startup_timeout).await?;
        let identity = launched.child.identity();
        let emergency = EmergencyStop {
            container: launched.container.clone(),
            child: launched.child.clone(),
            flags: launched.flags.clone(),
        };
        let reset_mode = if command.reset_exits_process() {
            ResetMode::ProcessExit
        } else {
            ResetMode::InPlace
        };
        let run = Self {
            reset_mode,
            tpm_identity: launched.tpm_identity,
            run_id: spec.run_id,
            identity,
            qmp: Arc::new(launched.qmp),
            state_tx: launched.state_tx,
            emergency,
            private_dir: command.private_dir.clone(),
            command,
            geometry: Mutex::new(None),
            pressed: Mutex::new(PressedInput::default()),
            accelerator: AcceleratorsInfo {
                enabled: String::new(),
                present: vec![],
            },
            faults: Arc::new(VcpuFaults::new(cfg.vcpu_faults)),
            cfg,
            guards,
            vcpus_started: None,
            fault_watch: None,
        };
        match run.post_start_checks(spec).await {
            Ok(acc) => {
                let mut run = run;
                run.accelerator = acc;
                if !run.cfg.leave_paused {
                    run.qmp.cont().await?;
                    run.vcpus_started = Some(Instant::now());
                }
                run.state_tx.send_if_modified(|s| {
                    if matches!(s, ProcessState::Starting) {
                        *s = ProcessState::Running;
                        true
                    } else {
                        false
                    }
                });
                if let ProcessState::Exited { code, .. } = run.state() {
                    return Err(BackendError::StartupFailed {
                        exit_code: code,
                        stderr_tail: read_stderr_tail(&run.command.stderr),
                    });
                }
                run.fault_watch = Some(tokio::spawn(watch_vcpu_faults_with(
                    run.qmp.clone(),
                    run.state_tx.subscribe(),
                    run.faults.clone(),
                    run.reset_mode,
                )));
                Ok(run)
            }
            Err(e) => {
                let em = run.emergency.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    em.trigger_and_wait(Duration::from_secs(10))
                })
                .await;
                Err(e)
            }
        }
    }

    async fn post_start_checks(&self, spec: &VmLaunchSpec) -> Result<AcceleratorsInfo> {
        let acc = self.qmp.query_accelerators().await?;
        if acc.enabled != spec.accelerator.qemu_name() {
            return Err(BackendError::AcceleratorUnavailable(
                AcceleratorStatus::Unavailable {
                    accelerator: spec.accelerator,
                    reason: UnavailableReason::WrongAccelerator {
                        enabled: acc.enabled,
                    },
                },
            ));
        }
        let info = self.qmp.network_diagnostics().await?;
        let pci = self.qmp.pci_network_devices().await?;
        check_network(spec.network, &info, &pci)?;
        if spec.profile.needs_tpm() {
            self.qmp
                .verify_tpm(if spec.profile.is_aarch64() {
                    "tpm-tis"
                } else {
                    "tpm-crb"
                })
                .await?;
        }
        Ok(acc)
    }

    /// `-netdev stream` socket of the supervisor network, if the run has one.
    pub fn net_socket(&self) -> Option<&std::path::Path> {
        self.command.net_socket.as_ref().map(ManagedPath::as_path)
    }

    /// Verifies that the guest has no network interfaces: empty `info network`
    /// and no PCI device of the network class.
    pub async fn verify_no_nic(&self) -> Result<()> {
        let info = self.qmp.network_diagnostics().await?;
        let pci = self.qmp.pci_network_devices().await?;
        check_no_nic(&info, &pci)
    }

    /// Run identifier.
    pub fn run_id(&self) -> RunId {
        self.run_id
    }

    /// Identity of the QEMU process (PID, creation time, `run_id`).
    pub fn identity(&self) -> ProcessIdentity {
        self.identity
    }

    /// Identity of the supervised TPM helper, if this run has one.
    pub fn tpm_identity(&self) -> Option<ProcessIdentity> {
        self.tpm_identity
    }

    /// Limits applied to the run's Job Object and memory peak.
    pub fn limit_report(&self) -> Result<crate::process::JobLimitReport> {
        self.emergency.container.limit_report()
    }

    /// Accelerator verified at startup.
    pub fn accelerator(&self) -> &AcceleratorsInfo {
        &self.accelerator
    }

    /// Command used (diagnostics).
    pub fn command(&self) -> &QemuCommand {
        &self.command
    }

    /// Files protected by the exclusion during the run.
    pub fn storage_guards(&self) -> &StorageGuards {
        &self.guards
    }

    /// Current process state.
    pub fn state(&self) -> ProcessState {
        self.state_tx.borrow().clone()
    }

    /// Observer of the process state (also detects unexpected exits).
    pub fn subscribe_state(&self) -> watch::Receiver<ProcessState> {
        self.state_tx.subscribe()
    }

    /// QMP events.
    pub fn subscribe_events(&self) -> broadcast::Receiver<QmpEvent> {
        self.qmp.subscribe_events()
    }

    /// Emergency Stop handle, cloneable and independent of the QMP queue.
    pub fn emergency_stop_handle(&self) -> EmergencyStop {
        self.emergency.clone()
    }

    /// Processes active in the run's container.
    pub fn active_processes(&self) -> Result<u32> {
        self.emergency.container.active_count()
    }

    /// Observation for the core (`vm-core`) matching the current state.
    pub fn observation(&self) -> BackendObservation {
        let run_id = self.run_id;
        match self.state() {
            ProcessState::Starting => BackendObservation::ProcessSpawned { run_id },
            ProcessState::Running | ProcessState::Stopping => {
                BackendObservation::QmpReady { run_id }
            }
            ProcessState::Exited {
                cause: ExitCause::StartupFailed,
                ..
            } => BackendObservation::StartFailed { run_id },
            ProcessState::Exited { cause, .. } => BackendObservation::ProcessExited {
                run_id,
                expected: self.exit_expected(cause),
            },
        }
    }

    /// Expected exit: requested by the backend (quit, Emergency Stop) or
    /// shutdown started by the guest and reported by QMP (`SHUTDOWN` with
    /// `guest: true`), even without a shutdown request from the backend: it is an
    /// orderly shutdown, not a failure (proposal from `vm-core`).
    fn exit_expected(&self, cause: ExitCause) -> bool {
        exit_cause_expected(cause)
    }

    /// Reconciles the state from the process handle and QMP. The handle is
    /// authoritative on process liveness; QMP on the vCPU state.
    pub async fn reconcile(&self, qmp_timeout: Duration) -> Result<Reconciliation> {
        let handle_exit_code = self.emergency.child.try_exit_code()?;
        let qmp = self.qmp.state();
        let qmp_status = if handle_exit_code.is_none() && qmp == ConnectionState::Ready {
            self.qmp
                .query_status_within(qmp_timeout)
                .await
                .ok()
                .map(|s| s.status)
        } else {
            None
        };
        let process = self.state();
        let mut anomaly = None;
        let (state, source) = if handle_exit_code.is_some() {
            let cause = match &process {
                ProcessState::Exited { cause, .. } => Some(*cause),
                _ => None,
            };
            match cause {
                Some(c) if self.exit_expected(c) => (VmState::Stopped, ObservationSource::Process),
                Some(_) => (VmState::Failed, ObservationSource::Process),
                // Exit already observed on the handle, classification in progress.
                None => (VmState::Stopping, ObservationSource::Process),
            }
        } else {
            match (&process, &qmp, &qmp_status) {
                (ProcessState::Starting, ..) => (VmState::Starting, ObservationSource::Process),
                (ProcessState::Stopping, ..) => (VmState::Stopping, ObservationSource::Process),
                (_, ConnectionState::Closed { reason }, _) => {
                    anomaly = Some(format!("process alive but QMP channel closed: {reason}"));
                    (VmState::Failed, ObservationSource::Qmp)
                }
                (_, _, None) => {
                    anomaly = Some("process alive but QMP not responding".into());
                    (VmState::Failed, ObservationSource::Qmp)
                }
                (_, _, Some(s)) => {
                    match s {
                        RunState::Running | RunState::Paused | RunState::Prelaunch => {}
                        other => anomaly = Some(format!("vCPU state {other:?}")),
                    }
                    (VmState::Running, ObservationSource::Qmp)
                }
            }
        };
        Ok(Reconciliation {
            process,
            handle_exit_code,
            qmp,
            qmp_status,
            observed: ObservedState {
                state,
                source,
                run_id: Some(self.run_id),
                observed_at: UtcTimestamp::now(),
            },
            anomaly,
        })
    }

    fn ensure_running(&self) -> Result<()> {
        match self.state() {
            ProcessState::Running => Ok(()),
            s => Err(BackendError::StateConflict(format!(
                "operation not allowed in state {s:?}"
            ))),
        }
    }

    /// Process alive and QMP usable: running, or shutting down after a
    /// graceful stop request (the guest may still show a confirmation that
    /// the user answers from the console).
    fn ensure_alive(&self) -> Result<()> {
        match self.state() {
            ProcessState::Running | ProcessState::Stopping => Ok(()),
            s => Err(BackendError::StateConflict(format!(
                "operation not allowed in state {s:?}"
            ))),
        }
    }

    fn ensure_run(&self, run_id: RunId) -> Result<()> {
        if run_id != self.run_id {
            return Err(BackendError::StateConflict(format!(
                "request refers to run {run_id}, active {}",
                self.run_id
            )));
        }
        Ok(())
    }

    /// `query-status`.
    pub async fn status(&self) -> Result<StatusInfo> {
        Ok(self.qmp.query_status().await?)
    }

    /// `query-version`.
    pub async fn qemu_version(&self) -> Result<VersionInfo> {
        Ok(self.qmp.query_version().await?)
    }

    /// Current machine.
    pub async fn current_machine(&self) -> Result<CurrentMachine> {
        Ok(self.qmp.query_current_machine().await?)
    }

    /// `query-name`.
    pub async fn guest_name(&self) -> Result<Option<String>> {
        Ok(self.qmp.query_name().await?)
    }

    /// Network diagnostics (`info network`).
    pub async fn network_diagnostics(&self) -> Result<String> {
        Ok(self.qmp.network_diagnostics().await?)
    }

    /// `system_reset`; a guest whose vCPUs were stopped on an error
    /// (`internal-error`, `guest-panicked`) or before start is resumed with
    /// `cont` after the reset ([`crate::vcpu_fault::reset_and_resume`]), and
    /// its halt is cleared. In a run whose resets end QEMU
    /// (`-action reboot=shutdown`, every WHPX run) it returns once the
    /// process ended as [`ExitCause::Reboot`]: the owner starts it again.
    pub async fn reset(&self) -> Result<()> {
        self.ensure_running()?;
        reset_guest(&self.qmp, &self.state_tx.subscribe(), self.reset_mode).await?;
        self.faults.cleared();
        Ok(())
    }

    /// The guest's vCPUs are stopped on an error and were not reset
    /// automatically (limit reached, failed reset or guest panic).
    pub fn vcpu_halt(&self) -> Option<VcpuHalt> {
        self.faults.halt()
    }

    /// Decisions of the vCPU fault watcher since the last call (automatic
    /// resets, halts), for the owner's log and audit.
    pub fn take_vcpu_fault_events(&self) -> Vec<VcpuFaultEvent> {
        self.faults.take_events()
    }

    /// Screenshot via `screendump` (file chosen by the backend in the private
    /// directory, removed in every case) with the limit from [`RunConfig`].
    pub async fn screenshot(&self) -> Result<CapturedScreenshot> {
        self.screenshot_limited(self.cfg.max_screenshot_bytes).await
    }

    /// Screenshot with an explicit limit on the PNG size.
    pub async fn screenshot_limited(&self, max_png_bytes: u64) -> Result<CapturedScreenshot> {
        Ok(self.screenshot_rgb_limited(max_png_bytes).await?.0)
    }

    /// Screenshot with the decoded RGB image (diagnostics and tests).
    pub async fn screenshot_rgb(&self) -> Result<(CapturedScreenshot, RgbImage)> {
        self.screenshot_rgb_limited(self.cfg.max_screenshot_bytes)
            .await
    }

    async fn screenshot_rgb_limited(
        &self,
        max_png_bytes: u64,
    ) -> Result<(CapturedScreenshot, RgbImage)> {
        self.ensure_running()?;
        let r = crate::screenshot::capture(
            &self.qmp,
            &self.private_dir,
            self.run_id,
            self.cfg.screendump_timeout,
            max_png_bytes,
        )
        .await?;
        *lock(&self.geometry) = Some(r.0.geometry);
        Ok(r)
    }

    /// Disk-only internal snapshot `name` of the VM's own disk while it runs
    /// (ADR-0032, QMP `blockdev-snapshot-internal-sync` on the `disk0`
    /// node). The disk state is crash-consistent: like after a power cut at
    /// that instant. `name` must be a snapshot identifier chosen by the
    /// supervisor (`[0-9a-f-]`, at most 64 characters).
    pub async fn snapshot_disk(&self, name: &str) -> Result<()> {
        self.ensure_running()?;
        check_snapshot_name(name)?;
        self.qmp
            .snapshot_internal(PRIMARY_DISK_NODE, name, INTERNAL_SNAPSHOT_TIMEOUT)
            .await?;
        Ok(())
    }

    /// Deletes the internal snapshot `name` of the VM's own disk while it
    /// runs (QMP `blockdev-snapshot-delete-internal-sync`, ADR-0032).
    pub async fn delete_disk_snapshot(&self, name: &str) -> Result<()> {
        self.ensure_alive()?;
        check_snapshot_name(name)?;
        self.qmp
            .snapshot_delete_internal(PRIMARY_DISK_NODE, name, INTERNAL_SNAPSHOT_TIMEOUT)
            .await?;
        Ok(())
    }

    /// Small PNG of the screen (at most `max_w` × `max_h`, aspect kept) for
    /// a snapshot thumbnail; `None` if it does not fit in `max_png_bytes`.
    pub async fn thumbnail(
        &self,
        max_w: u32,
        max_h: u32,
        max_png_bytes: usize,
    ) -> Result<Option<Vec<u8>>> {
        let (_, rgb) = self.screenshot_rgb().await?;
        let small = crate::screenshot::downscale(&rgb, max_w, max_h);
        let png = crate::screenshot::encode_png(&small)?;
        Ok((png.len() <= max_png_bytes).then_some(png))
    }

    /// Geometry of the last screenshot (or of the last
    /// [`Self::refresh_geometry`]), if known.
    pub fn current_geometry(&self) -> Option<DisplayGeometry> {
        *lock(&self.geometry)
    }

    /// Reads the current display geometry with a `screendump` of which only
    /// the PPM header is parsed, and records it as the current geometry
    /// (used to accept input from a console without a prior screenshot
    /// while still rejecting stale coordinates).
    pub async fn refresh_geometry(&self) -> Result<DisplayGeometry> {
        self.ensure_alive()?;
        let g = crate::screenshot::capture_geometry(
            &self.qmp,
            &self.private_dir,
            self.cfg.screendump_timeout,
        )
        .await?;
        *lock(&self.geometry) = Some(g);
        Ok(g)
    }

    /// QEMU display socket of the run (`-vnc unix:`), in the private
    /// directory. Only the supervisor's display proxy connects to it.
    pub fn display_socket(&self) -> Option<&std::path::Path> {
        self.command.vnc_socket.as_ref().map(ManagedPath::as_path)
    }

    /// Forwards input events. The request must refer to this
    /// run and to the geometry of the last screenshot, if known, to
    /// reject stale coordinates (ROADMAP 6.4). No automatic
    /// retry.
    pub async fn send_input(
        &self,
        run_id: RunId,
        geometry: DisplayGeometry,
        events: &[InputEvent],
    ) -> Result<()> {
        self.ensure_run(run_id)?;
        self.ensure_alive()?;
        // Common aliases (`period`, `enter`) become the allowlisted qcode.
        let events = &crate::input::canonical_events(events);
        validate_events(geometry, events)?;
        if let Some(g) = *lock(&self.geometry)
            && g != geometry
        {
            return Err(BackendError::StateConflict(format!(
                "stale geometry {}x{} (current {}x{})",
                geometry.width, geometry.height, g.width, g.height
            )));
        }
        lock(&self.pressed).apply(events);
        Ok(self.qmp.input_send_event(events).await?)
    }

    /// Input batch from `lightvm-proto` (structural validation included).
    pub async fn send_input_batch(&self, batch: &lightvm_proto::InputBatch) -> Result<()> {
        batch.validate()?;
        self.send_input(batch.run_id, batch.geometry, &batch.events)
            .await
    }

    /// `true` if any keys or buttons are pressed.
    pub fn has_pressed_input(&self) -> bool {
        !lock(&self.pressed).is_empty()
    }

    /// Releases all keys and buttons that are pressed (focus loss,
    /// disconnection, change of input owner: ROADMAP 6.4).
    /// Returns the number of release events sent.
    pub async fn release_all_input(&self, run_id: RunId) -> Result<usize> {
        self.ensure_run(run_id)?;
        let events = lock(&self.pressed).take_release_events();
        if events.is_empty() || self.ensure_alive().is_err() {
            return Ok(0);
        }
        self.qmp.input_send_event(&events).await?;
        Ok(events.len())
    }

    /// Presses [`BOOT_PROMPT_KEY`] (down and up) once every
    /// [`BOOT_PROMPT_INTERVAL`] for [`BOOT_PROMPT_WINDOW`] after the vCPUs
    /// started, to answer the CD prompt of the Windows UEFI media
    /// ([`crate::boot_prompt`]). The caller decides whether it applies
    /// ([`crate::boot_prompt::boot_prompt_key_needed`]) and spawns the
    /// returned future on its runtime: it holds the QMP client and the state
    /// observer, never the run, ends early as soon as the run leaves the
    /// running state and never fails (rejected presses are only counted).
    /// The presses bypass the console's geometry check (keys only) and the
    /// pressed-key register (each press is released in the same batch).
    pub fn boot_prompt_keys(&self) -> impl Future<Output = BootKeyReport> + Send + 'static {
        let qmp = self.qmp.clone();
        let state = self.state_tx.subscribe();
        let started = self.vcpus_started;
        let events: Option<Vec<InputEvent>> = QCode::parse(BOOT_PROMPT_KEY).ok().map(|qcode| {
            vec![
                InputEvent::Key(KeyAction {
                    qcode: qcode.clone(),
                    down: true,
                }),
                InputEvent::Key(KeyAction { qcode, down: false }),
            ]
        });
        async move {
            let (Some(started), Some(events)) = (started, events) else {
                return BootKeyReport {
                    sent: 0,
                    failed: 0,
                    end: BootKeyEnd::Skipped,
                };
            };
            press_boot_prompt_key(
                started,
                BOOT_PROMPT_WINDOW,
                BOOT_PROMPT_INTERVAL,
                state,
                || {
                    let qmp = qmp.clone();
                    let events = events.clone();
                    async move { Ok(qmp.input_send_event(&events).await?) }
                },
            )
            .await
        }
    }

    /// Waits for the process exit up to `timeout`.
    pub async fn wait_exit(&self, timeout: Duration) -> Option<(Option<u32>, ExitCause)> {
        let mut rx = self.state_tx.subscribe();
        let r = tokio::time::timeout(
            timeout,
            rx.wait_for(|s| matches!(s, ProcessState::Exited { .. })),
        )
        .await;
        match r {
            Ok(Ok(s)) => match &*s {
                ProcessState::Exited { code, cause } => Some((*code, *cause)),
                _ => None,
            },
            _ => None,
        }
    }

    fn mark_stopping(&self) {
        self.emergency
            .flags
            .stop_requested
            .store(true, Ordering::SeqCst);
        self.state_tx.send_if_modified(|s| {
            if matches!(s, ProcessState::Starting | ProcessState::Running) {
                *s = ProcessState::Stopping;
                true
            } else {
                false
            }
        });
    }

    fn report(&self, phase: StopPhase, t0: Instant) -> Result<ExitReport> {
        self.report_with(phase, t0, Vec::new())
    }

    fn report_with(&self, phase: StopPhase, t0: Instant, notes: Vec<String>) -> Result<ExitReport> {
        match self.state() {
            ProcessState::Exited { code, cause } => Ok(ExitReport {
                code,
                class: classify_exit_code(code),
                cause,
                phase,
                elapsed: t0.elapsed(),
                active_after: self.emergency.container.active_count()?,
                notes,
            }),
            _ => Err(BackendError::Timeout("QEMU exit")),
        }
    }

    /// Graceful shutdown with escalation: `system_powerdown` → wait → `quit` →
    /// wait → container termination (`TerminateJobObject`). Returns
    /// only after the exit observed on the handle.
    pub async fn shutdown(&self, policy: ShutdownPolicy) -> Result<ExitReport> {
        let t0 = Instant::now();
        if matches!(self.state(), ProcessState::Exited { .. }) {
            return self.report(StopPhase::AlreadyExited, t0);
        }
        self.mark_stopping();
        let mut notes = Vec::new();
        // Each phase lasts at most its own timeout, QMP command included:
        // a QEMU that does not respond does not lengthen the escalation.
        if !policy.powerdown_timeout.is_zero() {
            let deadline = Instant::now() + policy.powerdown_timeout;
            if let Err(e) = self
                .qmp
                .system_powerdown_within(policy.powerdown_timeout)
                .await
            {
                notes.push(format!("system_powerdown: {}", e.public_summary()));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if self.wait_exit(left).await.is_some() {
                return self.report_with(StopPhase::Powerdown, t0, notes);
            }
            notes.push("no exit after system_powerdown".into());
        }
        self.emergency
            .flags
            .quit_requested
            .store(true, Ordering::SeqCst);
        let deadline = Instant::now() + policy.quit_timeout;
        if let Err(e) = self.qmp.quit_within(policy.quit_timeout).await {
            notes.push(format!("quit: {}", e.public_summary()));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if self.wait_exit(left).await.is_some() {
            return self.report_with(StopPhase::Quit, t0, notes);
        }
        notes.push("no exit after quit: terminating the Job Object".into());
        self.emergency.trigger()?;
        if self.wait_exit(policy.kill_timeout).await.is_some() {
            return self.report_with(StopPhase::Kill, t0, notes);
        }
        Err(BackendError::Timeout("QEMU shutdown"))
    }

    /// Emergency Stop: container termination without QMP, completed
    /// only after the observed exit and the container drain.
    pub async fn emergency_stop(&self, timeout: Duration) -> Result<ExitReport> {
        let t0 = Instant::now();
        self.mark_stopping();
        let em = self.emergency.clone();
        tokio::task::spawn_blocking(move || em.trigger_and_wait(timeout))
            .await
            .map_err(|e| BackendError::Io(std::io::Error::other(e.to_string())))??;
        if self.wait_exit(timeout).await.is_none() {
            return Err(BackendError::Timeout("final state after Emergency Stop"));
        }
        self.report(StopPhase::Kill, t0)
    }

    /// Closes the run: QMP client, sockets, handles of the protected files and, if
    /// no cloned [`EmergencyStop`] is still alive, the Job Object. If the
    /// process is still alive the Emergency Stop is run first
    /// (`forced = true` in the report): closing means losing control.
    pub async fn close(self) -> Result<CloseReport> {
        let forced = !matches!(self.state(), ProcessState::Exited { .. });
        if forced {
            self.emergency_stop(Duration::from_secs(10)).await?;
        }
        let active_at_close = self.emergency.container.active_count()?;
        self.qmp.close(Duration::from_millis(500)).await;
        if self.tpm_identity.is_some() {
            let deadline = Instant::now() + Duration::from_millis(500);
            while (Arc::strong_count(&self.emergency.child) > 1
                || Arc::strong_count(&self.emergency.container) > 1)
                && Instant::now() < deadline
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let identity = self.identity;
        let qmp_socket = self.command.qmp_socket.clone();
        remove_sockets(&self.command);
        // The only remaining reference to the process handle is the run's one
        // (the waiter thread releases its own before publishing the exit).
        let process_handle_released = Arc::strong_count(&self.emergency.child) == 1;
        let container = self.emergency.container.clone();
        drop(self);
        // Only remaining reference: releasing it closes the Job Object handle.
        let job_closed = Arc::strong_count(&container) == 1;
        drop(container);
        Ok(CloseReport {
            identity,
            forced,
            active_at_close,
            job_closed,
            process_handle_released,
            qmp_socket_left: qmp_socket.as_path().exists(),
        })
    }
}

impl Drop for QemuRun {
    fn drop(&mut self) {
        if let Some(w) = self.fault_watch.take() {
            w.abort();
        }
        // Losing the object means losing control of the run:
        // the process is terminated (closing the Job Object with the last
        // reference to the container would do it anyway).
        if !matches!(self.state(), ProcessState::Exited { .. }) {
            let _ = self.emergency.trigger();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Empty directory under the system temporary folder, removed on drop.
    pub(crate) struct TempDir(pub(crate) std::path::PathBuf);

    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            // Short name: the socket paths must stay within `sun_path`.
            let id = RunId::new_v7().to_string();
            let p = std::env::temp_dir().join(format!("lvq-{tag}-{}", &id[id.len() - 12..]));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The 11/12/2026 case: on the leftover AF_UNIX socket even reading the
    /// attributes fails (error 1920); that is "still there", not "gone".
    #[test]
    fn unreadable_leftover_is_still_there() {
        assert!(!gone(Err(std::io::Error::from_raw_os_error(1920))));
        assert!(!gone(Err(std::io::Error::other("x"))));
        assert!(gone(Err(std::io::ErrorKind::NotFound.into())));
        assert!(!gone(std::fs::symlink_metadata(std::env::temp_dir())));
    }

    #[test]
    fn stale_sockets_are_removed_or_named() {
        let dir = TempDir::new("sock");
        let sock = dir.0.join("s.sock");
        // Nothing there, or an ordinary leftover file: removed.
        assert!(clear_socket(&sock).is_ok());
        std::fs::write(&sock, b"").unwrap();
        assert!(clear_socket(&sock).is_ok());
        assert!(!sock.exists());
        // Something `remove_file` cannot delete (stand-in for the AF_UNIX
        // socket of a QEMU that did not end): the error names the socket.
        std::fs::create_dir(&sock).unwrap();
        assert!(clear_socket(&sock).is_err());
        let private = ManagedPath::verify(dir.0.clone()).unwrap();
        let qmp = private.join_file("s.sock").unwrap();
        let cmd = crate::cmdline::build_probe_command(
            ManagedPath::verify(dir.0.join("qemu.exe")).unwrap(),
            &crate::cmdline::MachineType::versioned("pc-q35-11.1").unwrap(),
            &crate::cmdline::ProbeFirmware::SeaBios(
                ManagedPath::verify(dir.0.join("bios.bin")).unwrap(),
            ),
            crate::cmdline::Accelerator::Whpx,
            &crate::cmdline::CpuModel::nominal("qemu64").unwrap(),
            private,
            &RunId::new_v7(),
            "s.sock",
        )
        .unwrap();
        assert_eq!(cmd.qmp_socket, qmp);
        let e = clear_sockets(&cmd).unwrap_err();
        assert!(matches!(&e, BackendError::StaleSocket { path, .. } if path == &sock));
        let public = e.to_public();
        assert!(public.message.contains("s.sock"), "{}", public.message);
        assert!(
            !public.message.contains(&*dir.0.to_string_lossy()),
            "no host path in the public message: {}",
            public.message
        );
        std::fs::remove_dir(&sock).unwrap();
        assert!(clear_sockets(&cmd).is_ok());
    }

    #[test]
    fn only_reset_causes_are_cold_reboots() {
        for r in ["guest-reset", "host-qmp-system-reset"] {
            assert!(is_reset_cause(r), "{r}");
        }
        for r in [
            "guest-shutdown",
            "host-qmp-quit",
            "host-signal",
            "guest-panic",
            "subsystem-reset",
            "",
        ] {
            assert!(!is_reset_cause(r), "{r}");
        }
        assert!(exit_cause_expected(ExitCause::Reboot));
    }

    #[test]
    fn nic_check() {
        assert!(check_no_nic("", &[]).is_ok());
        assert!(check_no_nic("  \r\n", &[]).is_ok());
        let e = check_no_nic("hub 0\r\n \\ net0: index=0,type=user", &[]).unwrap_err();
        assert!(matches!(e, BackendError::UnexpectedNetwork(_)));
        let pci = [PciNetworkDevice {
            bus: 0,
            slot: 2,
            description: "Ethernet controller".into(),
        }];
        assert!(check_no_nic("", &pci).is_err());
        // ADR-0033: one NIC on the expected back end, nothing else.
        let nat = "e1000.0: index=0,type=nic,model=e1000,macaddr=52:54:00:12:34:56\r\n \\ net0: index=0,type=user,net=10.0.2.0,restrict=off\r\n";
        let stream = "e1000.0: index=0,type=nic,model=e1000,macaddr=52:54:00:12:34:56\r\n \\ net0: index=0,type=stream,listening\r\n";
        assert!(check_network(GuestNetwork::Nat, nat, &pci).is_ok());
        assert!(check_network(GuestNetwork::Supervisor, stream, &pci).is_ok());
        assert!(check_network(GuestNetwork::Supervisor, nat, &pci).is_err());
        assert!(check_network(GuestNetwork::Nat, stream, &pci).is_err());
        assert!(check_network(GuestNetwork::Nat, nat, &[]).is_err());
        assert!(check_network(GuestNetwork::None, nat, &pci).is_err());
        assert!(check_network(GuestNetwork::None, "", &[]).is_ok());
        let two = format!("{nat}hub0port1: index=0,type=user,net=10.0.3.0\r\n");
        assert!(check_network(GuestNetwork::Nat, &two, &pci).is_err());
    }

    #[test]
    fn swtpm_stopped_by_an_exiting_qemu_is_not_a_crash() {
        // QEMU ends right after swtpm: nothing to do.
        assert!(!tpm_lifeline_kills(|_| true, || false));
        // QEMU keeps running without announcing an exit: swtpm crashed.
        assert!(tpm_lifeline_kills(|_| false, || false));
        // A slow orderly exit (SHUTDOWN seen or quit requested) gets the
        // longer grace and is not killed.
        let mut waits = Vec::new();
        assert!(!tpm_lifeline_kills(
            |t| {
                waits.push(t);
                t == TPM_LIFELINE_EXIT_GRACE
            },
            || true
        ));
        assert_eq!(waits, [TPM_LIFELINE_GRACE, TPM_LIFELINE_EXIT_GRACE]);
        // An announced exit that never completes is still ended.
        assert!(tpm_lifeline_kills(|_| false, || true));
        let flags = RunFlags::default();
        assert!(!flags.qemu_exiting());
        flags.shutdown_announced.store(true, Ordering::SeqCst);
        assert!(flags.qemu_exiting());
        let flags = RunFlags::default();
        flags.quit_requested.store(true, Ordering::SeqCst);
        assert!(flags.qemu_exiting());
    }

    #[test]
    fn a_failed_wait_is_not_an_exit() {
        let mut calls = 0;
        let code = wait_until_exit(
            || {
                calls += 1;
                match calls {
                    1 | 2 => Err(BackendError::Io(std::io::Error::other("wait failed"))),
                    3 => Ok(None),
                    _ => Ok(Some(7)),
                }
            },
            Duration::from_millis(1),
        );
        assert_eq!((code, calls), (7, 4));
    }

    #[test]
    fn expected_exits() {
        assert!(exit_cause_expected(ExitCause::GuestShutdown));
        assert!(exit_cause_expected(ExitCause::QmpQuit));
        assert!(exit_cause_expected(ExitCause::EmergencyStop));
        assert!(!exit_cause_expected(ExitCause::Unexpected));
        assert!(!exit_cause_expected(ExitCause::StartupFailed));
    }
}
