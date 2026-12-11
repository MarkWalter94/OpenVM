//! Serde round-trips and validations of the public types.

use std::collections::BTreeSet;

use lightvm_proto::*;
use proptest::prelude::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;

fn rt<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(v: &T) {
    let s = serde_json::to_string(v).expect("serialization");
    let back: T = serde_json::from_str(&s).expect("deserialization");
    assert_eq!(&back, v, "round-trip of {s}");
}

fn ts(ms: i64) -> UtcTimestamp {
    UtcTimestamp::from_unix_millis(ms).unwrap()
}

fn vm(n: u8) -> VmId {
    VmId::from_unix_millis(1_760_000_000_000, [n; 10])
}

fn sample_config() -> VmConfig {
    VmConfig {
        tools: Default::default(),
        name: VmName::parse("ubuntu-lts 24.04").unwrap(),
        guest_os: GuestOs::UbuntuLtsX86_64,
        vcpus: 2,
        memory_mib: 4096,
        disk_gib: 40,
        network: NetworkProfile::Offline,
        endpoints: Vec::new(),
        install_media: Some(MediaId::from_unix_millis(1, [1; 10])),
        data_media: None,
        firmware: Firmware::Uefi,
        limits: Default::default(),
        imported: None,
    }
}

/// ADR-0030: an imported configuration round-trips, an older one (without
/// the field) still reads, unknown fields stay refused, and the imported
/// hardware is checked against the guest and the vCPUs.
#[test]
fn imported_hardware_roundtrip_and_checks() {
    use lightvm_proto::{
        DiskController, DisplayAdapter, GuestArch, ImportSource, ImportedHardware,
    };
    let mut c = sample_config();
    let json = serde_json::to_value(&c).unwrap();
    assert!(json.get("imported").is_none(), "absent when None: {json}");
    let hw = ImportedHardware {
        source: ImportSource::Vmware,
        arch: GuestArch::X86_64,
        disk_controller: DiskController::Pvscsi,
        display: DisplayAdapter::Standard,
        cores_per_socket: Some(2),
        storage_driver_preparation: false,
    };
    c.vcpus = 4;
    c.imported = Some(hw);
    let back: VmConfig = serde_json::from_value(serde_json::to_value(&c).unwrap()).unwrap();
    assert_eq!(back, c);
    assert!(hw.validate(GuestOs::OtherLinuxX86_64, 4).is_ok());
    assert!(
        hw.validate(GuestOs::OtherLinuxX86_64, 3).is_err(),
        "2 does not divide 3"
    );
    let svga = ImportedHardware {
        display: DisplayAdapter::VmwareSvga,
        ..hw
    };
    assert!(svga.validate(GuestOs::OtherLinuxX86_64, 4).is_err());
    assert!(svga.validate(GuestOs::Windows7, 4).is_ok());
    let virtio = ImportedHardware {
        disk_controller: DiskController::Virtio,
        ..hw
    };
    assert!(virtio.validate(GuestOs::Windows10, 4).is_err());
    let ahci = ImportedHardware {
        disk_controller: DiskController::Ahci,
        ..hw
    };
    assert!(ahci.validate(GuestOs::WindowsXp, 4).is_err());
    let mut bad = serde_json::to_value(&c).unwrap();
    bad["imported"]["unknown"] = serde_json::json!(1);
    assert!(serde_json::from_value::<VmConfig>(bad).is_err());
}

#[test]
fn ids_roundtrip_and_reject_non_v7() {
    let id = vm(7);
    let s = id.to_string();
    assert_eq!(s.len(), 36);
    assert_eq!(s.parse::<VmId>().unwrap(), id);
    assert_eq!(serde_json::to_value(id).unwrap(), json!(s));
    assert_eq!(VmId::from_bytes(id.to_bytes()).unwrap(), id);
    // v4 and nil rejected; non-canonical forms rejected.
    assert_eq!(
        "550e8400-e29b-41d4-a716-446655440000".parse::<VmId>(),
        Err(IdParseError::NotVersion7)
    );
    assert!(
        "00000000-0000-0000-0000-000000000000"
            .parse::<RunId>()
            .is_err()
    );
    assert!(format!("{{{s}}}").parse::<VmId>().is_err());
    assert!(s.replace('-', "").parse::<VmId>().is_err());
    assert!(serde_json::from_value::<VmId>(json!("../etc/passwd")).is_err());
    // IDs are ordered by creation instant.
    assert!(VmId::from_unix_millis(1, [0xff; 10]) < VmId::from_unix_millis(2, [0; 10]));
}

