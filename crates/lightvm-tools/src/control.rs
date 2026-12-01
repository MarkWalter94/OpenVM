//! Run-owned host-to-guest RPC. The guest connects out through the isolated
//! Tools endpoint. Guest replies are bounded and treated as untrusted data.
//!
//! One authenticated guest connection is served at a time. A newer
//! authenticated connection takes over at once: the older one is closed and
//! its in-flight and queued calls fail with [`TOOLS_DISCONNECTED`] instead of
//! waiting for their deadline (a guest that restarted its Tools must not
//! wait behind a stale socket).

use std::io;
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::policy::{Feature, Gate, Permit, Secret};
use crate::protocol::{self, FileRequest, Hello, invalid};

pub use lightvm_proto::ToolsClockStatus as ClockStatus;

/// Deadline of one guest RPC.
pub const RPC_TIMEOUT: Duration = Duration::from_secs(3);
/// Deadline of one file or clipboard-image RPC (64 KiB chunks on a slow
/// guest). Kept well below the 10 s agent lease: the supervisor waits for
/// the reply.
pub const FILE_RPC_TIMEOUT: Duration = Duration::from_secs(5);
/// Longest deadline of any call, for callers that bound their own wait.
pub const MAX_RPC_TIMEOUT: Duration = FILE_RPC_TIMEOUT;
pub const MAX_TREE_NODES: usize = 1000;
pub const MAX_TREE_DEPTH: u32 = 32;
/// Longest guest command runtime (1 hour).
pub const MAX_EXEC_TIMEOUT_MS: u32 = lightvm_proto::TOOL_MAX_EXEC_TIMEOUT_MS;
/// Longest guest command line, in bytes.
pub const MAX_EXEC_COMMAND: usize = 8192;
/// Stable message of [`io::ErrorKind::NotConnected`]: the guest Tools
/// connection is missing, or closed while the call was pending.
pub const TOOLS_DISCONNECTED: &str = "tools_disconnected";
/// Period of the guest clock sync while one connection stays up (the first
/// check follows each authenticated connection at once).
pub const CLOCK_SYNC_PERIOD: Duration = Duration::from_secs(600);

fn disconnected() -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, TOOLS_DISCONNECTED)
}

