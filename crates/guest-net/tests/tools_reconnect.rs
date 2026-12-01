//! End to end: the production `ControlServer` behind a `NetStack` with short
//! timers, and a smoltcp guest that mimics the control loop of TOOLS.EXE
//! (connect, Hello/Welcome, serve requests, reconnect with backoff). The Tools
//! channel must recover by itself, without restarting the VM.
#![allow(dead_code)] // the shared fixture serves several test binaries
include!("common/stack_guest.rs");

use std::sync::atomic::AtomicBool;

use lightvm_tools::{
    control::{Command, ControlServer, Reply, Request, Response},
    policy::{Feature, Gate, Grant, Secret},
    protocol::{self, Hello},
    server::Welcome,
};

const VIP_TOOLS: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 110);
const TOOLS_PORT: u16 = 8800;
const TIMEOUT: Duration = Duration::from_secs(1);
const KEEP_ALIVE: Duration = Duration::from_millis(200);
const BACKOFF_MIN: Duration = Duration::from_millis(50);
const BACKOFF_MAX: Duration = Duration::from_millis(800);

#[derive(Default)]
struct Shared {
    /// TCP connections that reached ESTABLISHED.
    established: AtomicU32,
    /// Connections that completed the Hello/Welcome exchange.
    welcomed: AtomicU32,
    /// The guest does not poll at all (frozen or vanished).
    frozen: AtomicBool,
    stop: AtomicBool,
}

struct Conn {
    handle: SocketHandle,
    hello_sent: bool,
    welcomed: bool,
    rx: Vec<u8>,
}

/// Control loop of TOOLS.EXE: one connection at a time, exponential backoff
/// (reset after a successful connect), re-authentication on every connection.
fn tools_guest(mut g: Guest, hello: &[u8], shared: &Shared) {
    let mut conn: Option<Conn> = None;
    let mut backoff = BACKOFF_MIN;
    let mut next_attempt = Instant::now();
    while !shared.stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1));
        if shared.frozen.load(Ordering::SeqCst) {
            continue;
        }
        g.poll();
        let Some(c) = conn.as_mut() else {
            if Instant::now() >= next_attempt {
                let h = g.connect(VIP_TOOLS, TOOLS_PORT);
                conn = Some(Conn {
                    handle: h,
                    hello_sent: false,
                    welcomed: false,
                    rx: Vec::new(),
                });
            }
            continue;
        };
        let h = c.handle;
        if g.tcp(h).state() == tcp::State::Established && !c.hello_sent {
            shared.established.fetch_add(1, Ordering::SeqCst);
            backoff = BACKOFF_MIN;
            g.tcp(h).send_slice(hello).unwrap();
            c.hello_sent = true;
        }
        let s = g.tcp(h);
        if s.can_recv() {
            let rx = &mut c.rx;
            s.recv(|b| {
                rx.extend_from_slice(b);
                (b.len(), ())
            })
            .unwrap();
        }
        // Complete frames: Welcome first, then requests.
        while c.rx.len() >= 4 {
            let n = u32::from_be_bytes(c.rx[..4].try_into().unwrap()) as usize;
            if c.rx.len() < 4 + n {
                break;
            }
            let frame: Vec<u8> = c.rx.drain(..4 + n).collect();
            if c.welcomed {
                let request: Request = protocol::read(&mut &frame[..]).unwrap().unwrap();
                assert!(matches!(request.command, Command::ClipboardRead));
                let mut out = Vec::new();
                protocol::write(
                    &mut out,
                    &Response {
                        id: request.id,
                        reply: Reply::Clipboard {
                            text: "clip".into(),
                        },
                    },
                )
                .unwrap();
                g.tcp(h).send_slice(&out).unwrap();
            } else {
                let _: Welcome = protocol::read(&mut &frame[..]).unwrap().unwrap();
                c.welcomed = true;
                shared.welcomed.fetch_add(1, Ordering::SeqCst);
            }
        }
        // Reset, refusal or close from the host: drop the socket, back off.
        let s = g.tcp(h);
        let dead = matches!(
            s.state(),
            tcp::State::Closed
                | tcp::State::CloseWait
                | tcp::State::LastAck
                | tcp::State::TimeWait
                | tcp::State::Closing
        ) && !s.can_recv();
        if dead {
            g.tcp(h).abort();
            g.poll();
            g.sockets.remove(h);
            conn = None;
            next_attempt = Instant::now() + backoff;
            backoff = (backoff * 2).min(BACKOFF_MAX);
        }
    }
}

struct Rig {
    server: ControlServer,
    shared: Arc<Shared>,
    guest: Option<std::thread::JoinHandle<()>>,
    _stack: NetStack,
}

impl Rig {
    fn new() -> Self {
        let secret = Secret::generate().unwrap();
        let mut hello_bytes = Vec::new();
        protocol::write(
            &mut hello_bytes,
            &Hello {
                version: 1,
                vm: "vm".into(),
                run: "run".into(),
                credential: secret.export(),
            },
        )
        .unwrap();
        let gate = Gate::new(Grant {
            features: [Feature::Clipboard].into(),
            ..Grant::default()
        });
        let server = ControlServer::start("vm".into(), "run".into(), secret, gate).unwrap();
        let config = NetConfig {
            guest_timeout: TIMEOUT,
            guest_keep_alive: KEEP_ALIVE,
            ..NetConfig::new(vec![EndpointSpec {
                name: "tools.lan".into(),
                virtual_ip: VIP_TOOLS,
                port: TOOLS_PORT,
                target: server.address(),
            }])
        };
        let (stack, mut g) = start(config, &["tools.lan"]);
        g.configure();
        let shared = Arc::new(Shared::default());
        let s2 = shared.clone();
        let guest = std::thread::spawn(move || tools_guest(g, &hello_bytes, &s2));
        Self {
            server,
            shared,
            guest: Some(guest),
            _stack: stack,
        }
    }

    fn established(&self) -> u32 {
        self.shared.established.load(Ordering::SeqCst)
    }

    fn wait_connected(&self, at_least: u32) {
        let t = Instant::now();
        while !(self.established() >= at_least
            && self.shared.welcomed.load(Ordering::SeqCst) >= at_least
            && self.server.connected())
        {
            assert!(t.elapsed() < T, "tools channel did not (re)connect");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn clipboard(&self) {
        match self.server.call(Command::ClipboardRead) {
            Ok(Reply::Clipboard { text }) => assert_eq!(text, "clip"),
            other => panic!("unexpected call result: {other:?}"),
        }
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.guest.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn tools_channel_recovers_without_restarting_the_vm() {
    let rig = Rig::new();

    // 1. First call.
    rig.wait_connected(1);
    rig.clipboard();

    // 2. Idle for three times the timeout: same connection, keep-alive holds it.
    std::thread::sleep(TIMEOUT * 3);
    assert!(rig.server.connected(), "idle connection was lost");
    rig.clipboard();
    assert_eq!(rig.established(), 1, "idle connection must not reconnect");

    // 3. Host-side drop: the guest notices and reconnects by itself.
    rig.server.close_handle().disconnect();
    rig.wait_connected(2);
    rig.clipboard();

    // 4. Silent guest: no polling for longer than the timeout, then it gets the
    // reset, reconnects with backoff and re-authenticates.
    rig.shared.frozen.store(true, Ordering::SeqCst);
    std::thread::sleep(TIMEOUT * 2);
    rig.shared.frozen.store(false, Ordering::SeqCst);
    rig.wait_connected(3);
    rig.clipboard();
}