#[test]
fn timestamp_roundtrip_is_millisecond_utc() {
    let t = ts(1_760_004_000_123);
    assert_eq!(t.to_string(), "2025-10-09T10:00:00.123Z");
    rt(&t);
    let parsed: UtcTimestamp = "2025-10-09T12:00:00.123456+02:00".parse().unwrap();
    assert_eq!(parsed, t, "offset converted to UTC, truncated to ms");
    assert!("2025-10-09 10:00:00".parse::<UtcTimestamp>().is_err());
    assert_eq!(
        t.checked_add_millis(877).unwrap().as_unix_millis(),
        1_760_004_001_000
    );
}

#[test]
fn models_roundtrip() {
    let cfg = sample_config();
    rt(&cfg);
    rt(&VmRecord {
        id: vm(1),
        config: cfg.clone(),
        config_revision: 3,
        persisted_state: VmState::Stopped,
        created_at: ts(0),
    });
    let media = MediaRecord {
        id: MediaId::from_unix_millis(5, [5; 10]),
        kind: MediaKind::DataIso,
        sha256: Sha256Digest::from_bytes([0xab; 32]),
        size_bytes: 1 << 30,
        declared_origin: Label::parse("ISO produced by the user").unwrap(),
        approved_at: ts(10),
        detected_guest: None,
        location: None,
        missing: false,
    };
    rt(&media);
    // The optional fields are omitted when empty: records of a supervisor
    // that predates them still read.
    let text = serde_json::to_string(&media).unwrap();
    assert!(
        !text.contains("location") && !text.contains("missing"),
        "{text}"
    );
    rt(&MediaEntry {
        record: media.clone(),
        location: MediaLocation::Managed(ManagedRelPath::parse("media/0192-abc.iso").unwrap()),
        file_identity: Some(FileIdentity {
            volume: 7,
            file_id: [3; 16],
        }),
    });
    let referenced = MediaRecord {
        location: Some("C:\\ISO\\ubuntu.iso".into()),
        missing: true,
        ..media
    };
    rt(&referenced);
    let entry = MediaEntry {
        record: referenced,
        location: MediaLocation::Referenced("C:\\ISO\\ubuntu.iso".into()),
        file_identity: None,
    };
    rt(&entry);
    assert_eq!(
        entry.location.file_name().as_deref(),
        Some(if cfg!(windows) {
            "ubuntu.iso"
        } else {
            "C:\\ISO\\ubuntu.iso"
        })
    );
    rt(&BaselineRecord {
        id: BaselineId::from_unix_millis(9, [9; 10]),
        vm_id: vm(1),
        config_revision: 3,
        origin: BaselineOrigin::CleanShutdown,
        disk_sha256: Sha256Digest::from_bytes([1; 32]),
        firmware_sha256: Some(Sha256Digest::from_bytes([2; 32])),
        protected: true,
        label: None,
        created_at: ts(20),
    });
    rt(&RunRecord {
        id: RunId::from_unix_millis(30, [0; 10]),
        vm_id: vm(1),
        config_revision: 3,
        baseline_id: None,
        started_at: ts(30),
        ended_at: Some(ts(40)),
        end_reason: Some(RunEndReason::EmergencyStop),
    });
    rt(&OperationRecord {
        id: OperationId::from_unix_millis(31, [0; 10]),
        vm_id: vm(1),
        run_id: None,
        session_id: Some(SessionId::from_unix_millis(1, [1; 10])),
        kind: OperationKind::Start,
        status: OperationStatus::Discarded,
        error: Some(ErrorCode::PermissionDenied),
        error_message: Some("refused".into()),
        requested_at: ts(31),
        updated_at: ts(32),
    });
    rt(&Screenshot {
        vm_id: vm(1),
        run_id: RunId::from_unix_millis(30, [0; 10]),
        geometry: DisplayGeometry::new(1280, 800).unwrap(),
        format: ImageFormat::Png,
        sha256: Sha256Digest::from_bytes([4; 32]),
        byte_len: 33_223,
        captured_at: ts(50),
    });
    rt(&ResourceLimits::MVP_DEFAULT);
    rt(&AuditEvent {
        tools: None,
        seq: 1,
        at: ts(1),
        actor: Actor::User,
        action: AuditAction::VmCreate,
        outcome: AuditOutcome::Succeeded,
        vm_id: Some(vm(1)),
        run_id: None,
        operation_id: None,
        session_id: None,
        capability: None,
        error: None,
        termination: None,
        network: None,
    });
}

