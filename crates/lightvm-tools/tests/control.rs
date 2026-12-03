use lightvm_tools::{
    control::{Command, ControlServer, Reply, Request, Response},
    policy::{Feature, Gate, Grant, Secret},
    protocol::{self, Hello},
};
use std::{
    net::TcpStream,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

fn setup() -> (Arc<ControlServer>, Gate, Hello) {
    let secret = Secret::generate().unwrap();
    let hello = Hello {
        version: 1,
        vm: "vm".into(),
        run: "run".into(),
        credential: secret.export(),
    };
    let gate = Gate::new(Grant {
        features: [
            Feature::Clipboard,
            Feature::UiInspect,
            Feature::FilesTransfer,
        ]
        .into(),
        ..Grant::default()
    });
    let server =
        ControlServer::start(hello.vm.clone(), hello.run.clone(), secret, gate.clone()).unwrap();
    (Arc::new(server), gate, hello)
}
fn connect(server: &ControlServer, hello: &Hello) -> TcpStream {
    let mut stream = TcpStream::connect(server.address()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    protocol::write(&mut stream, hello).unwrap();
    let _: lightvm_tools::server::Welcome = protocol::read(&mut stream).unwrap().unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while !server.connected() {
        assert!(Instant::now() < until);
        std::thread::yield_now();
    }
    stream
}

#[test]
fn idle_guest_disconnect_allows_reauthentication_without_a_failed_rpc() {
    let (server, _gate, hello) = setup();
    let first = connect(&server, &hello);
    drop(first);
    let until = Instant::now() + Duration::from_secs(2);
    while server.connected() {
        assert!(
            Instant::now() < until,
            "stale idle connection was not noticed"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut second = connect(&server, &hello);
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut second).unwrap().unwrap();
        protocol::write(
            &mut second,
            &Response {
                id: request.id,
                reply: Reply::Clipboard {
                    text: "reconnected".into(),
                },
            },
        )
        .unwrap();
    });
    assert!(
        matches!(server.call(Command::ClipboardRead).unwrap(), Reply::Clipboard { text } if text == "reconnected")
    );
    guest.join().unwrap();
}

#[test]
fn guest_execution_needs_its_own_grant_and_preserves_structured_result() {
    let (server, gate, hello) = setup();
    let mut stream = connect(&server, &hello);
    let command = Command::ExecStart {
        command: "secret-command".into(),
        timeout_ms: 30000,
    };
    assert!(!format!("{command:?}").contains("secret-command"));
    assert_eq!(
        server.call(command.clone()).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    gate.replace(Grant {
        features: [Feature::GuestExec].into(),
        ..Default::default()
    });
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        assert!(matches!(
            request.command,
            Command::ExecStart {
                timeout_ms: 30000,
                ..
            }
        ));
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::Exec {
                    job: request.id,
                    running: false,
                    exit_code: Some(7),
                    stdout: "hello".into(),
                    stderr: "problem".into(),
                    truncated: false,
                    timed_out: false,
                    cancelled: false,
                },
            },
        )
        .unwrap();
    });
    let result = server.call(command).unwrap();
    assert!(matches!(
        result,
        Reply::Exec {
            exit_code: Some(7),
            ..
        }
    ));
    assert!(!format!("{result:?}").contains("problem"));
    guest.join().unwrap();
}

#[test]
fn guest_execution_validates_bounds_before_sending() {
    for command in [
        Command::ExecStart {
            command: "".into(),
            timeout_ms: 1,
        },
        Command::ExecStart {
            command: "x\0y".into(),
            timeout_ms: 1,
        },
        Command::ExecStart {
            command: "x".repeat(8193),
            timeout_ms: 1,
        },
        Command::ExecStart {
            command: "true".into(),
            timeout_ms: 0,
        },
        Command::ExecStart {
            command: "true".into(),
            timeout_ms: 3_600_001,
        },
        Command::ExecPoll { job: 0 },
        Command::ExecCancel { job: 0 },
    ] {
        assert!(command.validate().is_err());
    }
    assert!(
        Command::ExecStart {
            command: "echo hello".into(),
            timeout_ms: 3_600_000
        }
        .validate()
        .is_ok()
    );
}

