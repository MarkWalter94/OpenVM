//! Product-owned medium, channel endpoints and changing session scopes.
use lightvm_proto::{Capability, RunId, ToolGrant, ToolShare, ToolsConfig, VmId};
use lightvm_service::{
    test_support::temp_dir,
    tools::{Bootstrap, Policy, ToolsRun},
};
use lightvm_tools::{
    protocol::{FileReply, FileRequest, Hello, RelativePath},
    server::FileClient,
};

#[test]
fn bootstrap_hides_host_paths_and_scope_changes_close_existing_channels() {
    let base = std::fs::canonicalize(temp_dir("tools-product")).unwrap();
    for dir in ["private", "journal", "share"] {
        std::fs::create_dir(base.join(dir)).unwrap();
    }
    let share = base.join("share");
    std::fs::write(share.join("fixture.txt"), b"guest-visible").unwrap();
    let config = ToolsConfig {
        enabled: true,
        shares: vec![ToolShare {
            name: "Builds".into(),
            root: share.to_string_lossy().into_owned(),
            writable: false,
        }],
        clipboard: true,
        ..Default::default()
    };
    let vm = VmId::from_unix_millis(1, [1; 10]);
    let run = RunId::from_unix_millis(1, [2; 10]);
    let mut tools = ToolsRun::start(
        vm,
        run,
        &config,
        &base.join("private"),
        &base.join("journal"),
        &[
            ("TOOLS.EXE", b"test-only".to_vec()),
            ("TOOLS.PY", b"test-only".to_vec()),
        ],
    )
    .unwrap();
    let iso = std::fs::read(base.join("private/tools.iso")).unwrap();
    let files = lightvm_fixture::iso9660::read_root(&iso).unwrap();
    let cfg = &files
        .iter()
        .find(|(name, _)| name == "TOOLS.CFG")
        .unwrap()
        .1;
    assert!(!String::from_utf8_lossy(cfg).contains(share.to_str().unwrap()));
    let bootstrap: Bootstrap = serde_json::from_slice(cfg).unwrap();
    let hello = Hello {
        version: bootstrap.version,
        vm: bootstrap.vm,
        run: bootstrap.run,
        credential: bootstrap.credential,
    };
    assert_eq!(
        tools.endpoints()[0].virtual_ip,
        lightvm_service::tools::VIRTUAL_IP
    );
    let read = || FileRequest::Read {
        share: "Builds".into(),
        path: RelativePath::new(vec!["fixture.txt".into()]).unwrap(),
        offset: 0,
        length: 1024,
    };
    let mut client = FileClient::connect(tools.files.address(), &hello).unwrap();
    assert!(
        matches!(client.call(&read()).unwrap(),FileReply::Error { code } if code=="permission_denied")
    );
    tools.apply(Policy::manual(&config));
    assert!(client.call(&read()).is_err());
    let mut client = FileClient::connect(tools.files.address(), &hello).unwrap();
    assert!(matches!(
        client.call(&read()).unwrap(),
        FileReply::Data { .. }
    ));
    tools.apply(Policy {
        capabilities: [Capability::Clipboard].into(),
        grant: ToolGrant::default(),
        expires: None,
    });
    assert!(client.call(&read()).is_err());
    let mut client = FileClient::connect(tools.files.address(), &hello).unwrap();
    assert!(
        matches!(client.call(&read()).unwrap(),FileReply::Error { code } if code=="permission_denied")
    );
    drop(client);
    drop(tools);
    std::fs::remove_dir_all(base).unwrap();
}

// ----- guest inbox uploads through the engine (fake guest Tools) -------------

mod uploads {
    use std::sync::{Arc, Mutex};

    use lightvm_proto::{
        AuditAction, Caller, ErrorCode, OperationId, PublicError, RunId, ToolCall, ToolFileReply,
        ToolFileRequest, ToolRelativePath, ToolReply, ToolsConfig, VmAction, VmId, VmRequest,
    };
    use lightvm_service::engine::VmEngine;
    use lightvm_service::fakes::{
        FakeGuestTools, FakeVmBackend, MemoryAudit, MemoryEngine, sample_config, sample_engine,
    };
    use sha2::Digest;