/// A broken or replaced connection is reported as [`TOOLS_DISCONNECTED`];
/// timeouts, permission and data errors keep their kind.
fn connection_error(e: io::Error) -> io::Error {
    match e.kind() {
        io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::UnexpectedEof
        | io::ErrorKind::NotConnected => disconnected(),
        _ => e,
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    /// Start one command in the guest user session. Poll without replaying it.
    ExecStart {
        command: String,
        timeout_ms: u32,
    },
    ExecPoll {
        job: u64,
    },
    ExecCancel {
        job: u64,
    },

    ClipboardRead,
    ClipboardWrite {
        text: String,
    },
    ClipboardImage {
        request: FileRequest,
    },
    UiTree {
        max_depth: u32,
        max_nodes: u32,
    },
    UiInvoke {
        tree: u64,
        element: u32,
        action: UiAction,
        value: Option<String>,
    },
    File {
        request: FileRequest,
    },
    /// Unicode text for the focused guest control (layout-independent).
    TypeText {
        text: String,
    },
    Flush,
    /// Supervisor maintenance, never an agent call: host UTC time in Unix
    /// milliseconds; the guest sets its clock when the drift exceeds
    /// `threshold_ms` and replies with the drift measured before.
    ClockSet {
        unix_ms: i64,
        threshold_ms: u32,
    },
}

pub use lightvm_proto::{ToolReply as Reply, ToolUiAction as UiAction, ToolUiNode as UiNode};

impl Command {
    fn admitted<T>(
        &self,
        permit: &Permit,
        operation: impl FnOnce() -> io::Result<T>,
    ) -> io::Result<T> {
        if matches!(self, Self::Flush | Self::ClockSet { .. }) {
            permit.with_run(operation)
        } else {
            permit.with(self.feature(), None, operation)
        }
    }
    pub fn feature(&self) -> Feature {
        match self {
            Self::ClipboardRead | Self::ClipboardWrite { .. } | Self::ClipboardImage { .. } => {
                Feature::Clipboard
            }
            Self::ExecStart { .. } | Self::ExecPoll { .. } | Self::ExecCancel { .. } => {
                Feature::GuestExec
            }
            Self::UiTree { .. } => Feature::UiInspect,
            Self::UiInvoke { .. } | Self::TypeText { .. } => Feature::UiAct,
            Self::File { .. } => Feature::FilesTransfer,
            // Nominal: admitted on the run alone (`Permit::with_run`).
            Self::Flush | Self::ClockSet { .. } => Feature::FilesTransfer,
        }
    }
    /// Deadline of one call: steps that move or flush up to 64 KiB (begin,
    /// write, commit, read) get longer; listings and cancels do not.
    pub fn timeout(&self) -> Duration {
        match self {
            Self::File {
                request: FileRequest::List { .. } | FileRequest::Cancel { .. },
            } => RPC_TIMEOUT,
            // Typing is paced in the guest so the target application keeps up.
            Self::File { .. } | Self::ClipboardImage { .. } | Self::TypeText { .. } => {
                FILE_RPC_TIMEOUT
            }
            _ => RPC_TIMEOUT,
        }
    }
    /// Bounds checked before anything is sent. Messages name the limit.
    pub fn validate(&self) -> io::Result<()> {
        let bad = |m: String| Err(io::Error::new(io::ErrorKind::InvalidData, m));
        match self {
            Self::ExecStart {
                command,
                timeout_ms,
            } => {
                if command.is_empty() {
                    return bad("exec command is empty".into());
                }
                if command.len() > MAX_EXEC_COMMAND {
                    return bad(format!(
                        "exec command {} bytes above maximum {MAX_EXEC_COMMAND}",
                        command.len()
                    ));
                }
                if command.contains('\0') {
                    return bad("exec command contains a NUL character".into());
                }
                if *timeout_ms == 0 {
                    return bad("exec timeout_ms must be at least 1".into());
                }
                if *timeout_ms > MAX_EXEC_TIMEOUT_MS {
                    return bad(format!(
                        "exec timeout_ms {timeout_ms} above maximum {MAX_EXEC_TIMEOUT_MS}"
                    ));
                }
                Ok(())
            }
            Self::ExecPoll { job: 0 } | Self::ExecCancel { job: 0 } => {
                Err(invalid("invalid execution job"))
            }
            Self::ClipboardWrite { text } if text.len() > 64 * 1024 => bad(format!(
                "clipboard text {} bytes above maximum 65536",
                text.len()
            )),
            Self::ClipboardWrite { text } if text.contains('\0') => {
                bad("clipboard text contains a NUL character".into())
            }
            Self::UiTree {
                max_depth,
                max_nodes,
            } if *max_depth == 0
                || *max_depth > MAX_TREE_DEPTH
                || *max_nodes == 0
                || *max_nodes as usize > MAX_TREE_NODES =>
            {
                bad(format!(
                    "UI tree bounds outside max_depth 1..={MAX_TREE_DEPTH}, max_nodes 1..={MAX_TREE_NODES}"
                ))
            }
            Self::UiInvoke {
                value: Some(value), ..
            } if value.len() > 16 * 1024 => bad(format!(
                "UI value {} bytes above maximum 16384",
                value.len()
            )),
            Self::UiInvoke {
                value: Some(value), ..
            } if value
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\t')) =>
            {
                bad("UI value contains control characters".into())
            }
            Self::File { request } => request.validate_guest(),
            Self::ClipboardImage { request } => request.validate_clipboard_image(),
            Self::TypeText { text } => lightvm_proto::validate_type_text(text).or_else(bad),
            _ => Ok(()),
        }
    }
}

impl TryFrom<lightvm_proto::ToolCall> for Command {
    type Error = io::Error;
    /// Host-only operations (`file_abort`, `tools_reset`) have no guest
    /// command and are refused.
    fn try_from(call: lightvm_proto::ToolCall) -> io::Result<Self> {
        Ok(match call {
            lightvm_proto::ToolCall::ExecStart {
                command,
                timeout_ms,
            } => Self::ExecStart {
                command,
                timeout_ms,
            },
            lightvm_proto::ToolCall::ExecPoll { job } => Self::ExecPoll { job },
            lightvm_proto::ToolCall::ExecCancel { job } => Self::ExecCancel { job },
            lightvm_proto::ToolCall::ClipboardRead => Self::ClipboardRead,
            lightvm_proto::ToolCall::ClipboardWrite { text } => Self::ClipboardWrite { text },
            lightvm_proto::ToolCall::ClipboardImage { request } => Self::ClipboardImage { request },
            lightvm_proto::ToolCall::UiTree {
                max_depth,
                max_nodes,
            } => Self::UiTree {
                max_depth,
                max_nodes,
            },
            lightvm_proto::ToolCall::UiInvoke {
                tree,
                element,
                action,
                value,
            } => Self::UiInvoke {
                tree,
                element,
                action,
                value,
            },
            lightvm_proto::ToolCall::File { request } => Self::File { request },
            lightvm_proto::ToolCall::TypeText { text } => Self::TypeText { text },
            lightvm_proto::ToolCall::FileAbort { .. } | lightvm_proto::ToolCall::ToolsReset => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "host-only Tools operation has no guest command",
                ));
            }
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub id: u64,
    pub command: Command,
}
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Response {
    pub id: u64,
    pub reply: Reply,
}

#[derive(Debug)]
struct Pending {
    request: Request,
    permit: Permit,
    deadline: Instant,
    /// Connection generation the call was made for: never served by a
    /// later connection (no replay after reconnect or guest rollback).
    generation: u64,
    response: mpsc::SyncSender<io::Result<Reply>>,
}

/// Authenticated connection waiting for the worker.
#[derive(Debug)]
struct Incoming {
    stream: TcpStream,
    /// Epoch when authentication started: a disconnect since then drops it.
    epoch: u64,
}

#[derive(Debug, Default)]
struct State {
    /// Request identifiers (also guest job and tree identifiers): shared by
    /// caller requests and the clock sync of the worker.
    sequence: AtomicU64,
    /// Clock sync on (`ToolsConfig::clock_sync`).
    clock_sync: AtomicBool,
    clock: Mutex<Option<ClockStatus>>,
    epoch: AtomicU64,
    /// Incremented under `incoming` by every authenticated connection.
    generation: AtomicU64,
    stopped: AtomicBool,
    connected: AtomicBool,
    stream: Mutex<Option<TcpStream>>,
    incoming: Mutex<Option<Incoming>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Debug)]