#[test]
fn clipboard_images_require_clipboard_permission_not_file_permission() {
    use lightvm_tools::protocol::{FileReply, FileRequest, RelativePath};
    let (server, gate, hello) = setup();
    let mut stream = connect(&server, &hello);
    let request = FileRequest::Begin {
        replace: false,
        share: "clipboard-read".into(),
        path: RelativePath::new(vec!["image".into()]).unwrap(),
        size: 0,
        sha256: "0".repeat(64),
    };
    gate.replace(Grant {
        features: [Feature::FilesTransfer].into(),
        ..Default::default()
    });
    assert!(
        server
            .call(Command::ClipboardImage {
                request: request.clone()
            })
            .is_err()
    );
    gate.replace(Grant {
        features: [Feature::Clipboard].into(),
        ..Default::default()
    });
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        assert!(matches!(request.command, Command::ClipboardImage { .. }));
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::ClipboardImage {
                    reply: FileReply::Transfer {
                        transfer: "ab".repeat(32),
                    },
                },
            },
        )
        .unwrap();
    });
    assert!(matches!(
        server.call(Command::ClipboardImage { request }).unwrap(),
        Reply::ClipboardImage { .. }
    ));
    guest.join().unwrap();
}

#[test]
fn internal_flush_needs_a_live_run_but_grants_no_file_or_clipboard_access() {
    let (server, gate, hello) = setup();
    let mut stream = connect(&server, &hello);
    gate.replace(Grant::default());
    assert!(server.call(Command::ClipboardRead).is_err());
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        assert!(matches!(request.command, Command::Flush));
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::Ok,
            },
        )
        .unwrap();
    });
    assert!(matches!(server.call(Command::Flush).unwrap(), Reply::Ok));
    guest.join().unwrap();
    gate.revoke();
    assert!(server.call(Command::Flush).is_err());
}

#[test]
fn flush_rejects_an_unrelated_guest_reply() {
    let (server, _, hello) = setup();
    let mut stream = connect(&server, &hello);
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::Clipboard {
                    text: "wrong reply".into(),
                },
            },
        )
        .unwrap();
    });
    assert!(server.call(Command::Flush).is_err());
    guest.join().unwrap();
}

#[test]
fn an_idle_control_connection_can_reconnect_after_scope_change() {
    let (server, gate, hello) = setup();
    let _old = connect(&server, &hello);
    server.close_handle().disconnect();
    gate.replace(Grant {
        features: [Feature::Clipboard].into(),
        ..Default::default()
    });
    let mut stream = connect(&server, &hello);
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::Clipboard {
                    text: "new scope".into(),
                },
            },
        )
        .unwrap();
    });
    assert!(
        matches!(server.call(Command::ClipboardRead).unwrap(), Reply::Clipboard { text } if text == "new scope")
    );
    guest.join().unwrap();
}
#[test]
fn clipboard_roundtrip_reply_type_validation_and_no_payload_debug() {
    let (server, _, hello) = setup();
    let mut stream = connect(&server, &hello);
    let guest = std::thread::spawn(move || {
        let req: Request = protocol::read(&mut stream).unwrap().unwrap();
        assert!(matches!(req.command, Command::ClipboardRead));
        protocol::write(
            &mut stream,
            &Response {
                id: req.id,
                reply: Reply::Clipboard {
                    text: "secret text".into(),
                },
            },
        )
        .unwrap();
        let req: Request = protocol::read(&mut stream).unwrap().unwrap();
        protocol::write(
            &mut stream,
            &Response {
                id: req.id,
                reply: Reply::Ok,
            },
        )
        .unwrap();
    });
    let reply = server.call(Command::ClipboardRead).unwrap();
    assert!(matches!(&reply, Reply::Clipboard { text } if text == "secret text"));
    assert!(!format!("{reply:?}").contains("secret text"));
    assert!(
        !format!(
            "{:?}",
            Command::ClipboardWrite {
                text: "secret text".into()
            }
        )
        .contains("secret text")
    );
    assert!(server.call(Command::ClipboardRead).is_err());
    guest.join().unwrap();
}
#[test]
fn revoke_interrupts_waiting_guest_rpc_without_waiting_for_deadline() {
    let (server, gate, hello) = setup();
    let mut stream = connect(&server, &hello);
    let worker = server.clone();
    let call = std::thread::spawn(move || worker.call(Command::ClipboardRead));
    let _: Request = protocol::read(&mut stream).unwrap().unwrap();
    let start = Instant::now();
    gate.revoke();
    server.close_handle().disconnect();
    assert!(call.join().unwrap().is_err());
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(server.call(Command::ClipboardRead).is_err());
}
#[test]
fn queued_calls_are_not_replayed_after_disconnect() {
    let (server, gate, hello) = setup();
    let mut stream = connect(&server, &hello);
    let (done, recv) = mpsc::channel();
    let mut joins = Vec::new();
    for _ in 0..4 {
        let server = server.clone();
        let done = done.clone();
        joins.push(std::thread::spawn(move || {
            done.send(server.call(Command::ClipboardRead).is_err())
                .unwrap();
        }));
    }
    let _: Request = protocol::read(&mut stream).unwrap().unwrap();
    gate.revoke();
    server.close_handle().disconnect();
    for _ in 0..4 {
        assert!(recv.recv_timeout(Duration::from_secs(2)).unwrap());
    }
    for join in joins {
        join.join().unwrap();
    }
}
#[test]
fn guest_file_requests_cannot_name_host_shares_or_delete_guest_files() {
    use lightvm_tools::protocol::{FileRequest as F, RelativePath as P};
    let path = P::new(vec!["file.txt".into()]).unwrap();
    for command in [
        Command::File {
            request: F::Read {
                share: "host".into(),
                path: path.clone(),
                offset: 0,
                length: 16,
            },
        },
        Command::File {
            request: F::Read {
                share: "outbox".into(),
                path: path.clone(),
                offset: 0,
                length: 65537,
            },
        },
        Command::File {
            request: F::Remove {
                share: "inbox".into(),
                path,
            },
        },
    ] {
        assert!(command.validate().is_err());
    }
}

