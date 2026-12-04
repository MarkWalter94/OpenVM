//! Item 18 — screen observations of agent sessions: capture like a
//! screenshot (same operation, quota, capability), tile fingerprint kept per
//! session, comparison with an earlier observation. Engine-level tests with
//! the fake backend and a display the test paints, plus one test through the
//! real IPC for the session report and the chunked read.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lightvm_proto::ipc::{
    AGENT_DEFAULT_QUOTAS, AgentCall, ClientMessage, Request, ResponseBody, Role, ServerMessage,
    SessionApproval, SessionAuth, base64_decode,
};
use lightvm_proto::{
    Caller, Capability, CapabilitySet, ErrorCode, MAX_KEPT_OBSERVATIONS, OperationId, Quotas,
    ReplyError, RunId, SCREEN_TILE_PX, ScreenChange, ScreenRegion, SessionId, SessionToken,
    TerminationCause, UtcTimestamp, VmAction, VmId, VmRequest,
};
use lightvm_service::client::Client;
use lightvm_service::credential::Credential;
use lightvm_service::engine::{NewSession, VmEngine};
use lightvm_service::fakes::{
    Calls, FakeHost, FakeScreen, FakeVmBackend, MemoryAudit, MemoryEngine, sample_engine,
};
use lightvm_service::test_support::temp_dir;
use lightvm_service::{ServiceConfig, start};

const W: u32 = 200;
const H: u32 = 120;

fn background(x: u32, y: u32) -> [u8; 3] {
    [(x % 256) as u8, (y % 256) as u8, 40]
}

/// The background with the rectangle `r` painted white.
fn with_rect(r: ScreenRegion) -> impl Fn(u32, u32) -> [u8; 3] {
    move |x, y| {
        if (r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y) {
            [255, 255, 255]
        } else {
            background(x, y)
        }
    }
}

struct Setup {
    engine: MemoryEngine,
    screen: Arc<Mutex<FakeScreen>>,
    vm: VmId,
    run: RunId,
}

impl Setup {
    fn new() -> Self {
        let screen = Arc::new(Mutex::new(FakeScreen::paint(W, H, background)));
        let backend = FakeVmBackend {
            screen: Some(screen.clone()),
            ..FakeVmBackend::default()
        };
        let mut engine = sample_engine(backend, MemoryAudit::default());
        let vm = engine.list_vms(&Caller::User).unwrap()[0].vm_id;
        let mut s = Self {
            engine,
            screen,
            vm,
            run: RunId::new_v7(),
        };
        s.run = s.start();
        s
    }

    fn start(&mut self) -> RunId {
        self.engine
            .submit(
                &Caller::User,
                VmRequest {
                    operation_id: OperationId::new_v7(),
                    vm_id: self.vm,
                    expected_run_id: None,
                    action: VmAction::Start,
                },
            )
            .unwrap();
        self.engine
            .vm_status(&Caller::User, self.vm)
            .unwrap()
            .run_id
            .unwrap()
    }

    fn paint(&self, pixel: impl Fn(u32, u32) -> [u8; 3]) {
        let (w, h) = {
            let s = self.screen.lock().unwrap();
            (s.geometry.width, s.geometry.height)
        };
        *self.screen.lock().unwrap() = FakeScreen::paint(w, h, pixel);
    }

    fn session(&mut self, caps: &[Capability], quotas: Quotas) -> Caller {
        let token = SessionToken::from_bytes([7; 32]);
        let created = self
            .engine
            .create_session(NewSession {
                tools: Default::default(),
                vm_id: self.vm,
                capabilities: caps.iter().copied().collect::<CapabilitySet>(),
                quotas,
                expires_at: UtcTimestamp::now().checked_add_millis(3_600_000).unwrap(),
                lease_ms: 10_000,
                give_input: false,
                token: token.clone(),
                connection_id: 1,
                client_name: "observe-test".into(),
                purpose: "item 18".into(),
                network_endpoints: BTreeSet::new(),
                standing: None,
            })
            .unwrap();
        Caller::Agent {
            session_id: created.info.session_id,
            token: Some(token),
        }
    }

    fn default_session(&mut self) -> Caller {
        self.session(
            &[
                Capability::VmList,
                Capability::VmStatus,
                Capability::VmScreenshot,
            ],
            AGENT_DEFAULT_QUOTAS,
        )
    }

    fn observe_at(
        &mut self,
        c: &Caller,
        id: OperationId,
        reference: Option<OperationId>,
    ) -> Result<ResponseBody, lightvm_proto::PublicError> {
        self.engine.agent_call(
            c,
            AgentCall::Observe {
                operation_id: id,
                vm_id: self.vm,
                expected_run_id: self.run,
                reference,
            },
        )
    }

