//! Supervisor network of the endpoint allowlist (ADR-0033): resolution of
//! the approved endpoints at the start of a run, connection to QEMU's
//! `-netdev stream` socket in the run's private directory, the
//! [`guest_net::NetStack`] of the run, and the mapping of its records to
//! audit events.
//!
//! The stack starts with nothing allowed; the engine sets the allowed
//! endpoints right after the start and whenever the sessions of the VM
//! change ([`crate::engine::VmEngine::sync_network`]).

use std::collections::BTreeSet;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::time::{Duration, Instant};

use guest_net::{ConnOutcome, EndpointSpec, NetConfig, NetRecord, NetStack};
use lightvm_proto::{
    AuditAction, AuditOutcome, NetworkAudit, NetworkEndpoint, NetworkProfile,
    NetworkRefusedSummary, RunId, UtcTimestamp, VmId, VmRecord,
};

use crate::engine::NetworkRecord;

/// Time allowed to resolve one endpoint host name at the start of a run.
pub const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
/// Time allowed to connect to QEMU's netdev socket after QEMU started.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Concurrent proxied connections per VM.
pub const MAX_CONNECTIONS: usize = guest_net::DEFAULT_MAX_CONNECTIONS;

/// Supervisor network of a run.
#[derive(Debug)]
pub(crate) struct NetRun {
    /// Run.
    pub(crate) run_id: RunId,
    /// Stack (absent if it could not be attached: the guest NIC has no
    /// peer and reaches nothing).
    pub(crate) stack: Option<NetStack>,
    /// Allowed set last applied (`None` = never set).
    pub(crate) applied: Option<BTreeSet<String>>,
    /// Reserved, authenticated channels; never grantable as public endpoints.
    pub(crate) internal: BTreeSet<String>,
    /// The run uses the endpoint allowlist or filtered Internet (not only
    /// the Tools channel beside NAT): its refusals are summarized.
    pub(crate) restricted: bool,
    /// What earlier stacks of the same run refused (a cold reboot attaches
    /// a new stack to the same run).
    pub(crate) refused_before: guest_net::RefusedSummary,
}

impl NetRun {
    /// What the allowlist refused so far in the run (earlier stacks of the
    /// run included); `None` without an allowlist network.
    pub(crate) fn refused(&self) -> Option<NetworkRefusedSummary> {
        if !self.restricted {
            return None;
        }
        let mut s = self.refused_before.clone();
        if let Some(stack) = &self.stack {
            s.merge(&stack.refused());
        }
        Some(refused_summary(&s))
    }

    /// The `network_refused_summary` record of the run, once its network
    /// ended ([`Self::stop`]); `None` without an allowlist network.
    pub(crate) fn summary_record(&self, vm_id: VmId) -> Option<NetworkRecord> {
        let s = self.refused()?;
        Some(NetworkRecord {
            vm_id,
            run_id: self.run_id,
            action: AuditAction::NetworkRefusedSummary,
            outcome: AuditOutcome::Succeeded,
            detail: NetworkAudit {
                reason: Some(s.text()),
                refused: Some(s),
                ..NetworkAudit::default()
            },
        })
    }

    /// Applies `allowed` if it differs from the last one applied.
    pub(crate) fn set_allowed(&mut self, allowed: &BTreeSet<String>) -> bool {
        let Some(s) = &self.stack else {
            return false;
        };
        if self.applied.as_ref() == Some(allowed) {
            return false;
        }
        s.set_allowed(allowed.iter().cloned().chain(self.internal.iter().cloned()));
        self.applied = Some(allowed.clone());
        true
    }

    /// Stops the stack and returns its last records; what it refused stays
    /// in [`Self::refused_before`].
    pub(crate) fn stop(&mut self, vm_id: VmId) -> Vec<NetworkRecord> {
        let Some(mut s) = self.stack.take() else {
            return Vec::new();
        };
        s.stop();
        self.refused_before.merge(&s.refused());
        records(vm_id, self.run_id, s.take_records())
    }

    /// Records produced since the last call.
    pub(crate) fn take(&self, vm_id: VmId) -> Vec<NetworkRecord> {
        self.stack
            .as_ref()
            .map(|s| records(vm_id, self.run_id, s.take_records()))
            .unwrap_or_default()
    }
}