#[test]
fn unusable_listing_names_are_dropped_without_closing_the_channel() {
    use lightvm_tools::protocol::{Entry, FileReply, FileRequest, RelativePath};
    let (server, _, hello) = setup();
    let mut stream = connect(&server, &hello);
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        let entries = ["notes.", "a:b", "CON.txt", "a\\b", "ok.txt", "ok.txt", ".."]
            .into_iter()
            .map(|name| Entry {
                name: name.into(),
                directory: false,
                size: 1,
            })
            .collect();
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::File {
                    reply: FileReply::Entries { entries },
                },
            },
        )
        .unwrap();
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::Clipboard {
                    text: "still connected".into(),
                },
            },
        )
        .unwrap();
    });
    let reply = server
        .call(Command::File {
            request: FileRequest::List {
                share: "outbox".into(),
                path: RelativePath::new(vec![]).unwrap(),
            },
        })
        .unwrap();
    assert!(matches!(
        reply,
        Reply::File { reply: FileReply::Entries { entries } }
            if entries.len() == 1 && entries[0].name == "ok.txt"
    ));
    assert!(server.connected());
    assert!(matches!(
        server.call(Command::ClipboardRead).unwrap(),
        Reply::Clipboard { text } if text == "still connected"
    ));
    guest.join().unwrap();
}