    /// Observation `id` and its comparison.
    fn observe(
        &mut self,
        c: &Caller,
        reference: Option<OperationId>,
    ) -> (OperationId, Option<ScreenChange>) {
        let id = OperationId::new_v7();
        match self.observe_at(c, id, reference).unwrap() {
            ResponseBody::AgentObservation {
                operation,
                screenshot,
                change,
                ..
            } => {
                assert_eq!(operation.id, id);
                assert_eq!(screenshot.geometry, self.screen.lock().unwrap().geometry);
                (id, change)
            }
            r => panic!("{r:?}"),
        }
    }
}

fn sid(c: &Caller) -> SessionId {
    match c {
        Caller::Agent { session_id, .. } => *session_id,
        _ => unreachable!(),
    }
}

fn tiles(w: u32, h: u32) -> u32 {
    w.div_ceil(SCREEN_TILE_PX) * h.div_ceil(SCREEN_TILE_PX)
}

#[test]
fn observe_without_reference_and_unchanged_screen() {
    let mut s = Setup::new();
    let a = s.default_session();
    let (first, change) = s.observe(&a, None);
    assert_eq!(change, None);
    assert_eq!(s.engine.kept_observations(sid(&a)), 1);
    let (_, change) = s.observe(&a, Some(first));
    assert_eq!(
        change,
        Some(ScreenChange {
            reference: first,
            changed: false,
            region: None,
            changed_tiles: 0,
            total_tiles: tiles(W, H),
        })
    );
}

#[test]
fn a_change_in_one_area_gives_a_tile_aligned_region() {
    let mut s = Setup::new();
    let a = s.default_session();
    let (first, _) = s.observe(&a, None);
    // Pixels 20..40 x 50..53: tiles columns 1..=2, row 3.
    s.paint(with_rect(ScreenRegion {
        x: 20,
        y: 50,
        width: 20,
        height: 3,
    }));
    let (second, change) = s.observe(&a, Some(first));
    let change = change.unwrap();
    assert!(change.changed);
    assert_eq!(change.changed_tiles, 2);
    assert_eq!(change.total_tiles, tiles(W, H));
    assert_eq!(
        change.region,
        Some(ScreenRegion {
            x: 16,
            y: 48,
            width: 32,
            height: 16,
        })
    );
    // Bottom-right corner (partial tiles: 200 = 12*16 + 8, 120 = 7*16 + 8):
    // the region is clipped to the display.
    s.paint(with_rect(ScreenRegion {
        x: 195,
        y: 115,
        width: 5,
        height: 5,
    }));
    let (_, change) = s.observe(&a, Some(second));
    let change = change.unwrap();
    // One new tile, and the two of the old rectangle that went away.
    assert_eq!(change.changed_tiles, 3);
    assert_eq!(
        change.region,
        Some(ScreenRegion {
            x: 16,
            y: 48,
            width: W - 16,
            height: H - 48,
        })
    );
    // Against the first observation only the corner differs.
    let (_, change) = s.observe(&a, Some(first));
    assert_eq!(
        change.unwrap().region,
        Some(ScreenRegion {
            x: 192,
            y: 112,
            width: 8,
            height: 8,
        })
    );
}

#[test]
fn unknown_reference_other_geometry_and_other_run_give_no_comparison() {
    let mut s = Setup::new();
    let a = s.default_session();
    // Never taken.
    let (first, change) = s.observe(&a, Some(OperationId::new_v7()));
    assert_eq!(change, None);
    // A plain screenshot is not an observation.
    let shot = OperationId::new_v7();
    let r = s
        .engine
        .agent_call(
            &a,
            AgentCall::Screenshot {
                operation_id: shot,
                vm_id: s.vm,
                expected_run_id: s.run,
            },
        )
        .unwrap();
    assert!(matches!(r, ResponseBody::AgentScreenshot { .. }), "{r:?}");
    let (_, change) = s.observe(&a, Some(shot));
    assert_eq!(change, None);
    // Other geometry.
    *s.screen.lock().unwrap() = FakeScreen::paint(W + 16, H, background);
    let (resized, change) = s.observe(&a, Some(first));
    assert_eq!(change, None);
    let (_, change) = s.observe(&a, Some(resized));
    assert!(!change.unwrap().changed);
    // Other run of the VM: the kept observations of the old run compare
    // with nothing.
    s.engine
        .submit(
            &Caller::User,
            VmRequest {
                operation_id: OperationId::new_v7(),
                vm_id: s.vm,
                expected_run_id: Some(s.run),
                action: VmAction::ForceStop,
            },
        )
        .unwrap();
    s.engine.observe();
    s.run = s.start();
    let (_, change) = s.observe(&a, Some(resized));
    assert_eq!(change, None);
}