#[test]
fn config_rejects_unknown_fields_and_network_modes() {
    let mut v = serde_json::to_value(sample_config()).unwrap();
    // ADR-0033: three modes, nothing else.
    for ok in ["offline", "nat", "endpoints"] {
        v["network"] = json!(ok);
        assert!(
            serde_json::from_value::<VmConfig>(v.clone()).is_ok(),
            "{ok}"
        );
    }
    v["network"] = json!("bridged");
    assert!(serde_json::from_value::<VmConfig>(v.clone()).is_err());
    v["network"] = json!("endpoints");
    v["endpoints"] = json!([{"name": "sql.lan", "host": "127.0.0.1", "port": 1433,
        "virtual_ip": "10.0.2.101"}]);
    let c: VmConfig = serde_json::from_value(v.clone()).unwrap();
    assert_eq!(c.endpoints[0].port, 1433);
    validate_network(c.network, &c.endpoints).unwrap();
    v["endpoints"][0]["hostfwd"] = json!("tcp::1-:2");
    assert!(serde_json::from_value::<VmConfig>(v.clone()).is_err());
    v.as_object_mut().unwrap().remove("endpoints");
    v["network"] = json!("offline");
    v["qemu_args"] = json!("-drive file=/etc/shadow");
    assert!(
        serde_json::from_value::<VmConfig>(v).is_err(),
        "unknown fields rejected"
    );
}

#[test]
fn network_endpoint_validation() {
    use std::net::Ipv4Addr;
    let ep = |name: &str, host: &str, port: u16, ip: [u8; 4]| NetworkEndpoint {
        name: name.into(),
        host: host.into(),
        port,
        virtual_ip: Ipv4Addr::from(ip),
        aliases: Vec::new(),
    };
    let good = vec![
        ep("sql.lan", "sqlserver.corp.example", 1433, [10, 0, 2, 100]),
        ep("wcf", "127.0.0.1", 8733, [10, 0, 2, 101]),
        ep("v6", "::1", 80, [10, 0, 2, 102]),
    ];
    validate_network(NetworkProfile::Endpoints, &good).unwrap();
    validate_network(NetworkProfile::Offline, &[]).unwrap();
    assert!(validate_network(NetworkProfile::Endpoints, &[]).is_err());
    assert_eq!(next_endpoint_ip(&good), Some(Ipv4Addr::new(10, 0, 2, 103)));
    let bad = [
        ep("*.lan", "h", 1, [10, 0, 2, 100]),
        ep("sql", "*.corp", 1, [10, 0, 2, 100]),
        ep("sql", "h", 0, [10, 0, 2, 100]),
        ep("sql", "", 1, [10, 0, 2, 100]),
        ep("sql", " h", 1, [10, 0, 2, 100]),
        ep("sql", "http://h", 1, [10, 0, 2, 100]),
        ep("sql", "0.0.0.0", 1, [10, 0, 2, 100]),
        ep("sql", "h", 1, [10, 0, 2, 15]),
        ep("sql", "h", 1, [10, 0, 2, 2]),
        ep("sql", "h", 1, [192, 168, 1, 1]),
        ep("10.0.2.5", "h", 1, [10, 0, 2, 100]),
        ep("x.lightvm.internal", "h", 1, [10, 0, 2, 100]),
        ep("bad name", "h", 1, [10, 0, 2, 100]),
    ];
    for b in bad {
        assert!(
            validate_network(NetworkProfile::Endpoints, std::slice::from_ref(&b)).is_err(),
            "{b:?}"
        );
    }
    let dup_name = vec![
        ep("SQL", "a", 1, [10, 0, 2, 100]),
        ep("sql", "b", 2, [10, 0, 2, 101]),
    ];
    assert!(validate_network(NetworkProfile::Endpoints, &dup_name).is_err());
    let dup_addr = vec![
        ep("a", "a", 1, [10, 0, 2, 100]),
        ep("b", "b", 1, [10, 0, 2, 100]),
    ];
    assert!(validate_network(NetworkProfile::Endpoints, &dup_addr).is_err());
    let many: Vec<NetworkEndpoint> = (0..33u8)
        .map(|i| ep(&format!("e{i}"), "h", 1, [10, 0, 2, 100 + i]))
        .collect();
    assert!(validate_network(NetworkProfile::Endpoints, &many).is_err());
    // Filtered Internet: exact DNS names only (name = host), TCP 80/443.
    let filtered = NetworkProfile::FilteredInternet;
    let web = vec![
        ep("www.example.com", "www.example.com", 443, [10, 0, 2, 100]),
        ep("Example.org", "example.org.", 80, [10, 0, 2, 101]),
    ];
    validate_network(filtered, &web).unwrap();
    assert!(validate_network(filtered, &[]).is_err());
    for b in [
        ep("www.example.com", "www.example.com", 22, [10, 0, 2, 100]),
        ep("www.example.com", "other.example.com", 443, [10, 0, 2, 100]),
        ep("web", "93.184.215.14", 443, [10, 0, 2, 100]),
        ep("localhost", "localhost", 80, [10, 0, 2, 100]),
        ep("sql.lan", "sqlserver.corp.example", 1433, [10, 0, 2, 100]),
    ] {
        assert!(
            validate_network(filtered, std::slice::from_ref(&b)).is_err(),
            "{b:?}"
        );
    }
}