/// Name of a mode for the audit.
pub(crate) fn mode_name(m: NetworkProfile) -> &'static str {
    match m {
        NetworkProfile::Offline => "offline",
        NetworkProfile::Nat => "nat",
        NetworkProfile::Endpoints => "endpoints",
        NetworkProfile::FilteredInternet => "filtered_internet",
    }
}

/// Resolves `host:port` within [`RESOLVE_TIMEOUT`] (the system resolver
/// runs on its own thread; a late answer is dropped).
pub(crate) fn resolve(host: &str, port: u16) -> Result<SocketAddr, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let h = host.to_owned();
    std::thread::Builder::new()
        .name("lightvm-resolve".into())
        .spawn(move || {
            let r = (h.as_str(), port)
                .to_socket_addrs()
                .map_err(|e| e.to_string())
                .and_then(|mut a| {
                    // IPv4 first: the usual LAN and loopback services.
                    let all: Vec<SocketAddr> = a.by_ref().collect();
                    all.iter()
                        .find(|s| s.is_ipv4())
                        .or_else(|| all.first())
                        .copied()
                        .ok_or_else(|| "no address".to_owned())
                });
            let _ = tx.send(r);
        })
        .map_err(|e| e.to_string())?;
    rx.recv_timeout(RESOLVE_TIMEOUT)
        .unwrap_or_else(|_| Err("timed out".into()))
}

/// Pin the DNS answer for the run. Every returned IPv4 address must pass
/// the public-route policy; AAAA answers are never used for this mode.
fn public_address(addresses: &[SocketAddr]) -> Result<SocketAddr, String> {
    public_address_checked(addresses, |address| {
        guest_net::egress::validate_target(address).map_err(str::to_owned)
    })
}

fn public_address_checked(
    addresses: &[SocketAddr],
    validate: impl Fn(SocketAddr) -> Result<(), String>,
) -> Result<SocketAddr, String> {
    if addresses.len() > 64 {
        return Err("DNS answer exceeds limit".into());
    }
    let mut selected = None;
    for &address in addresses.iter().filter(|a| a.is_ipv4()) {
        validate(address)?;
        selected.get_or_insert(address);
    }
    selected.ok_or_else(|| "no approved public IPv4 address".into())
}

fn resolve_public(host: &str, port: u16) -> Result<SocketAddr, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    let host = host.to_owned();
    std::thread::Builder::new()
        .name("lightvm-public-dns".into())
        .spawn(move || {
            let result = (host.as_str(), port)
                .to_socket_addrs()
                .map_err(|e| e.to_string())
                .and_then(|a| public_address(&a.take(65).collect::<Vec<_>>()));
            let _ = tx.send(result);
        })
        .map_err(|e| e.to_string())?;
    rx.recv_timeout(RESOLVE_TIMEOUT)
        .unwrap_or_else(|_| Err("DNS timed out".into()))
}

fn setup_record(
    vm_id: VmId,
    run_id: RunId,
    outcome: AuditOutcome,
    d: NetworkAudit,
) -> NetworkRecord {
    NetworkRecord {
        vm_id,
        run_id,
        action: AuditAction::NetworkSetup,
        outcome,
        detail: d,
    }
}