#[test]
fn oldest_observations_are_forgotten() {
    let mut s = Setup::new();
    let a = s.default_session();
    let ids: Vec<OperationId> = (0..=MAX_KEPT_OBSERVATIONS)
        .map(|_| s.observe(&a, None).0)
        .collect();
    assert_eq!(s.engine.kept_observations(sid(&a)), MAX_KEPT_OBSERVATIONS);
    // The first one is gone.
    let (_, change) = s.observe(&a, Some(ids[0]));
    assert_eq!(change, None);
    // That observation evicted ids[1]; ids[2] is the oldest kept.
    let (_, change) = s.observe(&a, Some(ids[1]));
    assert_eq!(change, None);
    let (_, change) = s.observe(&a, Some(ids[3]));
    assert_eq!(change.unwrap().reference, ids[3]);
    assert_eq!(s.engine.kept_observations(sid(&a)), MAX_KEPT_OBSERVATIONS);
}

#[test]
fn observation_bytes_are_read_in_chunks_and_repeats_are_idempotent() {
    let mut s = Setup::new();
    // Noise, so that the PNG spans several chunks.
    *s.screen.lock().unwrap() = FakeScreen::paint(256, 256, |x, y| {
        let mut h = (x * 8192 + y).wrapping_mul(0x9e37_79b9);
        h ^= h >> 15;
        h = h.wrapping_mul(0x2c1b_3c6d);
        h ^= h >> 12;
        [(h >> 24) as u8, (h >> 16) as u8, (h >> 8) as u8]
    });
    let a = s.default_session();
    let id = OperationId::new_v7();
    let first = s.observe_at(&a, id, None).unwrap();
    let (meta, chunks) = match &first {
        ResponseBody::AgentObservation {
            screenshot,
            chunks,
            chunk_bytes,
            ..
        } => {
            assert_eq!(*chunk_bytes, 32 * 1024);
            (screenshot.clone(), *chunks)
        }
        r => panic!("{r:?}"),
    };
    assert!(chunks > 1, "{chunks}");
    let mut bytes = Vec::new();
    for index in 0..chunks {
        match s
            .engine
            .agent_call(
                &a,
                AgentCall::ScreenshotChunk {
                    operation_id: id,
                    index,
                },
            )
            .unwrap()
        {
            ResponseBody::ScreenshotChunk { data, .. } => {
                bytes.extend(base64_decode(&data).unwrap());
            }
            r => panic!("{r:?}"),
        }
    }
    assert_eq!(bytes, s.screen.lock().unwrap().png);
    assert_eq!(bytes.len() as u64, meta.byte_len);
    let e = s
        .engine
        .agent_call(
            &a,
            AgentCall::ScreenshotChunk {
                operation_id: id,
                index: chunks,
            },
        )
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidArgument);
    // Idempotent repeat: same reply, no new capture, nothing kept twice.
    assert_eq!(s.observe_at(&a, id, None).unwrap(), first);
    assert_eq!(s.engine.kept_observations(sid(&a)), 1);
    // The same id used as a plain screenshot is refused.
    let e = s
        .engine
        .agent_call(
            &a,
            AgentCall::Screenshot {
                operation_id: id,
                vm_id: s.vm,
                expected_run_id: s.run,
            },
        )
        .unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidArgument);
}

#[test]
fn observations_count_as_screenshots_and_need_the_capability() {
    let mut s = Setup::new();
    let quotas = Quotas {
        max_screenshots: 2,
        ..AGENT_DEFAULT_QUOTAS
    };
    let a = s.session(&[Capability::VmStatus, Capability::VmScreenshot], quotas);
    s.observe(&a, None);
    s.engine
        .agent_call(
            &a,
            AgentCall::Screenshot {
                operation_id: OperationId::new_v7(),
                vm_id: s.vm,
                expected_run_id: s.run,
            },
        )
        .unwrap();
    let e = s.observe_at(&a, OperationId::new_v7(), None).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str()),
        (ErrorCode::ResourceLimit, "screenshot quota exhausted")
    );
    // Without `vm.screenshot` (one live session at a time).
    s.engine
        .end_session(sid(&a), TerminationCause::Completed, false)
        .unwrap();
    let b = s.session(&[Capability::VmStatus], AGENT_DEFAULT_QUOTAS);
    let e = s.observe_at(&b, OperationId::new_v7(), None).unwrap_err();
    assert_eq!(e.code, ErrorCode::PermissionDenied);
    assert_eq!(s.engine.kept_observations(sid(&b)), 0);
}