#[test]
fn network_endpoint_aliases() {
    use std::net::Ipv4Addr;
    let ep = |name: &str, aliases: &[&str], last: u8| NetworkEndpoint {
        name: name.into(),
        host: "127.0.0.1".into(),
        port: 14330,
        virtual_ip: Ipv4Addr::new(10, 0, 2, last),
        aliases: aliases.iter().map(|a| (*a).to_owned()).collect(),
    };
    let mode = NetworkProfile::Endpoints;
    let good = vec![
        ep("sqlhost", &["PC-MORTALI", "sqlalias.corp"], 100),
        ep("wcf", &[], 101),
    ];
    validate_network(mode, &good).unwrap();
    assert_eq!(
        good[0].guest_names().collect::<Vec<_>>(),
        ["sqlhost", "pc-mortali", "sqlalias.corp"]
    );
    // Additive field: absent when empty, older JSON without it accepted.
    let v = serde_json::to_value(&good[1]).unwrap();
    assert!(v.get("aliases").is_none(), "{v}");
    assert_eq!(
        serde_json::from_value::<NetworkEndpoint>(v).unwrap(),
        good[1]
    );
    let v = serde_json::to_value(&good[0]).unwrap();
    assert_eq!(v["aliases"], json!(["PC-MORTALI", "sqlalias.corp"]));
    let nine = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];
    for bad in [
        vec![ep("sql", &["*.lan"], 100)],
        vec![ep("sql", &["bad name"], 100)],
        vec![ep("sql", &["under_score"], 100)],
        vec![ep("sql", &["10.0.2.5"], 100)],
        vec![ep("sql", &["x.lightvm.internal"], 100)],
        vec![ep("sql", &[""], 100)],
        // Unique among the names and aliases of the VM, without regard to case.
        vec![ep("sql", &["SQL"], 100)],
        vec![ep("sql", &["a", "A."], 100)],
        vec![ep("sql", &["wcf"], 100), ep("WCF", &[], 101)],
        vec![ep("sql", &["x"], 100), ep("wcf", &["X"], 101)],
        vec![ep("sql", &nine, 100)],
    ] {
        let e = validate_network(mode, &bad).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument, "{bad:?}");
    }
    let e = validate_network(mode, &[ep("sql", &nine, 100)]).unwrap_err();
    assert!(e.message.contains("at most 8 aliases"), "{}", e.message);
    let e = validate_network(mode, &[ep("sql", &["x"], 100), ep("wcf", &["X"], 101)]).unwrap_err();
    assert!(
        e.message.contains("alias `X` of endpoint `wcf` repeated"),
        "{}",
        e.message
    );
    // Filtered Internet keeps exact names: no aliases.
    let mut web = ep("www.example.com", &["web"], 100);
    web.host = "www.example.com".into();
    web.port = 443;
    assert!(validate_network(NetworkProfile::FilteredInternet, &[web]).is_err());
}