pub struct Close {
    state: Arc<State>,
}
impl Close {
    /// Closes the current connection (scope change, guest restart, reset).
    /// The guest reconnects with the run credentials.
    pub fn disconnect(&self) {
        self.state.epoch.fetch_add(1, Ordering::SeqCst);
        self.state.connected.store(false, Ordering::SeqCst);
        lock(&self.state.incoming).take();
        if let Some(s) = lock(&self.state.stream).as_ref() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
    pub fn close(&self) {
        self.state.stopped.store(true, Ordering::SeqCst);
        if let Some(s) = lock(&self.state.stream).as_ref() {
            let _ = s.shutdown(Shutdown::Both);
        }
    }
}

#[derive(Debug)]
pub struct ControlServer {
    address: SocketAddr,
    close: Close,
    gate: Gate,
    queue: mpsc::SyncSender<Pending>,
    workers: Vec<JoinHandle<()>>,
}

/// Accepts and authenticates guest connections, then hands the newest to
/// the worker (taking over from the connection it serves, if any).
fn accept_loop(listener: TcpListener, state: Arc<State>, secret: Secret, vm: String, run: String) {
    while !state.stopped.load(Ordering::SeqCst) {
        let (mut stream, _) = match listener.accept() {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(_) => break,
        };
        let epoch = state.epoch.load(Ordering::SeqCst);
        let authenticated = (|| -> io::Result<()> {
            stream.set_nonblocking(true)?;
            stream.set_nodelay(true)?;
            let cancelled = || {
                state.stopped.load(Ordering::SeqCst) || state.epoch.load(Ordering::SeqCst) != epoch
            };
            let mut auth =
                crate::wire_io::Wire::new(&mut stream, Instant::now() + RPC_TIMEOUT, cancelled);
            let hello = protocol::read::<_, Hello>(&mut auth)?
                .ok_or_else(|| invalid("hello required"))?;
            if !secret.authenticate(&hello, &vm, &run) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            drop(hello);
            protocol::write(
                &mut auth,
                &crate::server::Welcome {
                    version: protocol::VERSION,
                },
            )
        })();
        if authenticated.is_ok() {
            let mut incoming = lock(&state.incoming);
            *incoming = Some(Incoming { stream, epoch });
            // Under the lock: the worker reads the generation of the
            // connection it takes atomically with taking it.
            state.generation.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// One clock check on the connection being served: the host UTC time is
/// taken right before the request is written. `Err` means the connection
/// is unusable (as for a failed call); a permission refusal (revoked or
/// expired run) skips the check without touching the connection.
fn clock_exchange<F: Fn() -> bool + Copy>(
    stream: &mut TcpStream,
    state: &State,
    permit: &Permit,
    cancelled: F,
) -> io::Result<()> {
    let id = state.sequence.fetch_add(1, Ordering::SeqCst);
    let checked_at = lightvm_proto::UtcTimestamp::now();
    let command = Command::ClockSet {
        unix_ms: checked_at.as_unix_millis(),
        threshold_ms: lightvm_proto::TOOL_CLOCK_THRESHOLD_MS,
    };
    let result = command.admitted(permit, || {
        let mut wire = crate::wire_io::Wire::new(stream, Instant::now() + RPC_TIMEOUT, cancelled);
        protocol::write(
            &mut wire,
            &Request {
                id,
                command: command.clone(),
            },
        )
        .map_err(connection_error)?;
        let response: Response = protocol::read(&mut wire)
            .map_err(connection_error)?
            .ok_or_else(disconnected)?;
        if response.id != id {
            return Err(invalid("wrong reply id"));
        }
        response.reply.validate()?;
        match response.reply {
            Reply::Clock { .. } | Reply::Error { .. } => Ok(response.reply),
            _ => Err(invalid("invalid clock reply")),
        }
    });
    let (drift_ms, corrected, error) = match &result {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => return Ok(()),
        Ok(Reply::Clock {
            drift_ms,
            set,
            code,
        }) => (Some(*drift_ms), *set, code.clone()),
        Ok(Reply::Error { code }) => (None, false, Some(code.clone())),
        Ok(_) => (None, false, Some("invalid_reply".to_owned())),
        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
            (None, false, Some("tools_timeout".to_owned()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotConnected => {
            (None, false, Some(TOOLS_DISCONNECTED.to_owned()))
        }
        Err(_) => (None, false, Some("invalid_reply".to_owned())),
    };
    *lock(&state.clock) = Some(ClockStatus {
        checked_at,
        drift_ms,
        corrected,
        error,
    });
    result.map(drop)
}

/// Serves one connection at a time; queued calls never outlive it.
fn serve_loop(state: Arc<State>, gate: Gate, rx: mpsc::Receiver<Pending>) {
    while !state.stopped.load(Ordering::SeqCst) {
        let taken = {
            let mut incoming = lock(&state.incoming);
            incoming
                .take()
                .map(|i| (i, state.generation.load(Ordering::SeqCst)))
        };
        let Some((Incoming { mut stream, epoch }, generation)) = taken else {
            // Nothing is served without a connection.
            while let Ok(p) = rx.try_recv() {
                let _ = p.response.send(Err(disconnected()));
            }
            std::thread::sleep(Duration::from_millis(10));
            continue;
        };
        let cancelled = || {
            state.stopped.load(Ordering::SeqCst)
                || state.epoch.load(Ordering::SeqCst) != epoch
                || state.generation.load(Ordering::SeqCst) != generation
        };
        if let Ok(clone) = stream.try_clone() {
            *lock(&state.stream) = Some(clone);
            if !cancelled() {
                state.connected.store(true, Ordering::SeqCst);
            }
        }
        // First clock check right after the connection authenticated.
        let mut next_clock = Instant::now();
        while !cancelled() && state.connected.load(Ordering::SeqCst) {
            if state.clock_sync.load(Ordering::SeqCst) && Instant::now() >= next_clock {
                next_clock = Instant::now() + CLOCK_SYNC_PERIOD;
                if clock_exchange(&mut stream, &state, &gate.permit(), cancelled).is_err() {
                    break;
                }
            }
            let p = match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(p) => p,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // A guest can restart independently of the host policy.
                    // Detect idle EOF so its replacement can authenticate
                    // without first sacrificing an RPC to the stale socket.
                    let mut byte = [0];
                    match stream.peek(&mut byte) {
                        Err(e)
                            if matches!(
                                e.kind(),
                                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                            ) =>
                        {
                            continue;
                        }
                        _ => break,
                    }
                }
                Err(_) => break,
            };
            if p.generation != generation {
                let _ = p.response.send(Err(disconnected()));
                continue;
            }
            let result = p.request.command.admitted(&p.permit, || {
                if Instant::now() >= p.deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                let mut wire = crate::wire_io::Wire::new(&mut stream, p.deadline, cancelled);
                protocol::write(&mut wire, &p.request).map_err(connection_error)?;
                let mut response: Response = protocol::read(&mut wire)
                    .map_err(connection_error)?
                    .ok_or_else(disconnected)?;
                if response.id != p.request.id {
                    return Err(invalid("wrong reply id"));
                }
                drop_unusable_entries(&p.request.command, &mut response.reply);
                response.reply.validate()?;
                match (&p.request.command, p.request.command.as_call()) {
                    (_, Some(call)) => response.reply.validate_for(&call)?,
                    (Command::ClockSet { .. }, None) => {
                        if !matches!(response.reply, Reply::Clock { .. } | Reply::Error { .. }) {
                            return Err(invalid("invalid clock reply"));
                        }
                    }
                    (_, None) => {
                        if !matches!(response.reply, Reply::Ok | Reply::Error { .. }) {
                            return Err(invalid("invalid flush reply"));
                        }
                    }
                }
                Ok(response.reply)
            });
            let broken = result
                .as_ref()
                .is_err_and(|e| e.kind() != io::ErrorKind::PermissionDenied);
            let _ = p.response.send(result);
            if broken {
                break;
            }
        }
        state.connected.store(false, Ordering::SeqCst);
        if let Some(s) = lock(&state.stream).take() {
            let _ = s.shutdown(Shutdown::Both);
        }
        let _ = stream.shutdown(Shutdown::Both);
        drop(stream);
        // Queued requests belong to the old connection and must never
        // be replayed after reconnect or a guest rollback.
        while let Ok(p) = rx.try_recv() {
            let _ = p.response.send(Err(disconnected()));
        }
    }
}

impl ControlServer {
    pub fn start(vm: String, run: String, secret: Secret, gate: Gate) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let state = Arc::new(State::default());
        let close = Close {
            state: state.clone(),
        };
        let (tx, rx) = mpsc::sync_channel::<Pending>(16);
        let acceptor = {
            let state = state.clone();
            std::thread::Builder::new()
                .name("lightvm-tools-accept".into())
                .spawn(move || accept_loop(listener, state, secret, vm, run))?
        };
        let worker_gate = gate.clone();
        let worker = match std::thread::Builder::new()
            .name("lightvm-tools-control".into())
            .spawn(move || serve_loop(state, worker_gate, rx))
        {
            Ok(w) => w,
            Err(e) => {
                close.close();
                let _ = acceptor.join();
                return Err(e);
            }
        };
        close.state.sequence.store(1, Ordering::SeqCst);
        Ok(Self {
            address,
            close,
            gate,
            queue: tx,
            workers: vec![acceptor, worker],
        })
    }
    pub fn address(&self) -> SocketAddr {
        self.address
    }
    pub fn close_handle(&self) -> Close {
        self.close.clone()
    }
    pub fn connected(&self) -> bool {
        self.close.state.connected.load(Ordering::SeqCst)
    }
    /// Turns the guest clock sync on or off: when on, the worker sends the
    /// host UTC time after each authenticated connection and every
    /// [`CLOCK_SYNC_PERIOD`] while it stays up.
    pub fn set_clock_sync(&self, on: bool) {
        self.close.state.clock_sync.store(on, Ordering::SeqCst);
    }
    /// Result of the latest clock check of this run, if any.
    pub fn clock_status(&self) -> Option<ClockStatus> {
        lock(&self.close.state.clock).clone()
    }
    /// Changes whenever a new guest connection authenticates. Guest-side
    /// state (transfer slots, jobs) of an older generation is gone.
    pub fn generation(&self) -> u64 {
        self.close.state.generation.load(Ordering::SeqCst)
    }
    pub fn call(&self, command: Command) -> io::Result<Reply> {
        command.validate()?;
        let generation = self.generation();
        if !self.connected() || self.close.state.stopped.load(Ordering::SeqCst) {
            return Err(disconnected());
        }
        let permit = self.gate.permit();
        command.admitted(&permit, || Ok(()))?;
        let timeout = command.timeout();
        let (tx, rx) = mpsc::sync_channel(1);
        let request = Request {
            id: self.close.state.sequence.fetch_add(1, Ordering::SeqCst),
            command,
        };
        self.queue
            .try_send(Pending {
                request,
                permit,
                deadline: Instant::now() + timeout,
                generation,
                response: tx,
            })
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
        match rx.recv_timeout(timeout + Duration::from_millis(100)) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(io::ErrorKind::TimedOut.into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(disconnected()),
        }
    }
    pub fn stop(&mut self) {
        self.close.close();
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}
impl Drop for ControlServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A guest file name the host cannot use as a path component (or a repeated
/// one) is a per-entry problem: it is omitted from the listing instead of
/// failing the reply and tearing down the channel. Validation of every name
/// that remains is unchanged.
fn drop_unusable_entries(command: &Command, reply: &mut Reply) {
    if let (
        Command::File {
            request: FileRequest::List { .. },
        },
        Reply::File {
            reply: protocol::FileReply::Entries { entries },
        },
    ) = (command, reply)
    {
        let mut names = std::collections::BTreeSet::new();
        entries.retain(|e| {
            protocol::RelativePath::new(vec![e.name.clone()]).is_ok()
                && names.insert(e.name.clone())
        });
    }
}

impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { request } => f.debug_tuple("File").field(request).finish(),
            Self::ClipboardImage { request } => {
                f.debug_tuple("ClipboardImage").field(request).finish()
            }
            _ => f.write_str(match self {
                Self::ClipboardRead => "ClipboardRead",
                Self::ClipboardWrite { .. } => "ClipboardWrite(<redacted>)",
                Self::UiTree { .. } => "UiTree",
                Self::UiInvoke { .. } => "UiInvoke(<redacted>)",
                Self::ExecStart { .. } => "ExecStart(<redacted>)",
                Self::ExecPoll { .. } => "ExecPoll",
                Self::ExecCancel { .. } => "ExecCancel",
                Self::TypeText { .. } => "TypeText(<redacted>)",
                Self::Flush => "Flush",
                Self::ClockSet { .. } => "ClockSet",
                Self::File { .. } => unreachable!(),
                Self::ClipboardImage { .. } => unreachable!(),
            }),
        }
    }
}
impl Command {
    fn as_call(&self) -> Option<lightvm_proto::ToolCall> {
        use lightvm_proto::ToolCall as T;
        Some(match self.clone() {
            Command::ExecStart {
                command,
                timeout_ms,
            } => T::ExecStart {
                command,
                timeout_ms,
            },
            Command::ExecPoll { job } => T::ExecPoll { job },
            Command::ExecCancel { job } => T::ExecCancel { job },
            Command::ClipboardRead => T::ClipboardRead,
            Command::ClipboardWrite { text } => T::ClipboardWrite { text },
            Command::ClipboardImage { request } => T::ClipboardImage { request },
            Command::UiTree {
                max_depth,
                max_nodes,
            } => T::UiTree {
                max_depth,
                max_nodes,
            },
            Command::UiInvoke {
                tree,
                element,
                action,
                value,
            } => T::UiInvoke {
                tree,
                element,
                action,
                value,
            },
            Command::File { request } => T::File { request },
            Command::TypeText { text } => T::TypeText { text },
            Command::Flush | Command::ClockSet { .. } => return None,
        })
    }
}
