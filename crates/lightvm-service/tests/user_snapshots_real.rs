//! User snapshots on real installed guests through the service (ignored
//! test, ADR-0032 required evidence "real guests reverted to an earlier
//! snapshot boot normally", R6-03 items 10–11).
//!
//! Each `.vmx` of `LIGHTVM_E2E_VMX` (list separated like `PATH`; the VMware
//! folder is read-only, hash-compared before and after) is imported with
//! the real `qemu-img` (and the storage helper when
//! `LIGHTVM_E2E_HELPER_DIR` is set), its resources capped to
//! `LIGHTVM_SNAP_MAX_VCPUS` / `LIGHTVM_SNAP_MAX_MIB` (default 4 / 4096),
//! then, all through the IPC of the real service:
//!
//! 1. snapshot A with the VM off (never started: clean);
//! 2. start, wait for a session entry on the console, snapshot B while it
//!    runs (crash-consistent), stop;
//! 3. revert to A, start, session entry, stop;
//! 4. revert to B, start, session entry (after the power-cut state), stop;
//! 5. delete A (the tree keeps B, "you are here" = B).
//!
//! `qemu-img check` on the VM's disk after every step with the VM off must
//! report no errors. The timings and the console outcome of every boot are
//! written to `LIGHTVM_SNAP_EVIDENCE_DIR` (default `lab/logs/snap-real`,
//! `snapshots-real-results.txt` plus PNGs); a session entry is asserted for
//! every boot.
//!
//! Requires `LIGHTVM_E2E_QEMU_DIR` and `LIGHTVM_E2E_VMX`; optional
//! `LIGHTVM_E2E_CPU` (default `Skylake-Client-v4`),
//! `LIGHTVM_SNAP_DESKTOP_MIN` (default 10).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lightvm_proto::ipc::{Request, ResponseBody, Role, ServerMessage, VmSummary};
use lightvm_proto::{
    DisplayAdapter, GuestOs, Label, OperationId, OperationStatus, SnapshotId, VmAction, VmId,
    VmName, VmRequest, VmState,
};
use lightvm_service::adapters::audit::FileAuditSink;
use lightvm_service::adapters::backend::{QemuSetup, probe};
use lightvm_service::adapters::catalog::{ManagedMediaInspector, SqliteStore};
use lightvm_service::client::Client;
use lightvm_service::engine::{CoreEngine, core_config};
use lightvm_service::test_support::temp_dir;
use lightvm_service::{ServiceConfig, start};

const T: Duration = Duration::from_secs(120);

fn qemu_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("LIGHTVM_E2E_QEMU_DIR").expect("LIGHTVM_E2E_QEMU_DIR not set"))
}