#[test]
fn refused_summary_text_and_roundtrip() {
    let at = UtcTimestamp::from_unix_millis(1_000).unwrap();
    let mut s = NetworkRefusedSummary {
        attempts: 3,
        destinations: vec![RefusedDestination {
            ip: std::net::Ipv4Addr::new(10, 0, 2, 50),
            port: 445,
            transport: NetTransport::Tcp,
            reason: "not_an_endpoint".into(),
            count: 3,
            first_at: at,
            last_at: at,
        }],
        dns_queries: 1,
        dns_names: vec![RefusedDnsName {
            name: "wpad.lightvm.internal".into(),
            count: 1,
            first_at: at,
            last_at: at,
        }],
        ..NetworkRefusedSummary::default()
    };
    rt(&s);
    assert_eq!(
        s.text(),
        "3 refused attempts to 1 destination, 1 refused DNS query"
    );
    s.other_attempts = 2;
    assert!(
        s.text().contains("more than 1 destinations"),
        "{}",
        s.text()
    );
    let v = serde_json::to_value(&s).unwrap();
    assert_eq!(v["destinations"][0]["transport"], json!("tcp"));
    let audit = NetworkAudit {
        refused: Some(s),
        ..NetworkAudit::default()
    };
    rt(&audit);
    assert!(
        serde_json::to_value(NetworkAudit::default())
            .unwrap()
            .get("refused")
            .is_none()
    );
}

#[test]
fn session_types_roundtrip() {
    let sid = SessionId::from_unix_millis(1, [1; 10]);
    let grant = Grant {
        tools: Default::default(),
        id: GrantId::from_unix_millis(1, [2; 10]),
        session_id: sid,
        vm_allowlist: BTreeSet::from([vm(1)]),
        capabilities: BTreeSet::from([Capability::VmScreenshot, Capability::VmInput]),
        expires_at: ts(60_000),
        quotas: Quotas::UNBOUNDED,
        policy_revision: PolicyRevision(4),
        network_endpoints: BTreeSet::new(),
    };
    rt(&grant);
    let v = serde_json::to_value(&grant).unwrap();
    assert_eq!(v["capabilities"], json!(["vm.screenshot", "vm.input"]));
    rt(&Lease::new(sid, ts(0), 10_000).unwrap());
    for cause in [
        TerminationCause::LeaseExpired,
        TerminationCause::EmergencyStop,
    ] {
        rt(&cause);
    }
    let outcomes: Vec<_> = [
        TestOutcome::Passed,
        TestOutcome::Failed,
        TestOutcome::Inconclusive,
        TestOutcome::Cancelled,
        TestOutcome::TimedOut,
        TestOutcome::InfrastructureError,
    ]
    .iter()
    .map(|o| serde_json::to_value(o).unwrap())
    .collect();
    assert_eq!(
        outcomes,
        [
            json!("passed"),
            json!("failed"),
            json!("inconclusive"),
            json!("cancelled"),
            json!("timed_out"),
            json!("infrastructure_error")
        ]
    );
    let caps: Vec<_> = Capability::ALL.iter().map(|c| c.as_str()).collect();
    assert_eq!(
        caps,
        [
            "share.read",
            "share.write",
            "clipboard",
            "files.transfer",
            "usb",
            "ui.inspect",
            "ui.act",
            "guest.exec",
            "vm.list",
            "vm.status",
            "vm.start",
            "vm.stop",
            "vm.reset",
            "vm.screenshot",
            "vm.input",
            "vm.snapshot",
            "vm.restore",
            "vm.logs",
            "network.endpoints"
        ]
    );
}

#[test]
fn lease_limit_is_ten_seconds() {
    let sid = SessionId::from_unix_millis(1, [1; 10]);
    assert!(Lease::new(sid, ts(0), 10_001).is_err());
    assert!(Lease::new(sid, ts(0), 0).is_err());
    assert!(Lease::new(sid, ts(0), -5).is_err());
    let l = Lease::new(sid, ts(0), 10_000).unwrap();
    assert!(l.is_valid_at(ts(9_999)));
    assert!(!l.is_valid_at(ts(10_000)));
    // A deserialized lease with a duration over the limit is never valid.
    let forged = Lease {
        session_id: sid,
        renewed_at: ts(0),
        expires_at: ts(60_000),
    };
    assert!(!forged.is_valid_at(ts(1)));
}