    struct Setup {
        engine: MemoryEngine,
        guest: Arc<Mutex<FakeGuestTools>>,
        audit: MemoryAudit,
        vm: VmId,
        run: RunId,
    }

    fn setup() -> Setup {
        setup_with(ToolsConfig {
            enabled: true,
            files_transfer: true,
            ..Default::default()
        })
    }

    fn setup_with(tools: ToolsConfig) -> Setup {
        let guest = Arc::new(Mutex::new(FakeGuestTools {
            connected: true,
            ..Default::default()
        }));
        let audit = MemoryAudit::default();
        let backend = FakeVmBackend {
            guest_tools: Some(guest.clone()),
            ..Default::default()
        };
        let mut engine = sample_engine(backend, audit.clone());
        let mut config = sample_config("tools");
        config.tools = tools;
        let vm = engine.create_vm(&Caller::User, config).unwrap().id;
        engine
            .submit(
                &Caller::User,
                VmRequest {
                    operation_id: OperationId::new_v7(),
                    vm_id: vm,
                    expected_run_id: None,
                    action: VmAction::Start,
                },
            )
            .unwrap();
        let run = engine.vm_status(&Caller::User, vm).unwrap().run_id.unwrap();
        Setup {
            engine,
            guest,
            audit,
            vm,
            run,
        }
    }

    fn path(name: &str) -> ToolRelativePath {
        ToolRelativePath::new(vec![name.into()]).unwrap()
    }

    fn hex(bytes: &[u8]) -> String {
        lightvm_tools::protocol::encode(bytes)
    }

    impl Setup {
        fn call(&mut self, call: ToolCall) -> Result<ToolReply, PublicError> {
            self.engine
                .tools_call(&Caller::User, self.vm, self.run, call)
        }
        fn file(&mut self, request: ToolFileRequest) -> Result<ToolReply, PublicError> {
            self.call(ToolCall::File { request })
        }
        fn begin(&mut self, name: &str, data: &[u8], replace: bool) -> Result<String, PublicError> {
            match self.file(ToolFileRequest::Begin {
                replace,
                share: "inbox".into(),
                path: path(name),
                size: data.len() as u64,
                sha256: hex(&sha2::Sha256::digest(data)),
            })? {
                ToolReply::File {
                    reply: ToolFileReply::Transfer { transfer },
                } => Ok(transfer),
                r => panic!("{r:?}"),
            }
        }
        fn write_all(&mut self, transfer: &str, data: &[u8]) -> Result<(), PublicError> {
            for (i, chunk) in data.chunks(64 * 1024).enumerate() {
                let reply = self.file(ToolFileRequest::Write {
                    transfer: transfer.into(),
                    offset: (i * 64 * 1024) as u64,
                    data: hex(chunk),
                })?;
                assert!(matches!(
                    reply,
                    ToolReply::File {
                        reply: ToolFileReply::Ok
                    }
                ));
            }
            Ok(())
        }
        fn commit(&mut self, transfer: &str) -> Result<ToolReply, PublicError> {
            self.file(ToolFileRequest::Commit {
                transfer: transfer.into(),
            })
        }
        fn upload(
            &mut self,
            name: &str,
            data: &[u8],
            replace: bool,
        ) -> Result<ToolReply, PublicError> {
            let t = self.begin(name, data, replace)?;
            self.write_all(&t, data)?;
            self.commit(&t)
        }
        fn reason(e: &PublicError) -> &str {
            e.details
                .as_ref()
                .and_then(|d| d.get("reason"))
                .map_or("", String::as_str)
        }
    }