/// Network set-up of a run whose plan has the network mode of `vm`. For
/// the endpoint allowlist: resolves the endpoints, connects to `socket` and
/// starts the stack (nothing allowed yet). The records say what was set up
/// (one per endpoint, with the address it resolved to).
pub(crate) fn setup(
    vm: &VmRecord,
    run_id: RunId,
    socket: Option<&Path>,
    tools: Option<&crate::tools::ToolsRun>,
) -> (Option<NetRun>, Vec<NetworkRecord>) {
    let mode = vm.config.network;
    let mut recs = vec![setup_record(
        vm.id,
        run_id,
        AuditOutcome::Succeeded,
        NetworkAudit {
            mode: Some(mode_name(mode).into()),
            ..NetworkAudit::default()
        },
    )];
    if !mode.is_restricted() && tools.is_none() {
        return (None, recs);
    }
    let mut specs = Vec::new();
    for e in vm.config.endpoints.iter().filter(|_| mode.is_restricted()) {
        let r = if mode == NetworkProfile::FilteredInternet {
            resolve_public(&e.host, e.port)
        } else {
            resolve(&e.host, e.port)
        };
        recs.push(endpoint_record(vm.id, run_id, e, &r));
        if let Ok(target) = r {
            specs.push(EndpointSpec {
                name: e.name.clone(),
                virtual_ip: e.virtual_ip,
                port: e.port,
                target,
            });
        }
    }
    let internal = if let Some(t) = tools {
        specs.extend(t.endpoints());
        crate::tools::ToolsRun::allowed_endpoints()
    } else {
        BTreeSet::new()
    };
    let aliases = stack_aliases(&vm.config.endpoints, &specs);
    let stack = socket
        .ok_or_else(|| "the run has no network socket".to_owned())
        .and_then(|p| connect(p).map_err(|e| format!("network socket: {e}")))
        .and_then(|s| guest_net::transport::attach(s).map_err(|e| e.to_string()))
        .and_then(|link| {
            let mut cfg = NetConfig::new(specs);
            cfg.aliases = aliases;
            cfg.advertise_dns = mode.is_restricted();
            if mode == NetworkProfile::FilteredInternet {
                cfg.public_endpoints = vm
                    .config
                    .endpoints
                    .iter()
                    .filter(|e| cfg.endpoints.iter().any(|s| s.name == e.name))
                    .map(NetworkEndpoint::key)
                    .collect();
            }
            cfg.max_connections = MAX_CONNECTIONS;
            NetStack::start(cfg, link, internal.clone()).map_err(|e| e.to_string())
        });
    match stack {
        Ok(s) => (
            Some(NetRun {
                run_id,
                stack: Some(s),
                applied: None,
                internal,
                restricted: mode.is_restricted(),
                refused_before: guest_net::RefusedSummary::default(),
            }),
            recs,
        ),
        Err(e) => {
            crate::diag!("lightvm-service: endpoint allowlist not attached: {e}");
            recs.push(setup_record(
                vm.id,
                run_id,
                AuditOutcome::Failed,
                NetworkAudit {
                    mode: Some("endpoints".into()),
                    reason: Some("network stack not attached: the guest reaches nothing".into()),
                    ..NetworkAudit::default()
                },
            ));
            (
                Some(NetRun {
                    run_id,
                    stack: None,
                    applied: None,
                    internal,
                    restricted: mode.is_restricted(),
                    refused_before: guest_net::RefusedSummary::default(),
                }),
                recs,
            )
        }
    }
}

fn endpoint_record(
    vm_id: VmId,
    run_id: RunId,
    e: &NetworkEndpoint,
    r: &Result<SocketAddr, String>,
) -> NetworkRecord {
    setup_record(
        vm_id,
        run_id,
        if r.is_ok() {
            AuditOutcome::Succeeded
        } else {
            AuditOutcome::Failed
        },
        NetworkAudit {
            mode: Some("endpoints".into()),
            endpoint: Some(e.name.clone()),
            destination: Some(format!("{}:{}", e.virtual_ip, e.port)),
            target: r.as_ref().ok().map(ToString::to_string),
            reason: Some(match r {
                Ok(_) => format!("{} resolved", e.host),
                Err(m) => format!(
                    "{} not resolved ({m}): the endpoint refuses connections",
                    e.host
                ),
            }),
            ..NetworkAudit::default()
        },
    )
}