fn exe(n: &str) -> String {
    if cfg!(windows) {
        format!("{n}.exe")
    } else {
        n.to_owned()
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Path as the system resolves it (no `\\?\`), as the import requires.
fn resolved(p: &Path) -> PathBuf {
    let c = std::fs::canonicalize(p).unwrap();
    let s = c.to_string_lossy().into_owned();
    PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s))
}

fn short_dir(prefix: &str) -> PathBuf {
    let mut b = [0u8; 4];
    getrandom::fill(&mut b).unwrap();
    let d = std::env::temp_dir().join(format!(
        "{prefix}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3]
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Removes a test catalog even if the test fails (read-only managed copies).
struct RemoveCatalog(PathBuf);

impl Drop for RemoveCatalog {
    fn drop(&mut self) {
        for _ in 0..60 {
            clear_readonly(&self.0);
            if std::fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        eprintln!("test catalog not removed: {}", self.0.display());
    }
}

fn clear_readonly(p: &Path) {
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                clear_readonly(&path);
            } else if let Ok(m) = e.metadata() {
                let mut perm = m.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                let _ = std::fs::set_permissions(&path, perm);
            }
        }
    }
}

async fn req(c: &mut Client, r: Request) -> ServerMessage {
    tokio::time::timeout(Duration::from_secs(1800), c.request(r))
        .await
        .expect("timeout")
        .unwrap()
}

async fn submit(c: &mut Client, vm_id: VmId, action: VmAction) -> ServerMessage {
    req(
        c,
        Request::SubmitVm {
            request: VmRequest {
                operation_id: OperationId::new_v7(),
                vm_id,
                expected_run_id: None,
                action,
            },
        },
    )
    .await
}

fn op_ok(m: &ServerMessage) -> bool {
    matches!(
        m,
        ServerMessage::Response {
            result: ResponseBody::Operation {
                operation: Some(op),
                ..
            },
            ..
        } if matches!(op.status, OperationStatus::Succeeded | OperationStatus::Forwarded)
    )
}

async fn status(c: &mut Client, vm_id: VmId) -> VmSummary {
    match req(c, Request::VmStatus { vm_id }).await {
        ServerMessage::Response {
            result: ResponseBody::Vm { vm },
            ..
        } => *vm,
        other => panic!("{other:?}"),
    }
}

async fn wait_state(c: &mut Client, vm_id: VmId, want: VmState, limit: Duration) -> bool {
    let t0 = Instant::now();
    while t0.elapsed() < limit {
        if status(c, vm_id).await.state == want {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    false
}

// ----- console framebuffer (as in vmware_import_real.rs) --------------------

#[derive(Default)]
struct Screen {
    width: usize,
    height: usize,
    rgb: Vec<u8>,
    ended: Option<String>,
}

fn watch(ticket: &lightvm_proto::ipc::ConsoleTicket) -> Arc<Mutex<Screen>> {
    let seen = Arc::new(Mutex::new(Screen::default()));
    let s2 = seen.clone();
    let transport = rfb_client::Transport::Ticket {
        path: PathBuf::from(&ticket.socket_path),
        imp: rfb_client::UnixImpl::Socket2,
        token: ticket.token.clone(),
    };
    std::thread::spawn(move || {
        let mut conn = match rfb_client::Connection::connect(&transport) {
            Ok(c) => c,
            Err(e) => {
                s2.lock().unwrap().ended = Some(format!("connect: {e}"));
                return;
            }
        };
        loop {
            let r = conn.request_update().and_then(|()| conn.read_update());
            let mut s = s2.lock().unwrap();
            match r {
                Ok(_) => {
                    let fb = conn.framebuffer();
                    s.width = usize::from(fb.width());
                    s.height = usize::from(fb.height());
                    s.rgb = fb.to_rgb();
                }
                Err(e) => {
                    s.ended = Some(e.to_string());
                    return;
                }
            }
            drop(s);
            std::thread::sleep(Duration::from_millis(250));
        }
    });
    seen
}

fn snap(s: &Arc<Mutex<Screen>>) -> (usize, usize, Vec<u8>) {
    let s = s.lock().unwrap();
    (s.width, s.height, s.rgb.clone())
}

fn lit_pixels(rgb: &[u8], width: usize) -> (u64, u64, u64) {
    let px = rgb.as_chunks::<3>().0;
    let n = px.len() as u64;
    let per_row = width.max(1) as u64;
    let top_rows = n / per_row / 4;
    let mut lit = 0;
    let mut top_lit = 0;
    for (i, p) in px.iter().enumerate() {
        if p.iter().any(|&c| c > 16) {
            lit += 1;
            if i as u64 / per_row < top_rows {
                top_lit += 1;
            }
        }
    }
    (lit, n, top_lit)
}

fn changed_bytes(a: &[u8], b: &[u8]) -> u64 {
    a.iter().zip(b).filter(|(x, y)| x != y).count() as u64
}

fn distinct_colours(rgb: &[u8]) -> usize {
    rgb.as_chunks::<3>()
        .0
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
}

fn save_png(s: &Arc<Mutex<Screen>>, path: &Path) {
    let (w, h, rgb) = snap(s);
    if w == 0 {
        return;
    }
    let img = qemu_backend::screenshot::RgbImage {
        width: w as u32,
        height: h as u32,
        data: rgb,
    };
    if let Ok(png) = qemu_backend::screenshot::encode_png(&img) {
        let _ = std::fs::write(path, png);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reached {
    Text,
    Graphical,
    Stop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameClass {
    Nothing,
    TextLike,
    Graphical,
    Stop,
}

fn classify_frame(
    lit: u64,
    n: u64,
    top_lit: u64,
    colours: usize,
    min_colours: usize,
) -> FrameClass {
    if n == 0 {
        return FrameClass::Nothing;
    }
    if lit * 5 >= n * 2 && colours >= min_colours {
        return FrameClass::Graphical;
    }
    if lit * 10 >= 7 * n && colours < min_colours {
        return FrameClass::Stop;
    }
    if colours <= 8 && lit >= 32 && lit * 8 < n && top_lit * 2 >= lit {
        return FrameClass::TextLike;
    }
    FrameClass::Nothing
}

/// Watches the console until a session entry (graphical, or a stable text
/// login for a non-Windows guest), a stop screen, or the limit. A PNG
/// every 30 s on the way.
async fn wait_reached(
    s: &Arc<Mutex<Screen>>,
    limit: Duration,
    windows: bool,
    evidence: &Path,
    name: &str,
) -> Option<(Reached, Duration)> {
    let t0 = Instant::now();
    let mut next_png = Duration::ZERO;
    let mut text_streak = 0;
    let mut prev: Option<Vec<u8>> = None;
    while t0.elapsed() < limit {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (w, _h, rgb) = snap(s);
        let (lit, n, top_lit) = lit_pixels(&rgb, w);
        let colours = distinct_colours(&rgb);
        if t0.elapsed() >= next_png {
            save_png(
                s,
                &evidence.join(format!("{name}-{:03}s.png", t0.elapsed().as_secs())),
            );
            next_png += Duration::from_secs(30);
        }
        match classify_frame(lit, n, top_lit, colours, 16) {
            FrameClass::Graphical => return Some((Reached::Graphical, t0.elapsed())),
            FrameClass::Stop => return Some((Reached::Stop, t0.elapsed())),
            cls => {
                let still = prev
                    .as_ref()
                    .is_some_and(|p| changed_bytes(p, &rgb) <= (rgb.len() / 1000 + 256) as u64);
                text_streak = if cls == FrameClass::TextLike && still {
                    text_streak + 1
                } else {
                    0
                };
            }
        }
        prev = Some(rgb);
        if !windows && text_streak >= 15 {
            return Some((Reached::Text, t0.elapsed()));
        }
        if let Some(e) = &s.lock().unwrap().ended {
            eprintln!("console ended: {e}");
            return None;
        }
    }
    None
}

fn qemu_processes_with(marker: &str) -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let script = "Get-CimInstance Win32_Process -Filter \"Name='qemu-system-x86_64.exe'\" | \
                  ForEach-Object { \"$($_.ProcessId) $($_.CommandLine)\" }";
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .output()
        .expect("process list");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.contains(marker))
        .map(|l| l.chars().take(200).collect())
        .collect()
}

fn file_hash(p: &Path) -> String {
    use sha2::Digest as _;
    let mut h = sha2::Sha256::new();
    let mut f = std::fs::File::open(p).unwrap();
    let mut buf = vec![0u8; 4 << 20];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf).unwrap();
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let mut s = String::new();
    for x in h.finalize() {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

fn folder_hashes(folder: &Path) -> Vec<(String, String)> {
    let mut v = std::fs::read_dir(folder)
        .unwrap()
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            (n, file_hash(&e.path()))
        })
        .collect::<Vec<_>>();
    v.sort();
    v
}

/// `qemu-img check` of the VM's disk (VM off): `(clean, summary line)`.
fn disk_check(q: &Path, disk: &Path) -> (bool, String) {
    let o = std::process::Command::new(q.join(exe("qemu-img")))
        .args(["check", "-f", "qcow2"])
        .arg(disk)
        .output()
        .expect("qemu-img check");
    let out = String::from_utf8_lossy(&o.stdout);
    let first = out
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .to_owned();
    (o.status.success() && out.contains("No errors"), first)
}

fn snapshot_list(q: &Path, disk: &Path) -> String {
    let o = std::process::Command::new(q.join(exe("qemu-img")))
        .args(["snapshot", "-l"])
        .arg(disk)
        .output()
        .expect("qemu-img snapshot -l");
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .skip(2)
        .map(|l| l.split_whitespace().take(2).collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("; ")
}

struct Ctx<'a> {
    c: &'a mut Client,
    q: PathBuf,
    disk: PathBuf,
    evidence: PathBuf,
    name: String,
    windows: bool,
    desktop: Duration,
    log: Vec<String>,
    failures: Vec<String>,
}

impl Ctx<'_> {
    fn line(&mut self, s: String) {
        eprintln!("{}: {s}", self.name);
        self.log.push(format!("{} | {s}", self.name));
    }

    fn check(&mut self, step: &str) {
        let (ok, l) = disk_check(&self.q, &self.disk);
        let snaps = snapshot_list(&self.q, &self.disk);
        self.line(format!(
            "qemu-img check after {step}: clean={ok} ({l}); internal snapshots: [{snaps}]"
        ));
        if !ok {
            self.failures
                .push(format!("{}: qemu-img check after {step}", self.name));
        }
    }

    async fn take(&mut self, vm: VmId, label: &str) -> SnapshotId {
        let t = Instant::now();
        let m = req(
            self.c,
            Request::TakeSnapshot {
                vm_id: vm,
                name: Label::parse(label).unwrap(),
                description: String::new(),
            },
        )
        .await;
        match m {
            ServerMessage::Response {
                result: ResponseBody::Snapshot { snapshot },
                ..
            } => {
                self.line(format!(
                    "take {label}: {:?} (while_running={} clean_shutdown={} firmware_saved={} \
                     thumbnail={})",
                    t.elapsed(),
                    snapshot.taken_while_running,
                    snapshot.clean_shutdown,
                    snapshot.firmware_saved,
                    snapshot.has_thumbnail
                ));
                snapshot.snapshot_id
            }
            other => panic!("{}: take {label}: {other:?}", self.name),
        }
    }

    async fn revert(&mut self, vm: VmId, id: SnapshotId, label: &str) {
        let t = Instant::now();
        let m = req(
            self.c,
            Request::RevertSnapshot {
                vm_id: vm,
                snapshot_id: id,
            },
        )
        .await;
        match m {
            ServerMessage::Response {
                result: ResponseBody::SnapshotReverted { .. },
                ..
            } => self.line(format!("revert to {label}: {:?}", t.elapsed())),
            other => panic!("{}: revert {label}: {other:?}", self.name),
        }
    }

    /// Start, session entry on the console, optional running take, stop.
    async fn boot(&mut self, vm: VmId, tag: &str, take: Option<&str>) -> Option<SnapshotId> {
        let t = Instant::now();
        let m = submit(self.c, vm, VmAction::Start).await;
        assert!(op_ok(&m), "{}: start {tag}: {m:?}", self.name);
        assert!(
            wait_state(self.c, vm, VmState::Running, T).await,
            "{}: not running ({tag})",
            self.name
        );
        let ticket = match req(self.c, Request::OpenConsole { vm_id: vm }).await {
            ServerMessage::Response {
                result: ResponseBody::Console { ticket },
                ..
            } => ticket,
            other => panic!("{}: {other:?}", self.name),
        };
        let screen = watch(&ticket);
        let frames = format!("{}-{tag}", self.name);
        let reached =
            wait_reached(&screen, self.desktop, self.windows, &self.evidence, &frames).await;
        let mut taken = None;
        match reached {
            Some((r @ (Reached::Graphical | Reached::Text), after)) => {
                // Let the session settle (logon screen drawn, disk activity
                // of the first seconds) before the evidence frame.
                tokio::time::sleep(Duration::from_secs(20)).await;
                save_png(
                    &screen,
                    &self.evidence.join(format!("{frames}-session.png")),
                );
                self.line(format!(
                    "boot {tag}: session entry ({r:?}) {after:?} after the console opened, \
                     {:?} after start",
                    t.elapsed()
                ));
                if let Some(label) = take {
                    taken = Some(self.take(vm, label).await);
                    save_png(&screen, &self.evidence.join(format!("{frames}-taken.png")));
                }
            }
            Some((Reached::Stop, after)) => {
                save_png(&screen, &self.evidence.join(format!("{frames}-stop.png")));
                self.line(format!("boot {tag}: STOP screen after {after:?}"));
                self.failures
                    .push(format!("{}: boot {tag}: stop screen", self.name));
            }
            None => {
                save_png(&screen, &self.evidence.join(format!("{frames}-last.png")));
                self.line(format!("boot {tag}: no session entry within the limit"));
                self.failures
                    .push(format!("{}: boot {tag}: no session entry", self.name));
            }
        }
        let ts = Instant::now();
        let m = submit(self.c, vm, VmAction::Stop).await;
        let graceful =
            op_ok(&m) && wait_state(self.c, vm, VmState::Stopped, Duration::from_secs(90)).await;
        if graceful {
            self.line(format!("stop {tag}: orderly stop path {:?}", ts.elapsed()));
        } else {
            let m = submit(self.c, vm, VmAction::ForceStop).await;
            assert!(op_ok(&m), "{}: force stop: {m:?}", self.name);
            assert!(
                wait_state(self.c, vm, VmState::Stopped, T).await,
                "{}: not stopped",
                self.name
            );
            self.line(format!("stop {tag}: forced after {:?}", ts.elapsed()));
        }
        taken
    }
}

#[test]
#[ignore = "requires approved QEMU, the accelerator and real VMware VMs (LIGHTVM_E2E_QEMU_DIR, LIGHTVM_E2E_VMX)"]
fn e2e_real_guest_snapshots_revert_and_boot() {
    let q = qemu_dir();
    let vmxs: Vec<PathBuf> = std::env::split_paths(
        &std::env::var_os("LIGHTVM_E2E_VMX").expect("LIGHTVM_E2E_VMX not set"),
    )
    .collect();
    assert!(!vmxs.is_empty(), "no .vmx in LIGHTVM_E2E_VMX");
    let max_vcpus = u32::try_from(env_u64("LIGHTVM_SNAP_MAX_VCPUS", 4)).unwrap();
    let max_mib = env_u64("LIGHTVM_SNAP_MAX_MIB", 4096);
    let desktop = Duration::from_secs(60 * env_u64("LIGHTVM_SNAP_DESKTOP_MIN", 10));
    let evidence = std::env::var_os("LIGHTVM_SNAP_EVIDENCE_DIR").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../../lab/logs/snap-real"),
        PathBuf::from,
    );
    std::fs::create_dir_all(&evidence).unwrap();
    let dir = temp_dir("snap-real");
    let _cleanup = RemoveCatalog(dir.clone());
    let private_root = short_dir("lvs");
    let marker = private_root
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let store = SqliteStore::open(&dir).unwrap();
    let mut setup = QemuSetup::new(qemu_dir(), store.root(), private_root.clone());
    setup.cpu_model =
        std::env::var("LIGHTVM_E2E_CPU").unwrap_or_else(|_| "Skylake-Client-v4".into());
    setup.stop_policy = qemu_backend::ShutdownPolicy {
        powerdown_timeout: Duration::from_secs(60),
        quit_timeout: Duration::from_secs(5),
        kill_timeout: Duration::from_secs(10),
    };
    if let Some(h) = std::env::var_os("LIGHTVM_E2E_HELPER_DIR") {
        setup.storage_helper_dir = Some(PathBuf::from(h));
    }
    let (host, vm_backend, capacity) = probe(setup).expect("QEMU probe");
    assert!(capacity.accelerator_available, "accelerator probe");
    let audit = FileAuditSink::open(&dir.join("audit").join("audit.jsonl")).unwrap();
    let inspector = ManagedMediaInspector::new(store.root());
    let engine =
        CoreEngine::new(store, audit, vm_backend, inspector, core_config(capacity)).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let mut log = Vec::new();
    let mut failures = Vec::new();
    rt.block_on(async {
        let mut cfg = ServiceConfig::new(&dir);
        cfg.runtime_dir = Some(dir.join("run"));
        cfg.display_dir = Some(short_dir("lvd"));
        let (handle, ui) = start(cfg, Box::new(engine), Box::new(host)).await.unwrap();
        let mut c = tokio::time::timeout(T, Client::connect(handle.endpoint()))
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(
            c.hello(&ui).await.unwrap(),
            ServerMessage::HelloOk { role: Role::Ui, .. }
        ));

        for vmx in &vmxs {
            let vmx = resolved(vmx);
            let name = vmx
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let folder = vmx.parent().unwrap().to_path_buf();
            let th = Instant::now();
            let before = folder_hashes(&folder);
            log.push(format!(
                "{name} | source folder hashed ({} files) in {:?}",
                before.len(),
                th.elapsed()
            ));

            // Import (the product path of ADR-0030).
            let ti = Instant::now();
            let r = req(
                &mut c,
                Request::ImportVmware {
                    vmx_path: vmx.to_string_lossy().into_owned(),
                    name: VmName::parse(&format!("{name} snapshots")).unwrap(),
                    display: DisplayAdapter::Standard,
                },
            )
            .await;
            let vm = match r {
                ServerMessage::Response {
                    result: ResponseBody::VmwareImported { vm },
                    ..
                } => vm,
                other => panic!("{name}: import: {other:?}"),
            };
            log.push(format!(
                "{name} | imported in {:?}: guest={:?} firmware={:?} vcpus={} memory={} MiB \
                 hardware={:?}",
                ti.elapsed(),
                vm.config.guest_os,
                vm.config.firmware,
                vm.config.vcpus,
                vm.config.memory_mib,
                vm.config.imported
            ));
            let after = folder_hashes(&folder);
            let unchanged = before == after;
            log.push(format!("{name} | source folder unchanged: {unchanged}"));
            if !unchanged {
                failures.push(format!("{name}: source folder changed"));
            }

            // Resources within the lab limits.
            let s = status(&mut c, vm.id).await;
            let mut config = s.config.clone();
            if config.vcpus > max_vcpus || config.memory_mib > max_mib {
                config.vcpus = config.vcpus.min(max_vcpus);
                config.memory_mib = config.memory_mib.min(max_mib);
                if let Some(h) = config.imported.as_mut() {
                    h.cores_per_socket = h.cores_per_socket.map(|c| c.min(config.vcpus));
                }
                let m = req(
                    &mut c,
                    Request::UpdateVm {
                        vm_id: vm.id,
                        expected_revision: s.config_revision,
                        config: config.clone(),
                    },
                )
                .await;
                assert!(
                    matches!(m, ServerMessage::Response { .. }),
                    "{name}: update: {m:?}"
                );
                log.push(format!(
                    "{name} | resources capped to {} vCPU / {} MiB",
                    config.vcpus, config.memory_mib
                ));
            }
            let windows = matches!(
                config.guest_os,
                GuestOs::WindowsXp
                    | GuestOs::WindowsVista
                    | GuestOs::Windows7
                    | GuestOs::Windows81
                    | GuestOs::Windows10
            );
            let disk = dir
                .join("vms")
                .join(vm.id.to_string())
                .join("primary.qcow2");
            let mut x = Ctx {
                c: &mut c,
                q: q.clone(),
                disk,
                evidence: evidence.clone(),
                name: name.clone(),
                windows,
                desktop,
                log: Vec::new(),
                failures: Vec::new(),
            };
            x.check("import");

            // 1. A with the VM off.
            let a = x.take(vm.id, "A off").await;
            x.check("take A (off)");
            // 2. Boot, B while running, stop.
            let b = x
                .boot(vm.id, "boot1", Some("B running"))
                .await
                .expect("snapshot B taken");
            x.check("boot 1 and stop");
            // 3. Revert to A, boot.
            x.revert(vm.id, a, "A").await;
            x.check("revert to A");
            x.boot(vm.id, "afterA", None).await;
            x.check("boot after A and stop");
            // 4. Revert to B (crash-consistent), boot.
            x.revert(vm.id, b, "B").await;
            x.check("revert to B");
            x.boot(vm.id, "afterB", None).await;
            x.check("boot after B and stop");
            // 5. Delete A.
            let t = Instant::now();
            let m = req(
                x.c,
                Request::DeleteSnapshot {
                    vm_id: vm.id,
                    snapshot_id: a,
                },
            )
            .await;
            assert!(
                matches!(
                    m,
                    ServerMessage::Response {
                        result: ResponseBody::SnapshotDeleted { .. },
                        ..
                    }
                ),
                "{name}: delete A: {m:?}"
            );
            x.line(format!("delete A: {:?}", t.elapsed()));
            x.check("delete A");
            match req(x.c, Request::ListSnapshots { vm_id: vm.id }).await {
                ServerMessage::Response {
                    result: ResponseBody::Snapshots { tree, .. },
                    ..
                } => {
                    let names: Vec<_> = tree
                        .snapshots
                        .iter()
                        .map(|s| s.name.as_str().to_owned())
                        .collect();
                    x.line(format!(
                        "tree after delete A: {names:?}, current is B: {}",
                        tree.current == Some(b)
                    ));
                    assert_eq!(names, vec!["B running".to_owned()], "{name}: tree");
                    assert_eq!(tree.current, Some(b), "{name}: you are here");
                }
                other => panic!("{name}: list: {other:?}"),
            }
            log.append(&mut x.log);
            failures.append(&mut x.failures);
            let orphans = qemu_processes_with(&marker);
            if !orphans.is_empty() {
                failures.push(format!("{name}: QEMU processes left: {orphans:?}"));
            }
        }
        handle.shutdown().await;
        let left = qemu_processes_with(&marker);
        assert!(left.is_empty(), "orphan QEMU processes: {left:?}");
    });
    let _ = std::fs::remove_dir_all(&private_root);
    let out = evidence.join("snapshots-real-results.txt");
    std::fs::write(&out, log.join("\n") + "\n").unwrap();
    eprintln!("records: {}", out.display());
    assert!(failures.is_empty(), "{failures:#?}");
}