    #[test]
    fn commit_returns_a_receipt_and_chunks_are_not_audited_one_by_one() {
        let mut s = setup();
        let data: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let before = s.audit.events().len();
        let reply = s.upload("big.bin", &data, false).unwrap();
        let ToolReply::Committed {
            size,
            sha256,
            verified,
        } = reply
        else {
            panic!("{reply:?}")
        };
        assert_eq!(size, data.len() as u64);
        assert_eq!(sha256, hex(&sha2::Sha256::digest(&data)));
        assert!(verified);
        assert_eq!(
            s.guest.lock().unwrap().inbox[&vec!["big.bin".to_string()]],
            data
        );
        // begin and commit: accepted + outcome each; four 64 KiB chunks: none.
        let tools: Vec<_> = s.audit.events()[before..]
            .iter()
            .filter(|e| e.action == AuditAction::ToolsCall)
            .cloned()
            .collect();
        assert_eq!(tools.len(), 4, "{tools:?}");
        let commit = tools.last().unwrap().tools.clone().unwrap();
        assert_eq!(commit.reason.as_deref(), Some("commit"));
        assert_eq!(commit.bytes, Some(data.len() as u64));
        assert_eq!(commit.sha256.as_deref(), Some(sha256.as_str()));
    }

    #[test]
    fn an_existing_target_is_refused_before_begin_unless_replace() {
        let mut s = setup();
        s.guest
            .lock()
            .unwrap()
            .inbox
            .insert(vec!["a.txt".into()], b"old".to_vec());
        let e = s.upload("a.txt", b"new content", false).unwrap_err();
        assert_eq!(e.code, ErrorCode::StateConflict);
        assert_eq!(Setup::reason(&e), "already_exists");
        assert!(!s.guest.lock().unwrap().log.contains(&"begin".to_string()));
        // An old guest ignores replace: the commit is refused, explained.
        let e = s.upload("a.txt", b"new content", true).unwrap_err();
        assert_eq!(Setup::reason(&e), "already_exists");
        assert_eq!(
            e.details.as_ref().unwrap()["guest_code"],
            "file_operation_refused"
        );
        assert!(s.guest.lock().unwrap().transfers.is_empty());
        // A guest that overwrites.
        s.guest.lock().unwrap().honors_replace = true;
        assert!(matches!(
            s.upload("a.txt", b"new content", true).unwrap(),
            ToolReply::Committed { verified: true, .. }
        ));
    }

    #[test]
    fn nested_guest_errors_become_ipc_errors_and_drop_the_upload() {
        let mut s = setup();
        let t = match s
            .file(ToolFileRequest::Begin {
                replace: false,
                share: "inbox".into(),
                path: path("x.bin"),
                size: 3,
                sha256: "0".repeat(64),
            })
            .unwrap()
        {
            ToolReply::File {
                reply: ToolFileReply::Transfer { transfer },
            } => transfer,
            r => panic!("{r:?}"),
        };
        s.write_all(&t, b"abc").unwrap();
        // Wrong declared sha256: the guest refuses the commit.
        let e = s.commit(&t).unwrap_err();
        assert_eq!(e.code, ErrorCode::StateConflict);
        let d = e.details.unwrap();
        assert_eq!(d["guest_code"], "file_operation_refused");
        assert_eq!(d["operation"], "commit");
        // The host forgot it too.
        let e = s.commit(&t).unwrap_err();
        assert_eq!(e.code, ErrorCode::NotFound);
        assert_eq!(Setup::reason(&e), "transfer_unknown");
        // A refused read is an error, not a successful reply.
        let e = s
            .file(ToolFileRequest::Read {
                share: "inbox".into(),
                path: path("missing"),
                offset: 0,
                length: 16,
            })
            .unwrap_err();
        assert_eq!(e.details.unwrap()["operation"], "read");
    }

    #[test]
    fn host_checks_chunks_and_names_the_limits() {
        let mut s = setup();
        let t = s.begin("c.bin", &[1, 2, 3, 4], false).unwrap();
        let e = s
            .file(ToolFileRequest::Write {
                transfer: t.clone(),
                offset: 2,
                data: hex(&[3, 4]),
            })
            .unwrap_err();
        assert_eq!(Setup::reason(&e), "offset_mismatch");
        let e = s
            .file(ToolFileRequest::Write {
                transfer: t.clone(),
                offset: 0,
                data: "00".repeat(65537),
            })
            .unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
        assert!(
            e.message.contains("chunk 65537 bytes above maximum 65536"),
            "{}",
            e.message
        );
        let e = s
            .file(ToolFileRequest::Write {
                transfer: t.clone(),
                offset: 0,
                data: hex(&[0; 5]),
            })
            .unwrap_err();
        assert_eq!(Setup::reason(&e), "size_exceeded");
        let e = s.commit(&t).unwrap_err();
        assert_eq!(Setup::reason(&e), "incomplete");
        // Nothing reached the guest for those.
        assert!(!s.guest.lock().unwrap().log.contains(&"write".to_string()));
        let e = s
            .call(ToolCall::ExecStart {
                command: "x".into(),
                timeout_ms: 3_600_001,
            })
            .unwrap_err();
        assert!(e.message.contains("3600000"), "{}", e.message);
    }