#[test]
fn observation_allowed_while_paused_and_forgotten_when_the_session_ends() {
    let mut s = Setup::new();
    let a = s.default_session();
    let (first, _) = s.observe(&a, None);
    s.engine.pause_session(sid(&a)).unwrap();
    let (_, change) = s.observe(&a, Some(first));
    assert!(!change.unwrap().changed);
    assert_eq!(s.engine.kept_observations(sid(&a)), 2);
    s.engine
        .end_session(sid(&a), TerminationCause::Completed, false)
        .unwrap();
    assert_eq!(s.engine.kept_observations(sid(&a)), 0);
    // An observation of another session is unknown to the next one.
    let b = s.default_session();
    let (_, change) = s.observe(&b, Some(first));
    assert_eq!(change, None);
    assert_eq!(s.engine.kept_observations(sid(&b)), 1);
    s.engine
        .end_all_sessions(TerminationCause::EmergencyStop, false);
    assert_eq!(s.engine.kept_observations(sid(&b)), 0);
}

#[test]
fn a_capture_that_is_not_a_png_is_observed_without_comparison() {
    // The default fake capture is not an image: the observation succeeds,
    // nothing is kept, nothing is compared.
    let mut engine = sample_engine(
        FakeVmBackend {
            screenshot_png: vec![1, 2, 3, 4],
            ..FakeVmBackend::default()
        },
        MemoryAudit::default(),
    );
    let vm = engine.list_vms(&Caller::User).unwrap()[0].vm_id;
    let screen = Arc::new(Mutex::new(FakeScreen::paint(1, 1, |_, _| [0; 3])));
    let mut s = Setup {
        engine,
        screen,
        vm,
        run: RunId::new_v7(),
    };
    s.run = s.start();
    let a = s.default_session();
    let id = OperationId::new_v7();
    let r = s.observe_at(&a, id, None).unwrap();
    assert!(
        matches!(r, ResponseBody::AgentObservation { change: None, .. }),
        "{r:?}"
    );
    let r = s.observe_at(&a, OperationId::new_v7(), Some(id)).unwrap();
    assert!(
        matches!(r, ResponseBody::AgentObservation { change: None, .. }),
        "{r:?}"
    );
    assert_eq!(s.engine.kept_observations(sid(&a)), 0);
}

// ----- through the IPC -------------------------------------------------------

const T: Duration = Duration::from_secs(10);

async fn ok(c: &mut Client, body: Request) -> ResponseBody {
    let name = body.name();
    match tokio::time::timeout(T, c.request(body))
        .await
        .unwrap()
        .unwrap()
    {
        ServerMessage::Response { result, .. } => result,
        other => panic!("{name}: {other:?}"),
    }
}

async fn agent_ok(c: &mut Client, auth: &SessionAuth, call: AgentCall) -> ResponseBody {
    match tokio::time::timeout(
        T,
        c.request(Request::Agent {
            session: auth.clone(),
            call,
        }),
    )
    .await
    .unwrap()
    .unwrap()
    {
        ServerMessage::Response { result, .. } => result,
        ServerMessage::Error {
            error: ReplyError::Operational(e),
            ..
        } => panic!("{e:?}"),
        other => panic!("{other:?}"),
    }
}