#[test]
fn session_token_is_redacted() {
    let t = SessionToken::from_bytes([0x5a; 32]);
    assert_eq!(format!("{t:?}"), "SessionToken(<redacted>)");
    rt(&t);
    assert!(t.ct_eq(&SessionToken::from_bytes([0x5a; 32])));
    assert!(!t.ct_eq(&SessionToken::from_bytes([0x5b; 32])));
    let caller = Caller::Agent {
        session_id: SessionId::from_unix_millis(1, [1; 10]),
        token: Some(t),
    };
    assert!(!format!("{caller:?}").contains("5a5a"));
    assert!(!format!("{caller:?}").contains("90, 90"));
}

#[test]
fn request_and_input_roundtrip() {
    let geometry = DisplayGeometry::new(1280, 800).unwrap();
    let run = RunId::from_unix_millis(30, [0; 10]);
    let req = VmRequest {
        operation_id: OperationId::from_unix_millis(40, [0; 10]),
        vm_id: vm(1),
        expected_run_id: Some(run),
        action: VmAction::Input(InputBatch {
            vm_id: vm(1),
            run_id: run,
            geometry,
            events: vec![
                InputEvent::PointerMove(PointerMove::from_pixels(1279, 0, geometry).unwrap()),
                InputEvent::PointerButton(PointerButton {
                    button: MouseButton::Left,
                    down: true,
                }),
                InputEvent::Key(KeyAction {
                    qcode: QCode::parse("ret").unwrap(),
                    down: true,
                }),
            ],
        }),
    };
    rt(&req);
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(v["action"]["type"], json!("input"));
    rt(&VmRequest {
        action: VmAction::Start,
        expected_run_id: None,
        ..req
    });
}

#[test]
fn pointer_scaling_matches_qemu() {
    let g = DisplayGeometry::new(1280, 800).unwrap();
    assert_eq!(
        PointerMove::from_pixels(0, 0, g).unwrap(),
        PointerMove { x: 0, y: 0 }
    );
    assert_eq!(
        PointerMove::from_pixels(1279, 799, g).unwrap(),
        PointerMove { x: 32767, y: 32767 }
    );
    assert_eq!(
        u32::from(PointerMove::from_pixels(640, 400, g).unwrap().x),
        640 * 32767 / 1279
    );
    assert!(PointerMove::from_pixels(1280, 0, g).is_err());
    assert!(PointerMove::new(32768, 0).is_err());
    let bad: PointerMove = serde_json::from_value(json!({"x": 40000, "y": 1})).unwrap();
    assert!(
        bad.validate().is_err(),
        "range checked after deserialization"
    );
    assert!(DisplayGeometry::new(0, 10).is_err());
    assert!(DisplayGeometry::new(8193, 10).is_err());
}

#[test]
fn text_validation_rejects_host_paths() {
    for bad in [
        "",
        "../x",
        "a/../b",
        "/abs",
        "C:/x",
        "C:x",
        "\\\\server\\share",
        "\\\\?\\C:\\x",
        "\\\\.\\PhysicalDrive0",
        "a\\b",
        "file.iso:stream",
        "CON",
        "nul.iso",
        "com1",
        "LPT9.txt",
        ".hidden",
        "trail.",
        "a//b",
        "a/b/c/d/e",
        "space in name",
    ] {
        assert!(ManagedRelPath::parse(bad).is_err(), "accepted: {bad:?}");
    }
    for good in ["media/x.iso", "vms/0192/disk.qcow2", "com10.iso", "console"] {
        assert!(ManagedRelPath::parse(good).is_ok(), "rejected: {good:?}");
    }
    let long = "x".repeat(65);
    for bad in [
        "",
        " x",
        "x ",
        ".",
        "..",
        "-rf",
        "a/b",
        "a\\b",
        "C:",
        "x\u{0}",
        long.as_str(),
    ] {
        assert!(VmName::parse(bad).is_err(), "name accepted: {bad:?}");
    }
    assert!(VmName::parse("Ubuntu 24.04_test-1").is_ok());
    assert!(Label::parse("line\nbreak").is_err());
    assert!(Label::parse("\u{1b}[31mred").is_err());
    assert!(QCode::parse("ret").is_ok());
    assert!(QCode::parse("Ret").is_err());
    assert!(QCode::parse("a b").is_err());
    assert!(Sha256Digest::parse_hex(&"A".repeat(64)).is_err());
    assert!(Sha256Digest::parse_hex(&"a".repeat(63)).is_err());
}