    #[test]
    fn abort_cancels_the_callers_uploads_in_the_guest() {
        let mut s = setup();
        let a = s.begin("a", b"aa", false).unwrap();
        s.begin("b", b"bb", false).unwrap();
        assert_eq!(s.guest.lock().unwrap().transfers.len(), 2);
        assert!(matches!(
            s.call(ToolCall::FileAbort {
                transfer: Some(a.clone())
            })
            .unwrap(),
            ToolReply::Aborted { transfers: 1 }
        ));
        assert!(matches!(
            s.call(ToolCall::FileAbort { transfer: None }).unwrap(),
            ToolReply::Aborted { transfers: 1 }
        ));
        assert!(s.guest.lock().unwrap().transfers.is_empty());
        let e = s
            .call(ToolCall::FileAbort { transfer: Some(a) })
            .unwrap_err();
        assert_eq!(Setup::reason(&e), "transfer_unknown");
    }

    fn ui_act() -> ToolsConfig {
        ToolsConfig {
            enabled: true,
            ui_inspect: true,
            ui_act: true,
            ..Default::default()
        }
    }

    #[test]
    fn type_text_reaches_the_focused_control_and_records_only_its_length() {
        let mut s = setup_with(ui_act());
        let before = s.audit.events().len();
        let text = "Caff\u{e8} \u{1F600}\r\nriga\t";
        assert_eq!(
            s.call(ToolCall::TypeText { text: text.into() }).unwrap(),
            ToolReply::Ok
        );
        assert_eq!(s.guest.lock().unwrap().typed, [text]);
        let events = s.audit.events()[before..].to_vec();
        let last = events
            .iter()
            .rev()
            .find(|e| e.action == AuditAction::ToolsCall)
            .unwrap();
        let detail = last.tools.clone().unwrap();
        assert_eq!(detail.feature, "ui.act");
        assert_eq!(detail.reason.as_deref(), Some("type_text"));
        assert_eq!(detail.bytes, Some(text.len() as u64));
        let json = serde_json::to_string(&events).unwrap();
        assert!(!json.contains("Caff") && !json.contains("riga"), "{json}");
    }

    #[test]
    fn type_text_is_bounded_before_the_guest() {
        // Without ui.act the run's channel gate refuses it (lightvm-tools
        // `type_text_needs_ui_act_and_is_bounded_before_sending`); the fake
        // backend has no gate.
        let mut s = setup_with(ui_act());
        for (text, limit) in [
            (String::new(), "empty"),
            ("a".repeat(4097), "4096"),
            ("a\u{1b}".into(), "control character"),
        ] {
            let e = s.call(ToolCall::TypeText { text }).unwrap_err();
            assert_eq!(e.code, ErrorCode::InvalidArgument, "{e:?}");
            assert!(e.message.contains(limit), "{}", e.message);
        }
        assert!(s.guest.lock().unwrap().typed.is_empty());
    }