/// Executes the production Python guest against the production host RPC over
/// real TCP. HOME is isolated; no clipboard or accessibility API is used.
#[cfg(unix)]
#[test]
fn production_python_guest_streams_verified_inbox_and_outbox() {
    use lightvm_tools::protocol::{FileReply as R, FileRequest as F, RelativePath as P};
    use sha2::{Digest, Sha256};
    use std::{
        io::Write,
        process::{Command as Process, Stdio},
    };
    struct Guest {
        child: std::process::Child,
        root: std::path::PathBuf,
    }
    impl Drop for Guest {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
    let (server, _, hello) = setup();
    let root = std::env::temp_dir().join(format!(
        "lightvm-python-{}",
        Secret::generate().unwrap().export()
    ));
    std::fs::create_dir(&root).unwrap();
    let script =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/tools/TOOLS.PY");
    let mut child = Process::new("python3").args(["-B", "-c", "import importlib.machinery, json, sys; m=importlib.machinery.SourceFileLoader('guest',sys.argv[1]).load_module(); m.control_loop(json.load(sys.stdin))"])
        .arg(script).env("HOME", &root).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("Python 3 required for the production guest integration test");
    let config = serde_json::json!({"host":"127.0.0.1", "control_port":server.address().port(), "vm":hello.vm, "run":hello.run, "control_credential":hello.credential});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&config).unwrap())
        .unwrap();
    let guest = Guest { child, root };
    let until = Instant::now() + Duration::from_secs(5);
    while !server.connected() {
        assert!(Instant::now() < until, "production guest did not connect");
        std::thread::sleep(Duration::from_millis(10));
    }
    let file = |request| match server.call(Command::File { request }).unwrap() {
        Reply::File { reply } => reply,
        r => panic!("{r:?}"),
    };
    let data = vec![0x57; 2 * 1024 * 1024 + 17];
    let path = P::new(vec!["verified.bin".into()]).unwrap();
    let token = match file(F::Begin {
        replace: false,
        share: "inbox".into(),
        path: path.clone(),
        size: data.len() as u64,
        sha256: protocol::encode(&Sha256::digest(&data)),
    }) {
        R::Transfer { transfer } => transfer,
        r => panic!("{r:?}"),
    };
    for (i, bytes) in data.chunks(16384).enumerate() {
        assert_eq!(
            file(F::Write {
                transfer: token.clone(),
                offset: (i * 16384) as u64,
                data: protocol::encode(bytes)
            }),
            R::Ok
        );
    }
    assert_eq!(file(F::Commit { transfer: token }), R::Ok);
    let docs = guest.root.join("Documents/LightVM Tools");
    assert_eq!(
        std::fs::read(docs.join("inbox/verified.bin")).unwrap(),
        data
    );
    std::fs::write(docs.join("outbox/verified.bin"), &data).unwrap();
    let mut result = Vec::new();
    while result.len() < data.len() {
        match file(F::Read {
            share: "outbox".into(),
            path: path.clone(),
            offset: result.len() as u64,
            length: 16384,
        }) {
            R::Data { offset, data, .. } => {
                assert_eq!(offset, result.len() as u64);
                result.extend(protocol::decode(&data, 16384).unwrap());
            }
            r => panic!("{r:?}"),
        }
    }
    assert_eq!(result, data);
    // A guest-local name the host cannot use is skipped by the guest, so the
    // rest of the listing still arrives.
    std::fs::write(docs.join("outbox/notes."), b"local").unwrap();
    match file(F::List {
        share: "outbox".into(),
        path: P::new(vec![]).unwrap(),
    }) {
        R::Entries { entries } => {
            let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
            assert_eq!(names, ["verified.bin"]);
        }
        r => panic!("{r:?}"),
    }
}

#[test]
fn a_new_authenticated_connection_takes_over_and_fails_the_in_flight_call() {
    let (server, _, hello) = setup();
    let mut old = connect(&server, &hello);
    let generation = server.generation();
    let worker = server.clone();
    let call = std::thread::spawn(move || worker.call(Command::ClipboardRead));
    // The stale connection receives the request but never answers.
    let _: Request = protocol::read(&mut old).unwrap().unwrap();
    let start = Instant::now();
    let mut new = TcpStream::connect(server.address()).unwrap();
    new.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    protocol::write(&mut new, &hello).unwrap();
    let _: lightvm_tools::server::Welcome = protocol::read(&mut new).unwrap().unwrap();
    let error = call.join().unwrap().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotConnected);
    assert_eq!(
        error.to_string(),
        lightvm_tools::control::TOOLS_DISCONNECTED
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "waited for the deadline"
    );
    assert!(server.generation() > generation);
    // The old socket is closed by the host.
    old.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut byte = [0u8; 1];
    assert!(matches!(
        std::io::Read::read(&mut old, &mut byte),
        Ok(0) | Err(_)
    ));
    let until = Instant::now() + Duration::from_secs(2);
    while !server.connected() {
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    }
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut new).unwrap().unwrap();
        protocol::write(
            &mut new,
            &Response {
                id: request.id,
                reply: Reply::Clipboard {
                    text: "new connection".into(),
                },
            },
        )
        .unwrap();
    });
    assert!(
        matches!(server.call(Command::ClipboardRead).unwrap(), Reply::Clipboard { text } if text == "new connection")
    );
    guest.join().unwrap();
}