/// Connects to QEMU's `-netdev stream` server (it listens as soon as QEMU
/// started).
fn connect(path: &Path) -> std::io::Result<socket2::Socket> {
    let t = Instant::now();
    loop {
        let s = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
        match s.connect(&socket2::SockAddr::unix(path)?) {
            Ok(()) => return Ok(s),
            Err(e) if t.elapsed() >= CONNECT_TIMEOUT => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// `(alias, endpoint name)` for the stack: the aliases of the endpoints
/// that resolved (in `specs`; the settings checked them), except one that
/// names another endpoint of the stack (the internal Tools endpoints).
fn stack_aliases(endpoints: &[NetworkEndpoint], specs: &[EndpointSpec]) -> Vec<(String, String)> {
    endpoints
        .iter()
        .filter(|e| specs.iter().any(|s| s.name == e.name))
        .flat_map(|e| e.aliases.iter().map(|a| (a.clone(), e.name.clone())))
        .filter(|(a, _)| {
            let a = a.strip_suffix('.').unwrap_or(a);
            !specs.iter().any(|s| s.name.eq_ignore_ascii_case(a))
        })
        .collect()
}

fn timestamp(t: std::time::SystemTime) -> UtcTimestamp {
    let millis = t
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    UtcTimestamp::from_unix_millis(millis).unwrap_or_else(|_| UtcTimestamp::now())
}

// The stack lists no more than the public summary allows.
const _: () = assert!(
    guest_net::MAX_SUMMARY_DESTINATIONS <= lightvm_proto::MAX_REFUSED_DESTINATIONS
        && guest_net::MAX_SUMMARY_NAMES <= lightvm_proto::MAX_REFUSED_DNS_NAMES
);

/// Public form of a stack's [`guest_net::RefusedSummary`].
pub(crate) fn refused_summary(s: &guest_net::RefusedSummary) -> NetworkRefusedSummary {
    NetworkRefusedSummary {
        attempts: s.attempts,
        destinations: s
            .destinations
            .iter()
            .map(|d| lightvm_proto::RefusedDestination {
                ip: *d.destination.ip(),
                port: d.destination.port(),
                transport: match d.transport {
                    guest_net::Transport::Tcp => lightvm_proto::NetTransport::Tcp,
                    guest_net::Transport::Udp => lightvm_proto::NetTransport::Udp,
                },
                reason: d.reason.as_str().into(),
                count: d.count,
                first_at: timestamp(d.first_at),
                last_at: timestamp(d.last_at),
            })
            .collect(),
        other_attempts: s.other_attempts,
        dns_queries: s.dns_queries,
        dns_names: s
            .dns_names
            .iter()
            .map(|n| lightvm_proto::RefusedDnsName {
                name: n.name.clone(),
                count: n.count,
                first_at: timestamp(n.first_at),
                last_at: timestamp(n.last_at),
            })
            .collect(),
        other_dns_queries: s.other_dns_queries,
        ipv6_dropped: s.ipv6_dropped,
        other_dropped: s.other_dropped,
    }
}

/// Audit records of the stack's records.
pub(crate) fn records(vm_id: VmId, run_id: RunId, recs: Vec<NetRecord>) -> Vec<NetworkRecord> {
    recs.into_iter()
        .map(|r| match r {
            NetRecord::Connection(c) => NetworkRecord {
                vm_id,
                run_id,
                action: AuditAction::NetworkConnection,
                outcome: match c.outcome {
                    ConnOutcome::TargetUnreachable | ConnOutcome::TargetError => {
                        AuditOutcome::Failed
                    }
                    _ => AuditOutcome::Succeeded,
                },
                detail: NetworkAudit {
                    endpoint: Some(c.endpoint),
                    destination: Some(c.virtual_addr.to_string()),
                    target: Some(c.target.to_string()),
                    bytes_from_guest: Some(c.bytes_from_guest),
                    bytes_to_guest: Some(c.bytes_to_guest),
                    reason: Some(c.outcome.as_str().into()),
                    ..NetworkAudit::default()
                },
            },
            NetRecord::Denied(d) => NetworkRecord {
                vm_id,
                run_id,
                action: AuditAction::NetworkDenied,
                outcome: AuditOutcome::Denied,
                detail: NetworkAudit {
                    destination: Some(d.destination.to_string()),
                    reason: Some(d.reason.as_str().into()),
                    ..NetworkAudit::default()
                },
            },
        })
        .collect()
}

#[cfg(all(test, windows))]
#[path = "network_dns_real.rs"]
mod dns_real;

#[cfg(test)]
mod public_dns_tests {
    use super::*;

    fn select(addresses: &[SocketAddr]) -> Result<SocketAddr, String> {
        public_address_checked(addresses, |address| {
            guest_net::egress::validate_routes(
                address,
                &[guest_net::egress::Route {
                    address: std::net::Ipv4Addr::UNSPECIFIED,
                    prefix: 0,
                }],
            )
            .map_err(str::to_owned)
        })
    }

    #[test]
    fn mixed_public_and_private_dns_answers_are_rejected_in_either_order() {
        let public: SocketAddr = "1.1.1.1:443".parse().unwrap();
        for private in ["127.0.0.1:443", "10.0.0.1:443", "169.254.169.254:443"] {
            let private = private.parse().unwrap();
            assert!(select(&[public, private]).is_err());
            assert!(select(&[private, public]).is_err());
        }
        assert_eq!(select(&[public]).unwrap(), public);
        // A later private answer must not be accepted for a new run.
        assert!(select(&["127.0.0.1:443".parse().unwrap()]).is_err());
    }

    #[test]
    fn ipv6_empty_and_oversized_dns_answers_cannot_create_egress() {
        assert!(select(&[]).is_err());
        assert!(select(&["[2606:4700:4700::1111]:443".parse().unwrap()]).is_err());
        let public = "1.1.1.1:443".parse().unwrap();
        assert!(select(&vec![public; 65]).is_err());
        assert_eq!(
            select(&["[::1]:443".parse().unwrap(), public]).unwrap(),
            public
        );
    }
}

#[cfg(test)]
mod allowlist_tests {
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    fn endpoint(name: &str, aliases: &[&str], last: u8) -> NetworkEndpoint {
        NetworkEndpoint {
            name: name.into(),
            host: "127.0.0.1".into(),
            port: 14330,
            virtual_ip: Ipv4Addr::new(10, 0, 2, last),
            aliases: aliases.iter().map(|a| (*a).to_owned()).collect(),
        }
    }

    fn spec(name: &str, last: u8) -> EndpointSpec {
        EndpointSpec {
            name: name.into(),
            virtual_ip: Ipv4Addr::new(10, 0, 2, last),
            port: 14330,
            target: "127.0.0.1:14330".parse().unwrap(),
        }
    }

    #[test]
    fn aliases_of_resolved_endpoints_reach_the_stack() {
        let eps = [
            endpoint("sqlhost", &["PC-MORTALI", "sqlalias"], 100),
            endpoint("unresolved", &["other"], 101),
            endpoint("wcf", &["lightvm-tools-files."], 102),
        ];
        let specs = [
            spec("sqlhost", 100),
            spec("wcf", 102),
            spec(crate::tools::FILE_ENDPOINT, 99),
        ];
        let a = stack_aliases(&eps, &specs);
        assert_eq!(
            a,
            [
                ("PC-MORTALI".to_owned(), "sqlhost".to_owned()),
                ("sqlalias".to_owned(), "sqlhost".to_owned()),
            ]
        );
        let mut cfg = NetConfig::new(specs.to_vec());
        cfg.aliases = a;
        cfg.validate().unwrap();
    }

    #[test]
    fn refused_summary_of_the_run_and_its_audit_record() {
        let t = UNIX_EPOCH + Duration::from_millis(1_700_000_000_123);
        let mut before = guest_net::RefusedSummary::default();
        before.add_attempt(
            SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 5), 1434),
            guest_net::Transport::Udp,
            guest_net::DenyReason::NotAnEndpoint,
            2,
            t,
            t,
        );
        before.add_dns("wpad.lightvm.internal", 1, t, t);
        let vm_id = VmId::new_v7();
        let mut run = NetRun {
            run_id: RunId::new_v7(),
            stack: None,
            applied: None,
            internal: BTreeSet::new(),
            restricted: true,
            refused_before: before,
        };
        let s = run.refused().unwrap();
        assert_eq!((s.attempts, s.dns_queries), (2, 1));
        let d = &s.destinations[0];
        assert_eq!(
            (d.ip, d.port, d.transport, d.reason.as_str(), d.count),
            (
                Ipv4Addr::new(192, 168, 1, 5),
                1434,
                lightvm_proto::NetTransport::Udp,
                "not_an_endpoint",
                2
            )
        );
        assert_eq!(d.first_at.as_unix_millis(), 1_700_000_000_123);
        assert_eq!(s.dns_names[0].name, "wpad.lightvm.internal");
        let r = run.summary_record(vm_id).unwrap();
        assert_eq!(r.action, AuditAction::NetworkRefusedSummary);
        assert_eq!(
            r.detail.reason.as_deref(),
            Some("2 refused attempts to 1 destination, 1 refused DNS query")
        );
        assert_eq!(r.detail.refused, Some(s));
        // Not an allowlist run (Tools beside NAT): no summary.
        run.restricted = false;
        assert!(run.refused().is_none() && run.summary_record(vm_id).is_none());
    }
}