    #[test]
    fn a_failed_clock_sync_is_audited_once_per_run() {
        let mut s = setup();
        // The supervisor loop learns the running VMs from the state changes.
        s.engine.state_changes();
        let status = |error: Option<&str>| lightvm_proto::ToolsClockStatus {
            checked_at: lightvm_proto::UtcTimestamp::now(),
            drift_ms: Some(-90_000),
            corrected: false,
            error: error.map(Into::into),
        };
        s.guest.lock().unwrap().clock = Some(status(None));
        s.engine.sync_tools();
        let clock = |s: &Setup| {
            s.audit
                .events()
                .into_iter()
                .filter(|e| e.tools.as_ref().is_some_and(|t| t.feature == "clock_sync"))
                .collect::<Vec<_>>()
        };
        assert!(clock(&s).is_empty());
        s.guest.lock().unwrap().clock = Some(status(Some("tools_disconnected")));
        s.engine.sync_tools();
        assert!(clock(&s).is_empty(), "a lost connection is retried");
        s.guest.lock().unwrap().clock = Some(status(Some("clock_denied")));
        for _ in 0..3 {
            s.engine.sync_tools();
        }
        let events = clock(&s);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].actor, lightvm_proto::Actor::System);
        assert_eq!(events[0].outcome, lightvm_proto::AuditOutcome::Failed);
        assert_eq!(events[0].run_id, Some(s.run));
        assert_eq!(
            events[0].tools.as_ref().unwrap().reason.as_deref(),
            Some("clock_denied")
        );
    }

    #[test]
    fn reset_drops_every_upload_without_a_guest_reboot() {
        let mut s = setup();
        let t = s.begin("r.bin", b"data", false).unwrap();
        assert_eq!(s.call(ToolCall::ToolsReset).unwrap(), ToolReply::Ok);
        assert_eq!(s.guest.lock().unwrap().resets, 1);
        let e = s.write_all(&t, b"data").unwrap_err();
        assert_eq!(Setup::reason(&e), "transfer_unknown");
        // The name is free again.
        assert!(matches!(
            s.upload("r.bin", b"data", false).unwrap(),
            ToolReply::Committed { .. }
        ));
    }

    #[test]
    fn idle_uploads_expire_and_reconnects_forget_them() {
        let mut s = setup();
        s.engine
            .set_tools_transfer_idle(std::time::Duration::from_millis(1));
        s.begin("idle.bin", b"data", false).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        s.engine.sync_tools();
        assert!(s.guest.lock().unwrap().transfers.is_empty());
        assert!(s.guest.lock().unwrap().log.contains(&"cancel".to_string()));
        assert!(s.audit.events().iter().any(|e| {
            e.tools
                .as_ref()
                .is_some_and(|t| t.reason.as_deref() == Some("expired"))
        }));
        s.engine
            .set_tools_transfer_idle(std::time::Duration::from_secs(120));
        let t = s.begin("gone.bin", b"data", false).unwrap();
        s.guest.lock().unwrap().generation += 1;
        let e = s.write_all(&t, b"data").unwrap_err();
        assert_eq!(Setup::reason(&e), "transfer_unknown");
    }

    #[test]
    fn a_disconnect_fails_at_once_and_a_lost_commit_is_detected() {
        let mut s = setup();
        let t = s.begin("d.bin", b"data", false).unwrap();
        s.guest.lock().unwrap().connected = false;
        let e = s.write_all(&t, b"data").unwrap_err();
        assert_eq!(e.code, ErrorCode::StateConflict);
        assert_eq!(Setup::reason(&e), "tools_disconnected");
        s.guest.lock().unwrap().connected = true;
        let e = s.write_all(&t, b"data").unwrap_err();
        assert_eq!(Setup::reason(&e), "transfer_unknown");
        s.guest.lock().unwrap().lose_commits = true;
        let e = s.upload("lost.bin", b"data", false).unwrap_err();
        assert_eq!(Setup::reason(&e), "commit_not_visible");
    }

    #[test]
    fn inbox_listing_and_reading_are_allowed() {
        let mut s = setup();
        s.upload("seen.txt", b"hello", false).unwrap();
        match s
            .file(ToolFileRequest::List {
                share: "inbox".into(),
                path: ToolRelativePath::new(vec![]).unwrap(),
            })
            .unwrap()
        {
            ToolReply::File {
                reply: ToolFileReply::Entries { entries },
            } => assert!(entries.iter().any(|e| e.name == "seen.txt" && e.size == 5)),
            r => panic!("{r:?}"),
        }
        assert!(matches!(
            s.file(ToolFileRequest::Read {
                share: "inbox".into(),
                path: path("seen.txt"),
                offset: 0,
                length: 65536,
            })
            .unwrap(),
            ToolReply::File {
                reply: ToolFileReply::Data { eof: true, .. }
            }
        ));
    }
}