#[test]
fn an_unauthenticated_connection_does_not_replace_the_current_one() {
    let (server, _, hello) = setup();
    let mut stream = connect(&server, &hello);
    let generation = server.generation();
    let mut intruder = TcpStream::connect(server.address()).unwrap();
    let wrong = Hello {
        version: 1,
        vm: hello.vm.clone(),
        run: hello.run.clone(),
        credential: Secret::generate().unwrap().export(),
    };
    protocol::write(&mut intruder, &wrong).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(server.generation(), generation);
    assert!(server.connected());
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::Ok,
            },
        )
        .unwrap();
    });
    assert!(matches!(
        server
            .call(Command::ClipboardWrite { text: "x".into() })
            .unwrap(),
        Reply::Ok
    ));
    guest.join().unwrap();
}

#[test]
fn a_guest_closing_mid_call_fails_it_at_once_as_tools_disconnected() {
    let (server, _, hello) = setup();
    let mut stream = connect(&server, &hello);
    let worker = server.clone();
    let start = Instant::now();
    let call = std::thread::spawn(move || worker.call(Command::ClipboardRead));
    let _: Request = protocol::read(&mut stream).unwrap().unwrap();
    drop(stream);
    let error = call.join().unwrap().unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotConnected);
    assert_eq!(
        error.to_string(),
        lightvm_tools::control::TOOLS_DISCONNECTED
    );
    assert!(start.elapsed() < Duration::from_secs(2));
    let error = server.call(Command::ClipboardRead).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotConnected);
}

#[test]
fn validation_messages_name_the_limit() {
    use lightvm_tools::protocol::{FileRequest as F, RelativePath as P};
    let message = |c: Command| c.validate().unwrap_err().to_string();
    assert_eq!(
        message(Command::ExecStart {
            command: "x".into(),
            timeout_ms: 3_600_001
        }),
        "exec timeout_ms 3600001 above maximum 3600000"
    );
    assert_eq!(
        message(Command::File {
            request: F::Write {
                transfer: "ab".into(),
                offset: 0,
                data: "00".repeat(65537),
            }
        }),
        "chunk 65537 bytes above maximum 65536"
    );
    assert_eq!(
        message(Command::File {
            request: F::Begin {
                replace: false,
                share: "inbox".into(),
                path: P::new(vec!["big.bin".into()]).unwrap(),
                size: 4 * 1024 * 1024 * 1024 + 1,
                sha256: "0".repeat(64),
            }
        }),
        "file size 4294967297 above maximum 4294967296"
    );
    assert!(
        message(Command::File {
            request: F::Read {
                share: "outbox".into(),
                path: P::new(vec!["a".into()]).unwrap(),
                offset: 0,
                length: 65537,
            }
        })
        .contains("65536")
    );
    // 64 KiB chunks, inbox listing/reading and replace are accepted.
    let path = P::new(vec!["a.bin".into()]).unwrap();
    for request in [
        F::Write {
            transfer: "ab".into(),
            offset: 0,
            data: "00".repeat(65536),
        },
        F::List {
            share: "inbox".into(),
            path: P::new(vec![]).unwrap(),
        },
        F::Read {
            share: "inbox".into(),
            path: path.clone(),
            offset: 0,
            length: 65536,
        },
        F::Begin {
            replace: true,
            share: "inbox".into(),
            path: path.clone(),
            size: 4 * 1024 * 1024 * 1024,
            sha256: "0".repeat(64),
        },
    ] {
        Command::File { request }.validate().unwrap();
    }
    assert!(
        Command::File {
            request: F::Begin {
                replace: false,
                share: "outbox".into(),
                path,
                size: 1,
                sha256: "0".repeat(64),
            }
        }
        .validate()
        .is_err()
    );
    assert!(
        Command::try_from(lightvm_proto::ToolCall::ToolsReset).is_err()
            && Command::try_from(lightvm_proto::ToolCall::FileAbort { transfer: None }).is_err()
    );
}

fn now_ms() -> i64 {
    lightvm_proto::UtcTimestamp::now().as_unix_millis()
}