#[test]
fn vm_state_table_is_frozen() {
    use VmState::*;
    let expected: [(VmState, &[VmState]); 6] = [
        (Stopped, &[Starting]),
        (Starting, &[Running, Stopping, Failed, Recovering]),
        (Running, &[Stopping, Failed, Recovering]),
        (Stopping, &[Stopped, Failed, Recovering]),
        (Failed, &[Recovering]),
        (Recovering, &[Stopped, Failed]),
    ];
    for (from, to) in expected {
        assert_eq!(from.allowed_transitions(), to, "{from}");
    }
    let names: Vec<_> = VmState::ALL
        .iter()
        .map(|s| serde_json::to_value(s).unwrap())
        .collect();
    assert_eq!(
        names,
        [
            json!("stopped"),
            json!("starting"),
            json!("running"),
            json!("stopping"),
            json!("failed"),
            json!("recovering")
        ]
    );
}

fn any_state() -> impl Strategy<Value = VmState> {
    prop::sample::select(VmState::ALL.to_vec())
}

fn quotas_from(a: [u32; 4], s: u64) -> Quotas {
    Quotas {
        max_operations: a[0],
        max_input_events: a[1],
        max_screenshots: a[2],
        max_screenshot_bytes: s,
        max_queued_operations: a[3],
    }
}

proptest! {
    #[test]
    fn prop_ids_roundtrip(ms in 0u64..(1u64 << 48), rand in any::<[u8; 10]>()) {
        let id = OperationId::from_unix_millis(ms, rand);
        prop_assert_eq!(id.to_string().parse::<OperationId>().unwrap(), id);
        let json = serde_json::to_string(&id).unwrap();
        prop_assert_eq!(serde_json::from_str::<OperationId>(&json).unwrap(), id);
    }

    #[test]
    fn prop_timestamp_roundtrip(ms in -62_000_000_000_000i64..250_000_000_000_000i64) {
        let t = UtcTimestamp::from_unix_millis(ms).unwrap();
        let s = serde_json::to_string(&t).unwrap();
        let back: UtcTimestamp = serde_json::from_str(&s).unwrap();
        prop_assert_eq!(back.as_unix_millis(), ms);
    }

    #[test]
    fn prop_sha256_hex_roundtrip(bytes in any::<[u8; 32]>()) {
        let d = Sha256Digest::from_bytes(bytes);
        prop_assert_eq!(Sha256Digest::parse_hex(&d.to_hex()).unwrap(), d);
    }

    /// No string accepted as a managed path contains dangerous separators or components.
    #[test]
    fn prop_managed_path_never_escapes(s in "[a-zA-Z0-9./\\\\:_ -]{0,40}") {
        if let Ok(p) = ManagedRelPath::parse(s.clone()) {
            let p = p.as_str();
            prop_assert!(!p.starts_with('/'));
            prop_assert!(!p.contains('\\') && !p.contains(':'));
            prop_assert!(p.split('/').all(|c| !c.is_empty() && c != ".." && c != "."));
        }
    }

    #[test]
    fn prop_pointer_from_pixels_in_range(w in 1u32..=8192, h in 1u32..=8192, px in any::<u32>(), py in any::<u32>()) {
        let g = DisplayGeometry::new(w, h).unwrap();
        let p = PointerMove::from_pixels(px % w, py % h, g).unwrap();
        prop_assert!(p.x <= ABS_AXIS_MAX && p.y <= ABS_AXIS_MAX);
    }

    /// Transitions are not reflexive; `stopped` is reached only from `stopping`
    /// or `recovering`; `running` only from `starting`.
    #[test]
    fn prop_transition_table_invariants(a in any_state(), b in any_state()) {
        if a.can_transition_to(b) {
            prop_assert_ne!(a, b);
            if b == VmState::Stopped {
                prop_assert!(matches!(a, VmState::Stopping | VmState::Recovering));
            }
            if b == VmState::Running {
                prop_assert_eq!(a, VmState::Starting);
            }
        }
    }

    #[test]
    fn prop_quotas_intersection_is_lower_bound(a in any::<[u32; 4]>(), b in any::<[u32; 4]>(), sa in any::<u64>(), sb in any::<u64>()) {
        let qa = quotas_from(a, sa);
        let qb = quotas_from(b, sb);
        let i = qa.intersect(&qb);
        prop_assert!(i.is_within(&qa) && i.is_within(&qb));
        prop_assert_eq!(i, qb.intersect(&qa));
    }
}