/// Observe through the bridge: the reply, the chunked read, and the
/// report: an observation whose image the agent fetched is recorded like a
/// screenshot, one only compared is not.
#[tokio::test(flavor = "multi_thread")]
async fn observe_through_the_ipc_is_recorded_in_the_session_report() {
    let dir = temp_dir("observe-ipc");
    let calls = Calls::default();
    let screen = Arc::new(Mutex::new(FakeScreen::paint(W, H, background)));
    let backend = FakeVmBackend {
        calls: calls.clone(),
        screen: Some(screen.clone()),
        ..FakeVmBackend::default()
    };
    let engine = sample_engine(backend, MemoryAudit::default());
    let mut cfg = ServiceConfig::new(&dir);
    cfg.runtime_dir = Some(dir.join("run"));
    let (handle, ui_cred) = start(cfg, Box::new(engine), Box::new(FakeHost { calls }))
        .await
        .expect("service start");
    let mut u = Client::connect(handle.endpoint()).await.unwrap();
    assert!(matches!(
        u.hello(&ui_cred).await.unwrap(),
        ServerMessage::HelloOk { role: Role::Ui, .. }
    ));
    ok(&mut u, Request::SetAgentAccess { enabled: true }).await;
    let vm = match ok(&mut u, Request::ListVms).await {
        ResponseBody::VmList { vms } => vms[0].vm_id,
        other => panic!("{other:?}"),
    };
    let cred = match ok(&mut u, Request::CreatePairingCredential).await {
        ResponseBody::PairingCredential { credential, .. } => {
            Credential::from_hex(&credential).unwrap()
        }
        other => panic!("{other:?}"),
    };
    let mut a = Client::connect(handle.endpoint()).await.unwrap();
    assert!(matches!(
        a.hello(&cred).await.unwrap(),
        ServerMessage::HelloOk {
            role: Role::Pairing,
            ..
        }
    ));
    let caps: CapabilitySet = [
        Capability::VmList,
        Capability::VmStatus,
        Capability::VmStart,
        Capability::VmScreenshot,
    ]
    .into_iter()
    .collect();
    let request_id = match ok(
        &mut a,
        Request::RequestSession {
            client_name: "observe-agent".into(),
            purpose: "item 18".into(),
            requested_vms: vec![vm],
            requested_capabilities: caps.clone(),
            requested_endpoints: Vec::new(),
        },
    )
    .await
    {
        ResponseBody::SessionRequested { request_id, .. } => request_id,
        other => panic!("{other:?}"),
    };
    a.send(&ClientMessage::Request {
        request_id: 9_000,
        body: Request::AwaitSession { request_id },
    })
    .await
    .unwrap();
    ok(
        &mut u,
        Request::ApproveSession {
            request_id,
            approval: SessionApproval {
                tools: Default::default(),
                vm_id: vm,
                capabilities: caps,
                duration_s: 3600,
                quotas: None,
                lease_ms: None,
                give_input: false,
                network_endpoints: Vec::new(),
            },
        },
    )
    .await;
    let auth = match tokio::time::timeout(T, a.recv()).await.unwrap().unwrap() {
        ServerMessage::Response {
            result:
                ResponseBody::SessionGranted {
                    session_id, token, ..
                },
            ..
        } => SessionAuth { session_id, token },
        other => panic!("{other:?}"),
    };
    let run = match agent_ok(
        &mut a,
        &auth,
        AgentCall::Submit {
            request: VmRequest {
                operation_id: OperationId::new_v7(),
                vm_id: vm,
                expected_run_id: None,
                action: VmAction::Start,
            },
        },
    )
    .await
    {
        ResponseBody::Operation {
            operation: Some(op),
            ..
        } => op.run_id.expect("run"),
        other => panic!("{other:?}"),
    };
    let observe = |id, reference| AgentCall::Observe {
        operation_id: id,
        vm_id: vm,
        expected_run_id: run,
        reference,
    };
    let first = OperationId::new_v7();
    let chunks = match agent_ok(&mut a, &auth, observe(first, None)).await {
        ResponseBody::AgentObservation { chunks, change, .. } => {
            assert_eq!(change, None);
            chunks
        }
        other => panic!("{other:?}"),
    };
    let mut bytes = Vec::new();
    for index in 0..chunks {
        match agent_ok(
            &mut a,
            &auth,
            AgentCall::ScreenshotChunk {
                operation_id: first,
                index,
            },
        )
        .await
        {
            ResponseBody::ScreenshotChunk { data, .. } => {
                bytes.extend(base64_decode(&data).unwrap());
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(bytes, screen.lock().unwrap().png);
    *screen.lock().unwrap() = FakeScreen::paint(
        W,
        H,
        with_rect(ScreenRegion {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        }),
    );
    match agent_ok(&mut a, &auth, observe(OperationId::new_v7(), Some(first))).await {
        ResponseBody::AgentObservation { change, .. } => {
            let c = change.unwrap();
            assert_eq!(c.reference, first);
            assert_eq!(c.changed_tiles, 1);
            assert_eq!(
                c.region,
                Some(ScreenRegion {
                    x: 0,
                    y: 0,
                    width: 16,
                    height: 16
                })
            );
        }
        other => panic!("{other:?}"),
    }
    match ok(
        &mut u,
        Request::GetSessionReport {
            session_id: auth.session_id,
        },
    )
    .await
    {
        ResponseBody::SessionReport { report } => {
            assert_eq!(
                report.screenshots_retained + report.screenshots_dropped,
                1,
                "{report:?}"
            );
        }
        other => panic!("{other:?}"),
    }
    handle.shutdown().await;
}