#[test]
fn clock_sync_follows_each_connection_and_reports_the_drift() {
    let (server, _gate, hello) = setup();
    assert!(server.clock_status().is_none());
    server.set_clock_sync(true);
    let mut stream = connect(&server, &hello);
    // The first request of a new connection is the clock check, sent by
    // the worker without any caller.
    let request: Request = protocol::read(&mut stream).unwrap().unwrap();
    let Command::ClockSet {
        unix_ms,
        threshold_ms,
    } = request.command
    else {
        panic!("{:?}", request.command)
    };
    assert_eq!(threshold_ms, lightvm_proto::TOOL_CLOCK_THRESHOLD_MS);
    assert!((unix_ms - now_ms()).abs() < 2000, "{unix_ms}");
    protocol::write(
        &mut stream,
        &Response {
            id: request.id,
            reply: Reply::Clock {
                drift_ms: -90_000,
                set: true,
                code: None,
            },
        },
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    let status = loop {
        if let Some(s) = server.clock_status() {
            break s;
        }
        assert!(Instant::now() < until, "no clock status");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.drift_ms, Some(-90_000));
    assert!(status.corrected && status.error.is_none());
    // Caller requests keep working on the same connection afterwards.
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        assert!(matches!(request.command, Command::ClipboardRead));
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::Clipboard { text: "ok".into() },
            },
        )
        .unwrap();
        stream
    });
    assert!(matches!(
        server.call(Command::ClipboardRead).unwrap(),
        Reply::Clipboard { .. }
    ));
    drop(guest.join().unwrap());
    // A refused correction still reports the drift; an old guest answers
    // `unsupported`. Both stay on the connection.
    let mut stream = connect(&server, &hello);
    let request: Request = protocol::read(&mut stream).unwrap().unwrap();
    assert!(matches!(request.command, Command::ClockSet { .. }));
    protocol::write(
        &mut stream,
        &Response {
            id: request.id,
            reply: Reply::Clock {
                drift_ms: 5000,
                set: false,
                code: Some("clock_denied".into()),
            },
        },
    )
    .unwrap();
    let until = Instant::now() + Duration::from_secs(2);
    while server.clock_status().and_then(|s| s.error).as_deref() != Some("clock_denied") {
        assert!(Instant::now() < until, "{:?}", server.clock_status());
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(server.clock_status().unwrap().drift_ms, Some(5000));
    assert!(server.connected());
}

#[test]
fn clock_sync_is_off_unless_enabled_and_never_an_agent_call() {
    let (server, _gate, hello) = setup();
    let mut stream = connect(&server, &hello);
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        // No clock check: the first request is the caller's.
        assert!(matches!(request.command, Command::ClipboardRead));
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::Clipboard { text: "ok".into() },
            },
        )
        .unwrap();
    });
    server.call(Command::ClipboardRead).unwrap();
    guest.join().unwrap();
    assert!(server.clock_status().is_none());
    let clock = Command::ClockSet {
        unix_ms: 1,
        threshold_ms: 2000,
    };
    assert_eq!(format!("{clock:?}"), "ClockSet");
    let json = serde_json::to_value(Command::ClockSet {
        unix_ms: 1_798_761_599_000,
        threshold_ms: 2000,
    })
    .unwrap();
    assert_eq!(
        json,
        serde_json::json!({"op": "clock_set", "unix_ms": 1_798_761_599_000_i64, "threshold_ms": 2000})
    );
}

#[test]
fn type_text_needs_ui_act_and_is_bounded_before_sending() {
    let (server, gate, hello) = setup();
    let mut stream = connect(&server, &hello);
    let command = Command::TypeText {
        text: "secret text".into(),
    };
    assert!(!format!("{command:?}").contains("secret"));
    assert_eq!(
        server.call(command.clone()).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    for text in [String::new(), "a".repeat(4097), "a\u{7}".into()] {
        let e = Command::TypeText { text }.validate().unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidData);
    }
    gate.replace(Grant {
        features: [Feature::UiInspect, Feature::UiAct].into(),
        ..Default::default()
    });
    let guest = std::thread::spawn(move || {
        let request: Request = protocol::read(&mut stream).unwrap().unwrap();
        assert!(matches!(&request.command, Command::TypeText { text } if text == "secret text"));
        protocol::write(
            &mut stream,
            &Response {
                id: request.id,
                reply: Reply::Ok,
            },
        )
        .unwrap();
    });
    assert_eq!(server.call(command).unwrap(), Reply::Ok);
    guest.join().unwrap();
}
