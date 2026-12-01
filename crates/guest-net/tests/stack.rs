//! Integration coverage of the production guest network.
include!("common/stack_guest.rs");

use guest_net::{
    ConnOutcome, DenyReason, MAX_SUMMARY_DESTINATIONS, MAX_SUMMARY_NAMES, RefusedSummary, Transport,
};
use smoltcp::socket::dhcpv4;
use smoltcp::wire::Ipv4Cidr;
use std::collections::BTreeSet;
use std::net::SocketAddrV4;

#[test]
fn dhcp_gives_the_fixed_lease_without_a_router() {
    let (sql, _) = line_server();
    let (stack, mut g) = start(NetConfig::new(endpoints(sql, sql)), &["sql.lan"]);
    let h = g.sockets.add(dhcpv4::Socket::new());
    let mut lease = None;
    g.until("DHCP lease", |g| {
        if let Some(dhcpv4::Event::Configured(c)) =
            g.sockets.get_mut::<dhcpv4::Socket<'static>>(h).poll()
        {
            lease = Some((c.address, c.router, c.dns_servers.to_vec()));
        }
        lease.is_some()
    });
    let (address, router, dns) = lease.unwrap();
    assert_eq!(address, Ipv4Cidr::new(GUEST_IP, 24));
    assert_eq!(router, None, "no default route is offered");
    assert_eq!(dns, vec![DNS_IP]);
    assert!(stack.stats().dhcp_replies >= 2, "offer and ack");
}

#[test]
fn dns_resolves_only_allowed_endpoint_names() {
    let (sql, _) = line_server();
    let (stack, mut g) = start(NetConfig::new(endpoints(sql, sql)), &["sql.lan"]);
    g.configure();
    assert_eq!(g.dns("sql.lan", 1), Some((0, vec![VIP_SQL])));
    assert_eq!(g.dns("SQL.LAN", 1), Some((0, vec![VIP_SQL])));
    assert_eq!(
        g.dns("sql.lan.lightvm.internal", 1),
        Some((0, vec![VIP_SQL]))
    );
    assert_eq!(g.dns("sql.lan", 28), Some((0, vec![])), "AAAA: no data");
    // Configured but not allowed, and unknown names: NXDOMAIN.
    assert_eq!(g.dns("wcfhost", 1), Some((3, vec![])));
    assert_eq!(g.dns("example.com", 1), Some((3, vec![])));
    stack.set_allowed(["sql.lan".to_owned(), "WCFHOST".to_owned()]);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(g.dns("wcfhost", 1), Some((0, vec![VIP_WCF])));
    assert_eq!(
        g.dns("wcfhost.lightvm.internal", 1),
        Some((0, vec![VIP_WCF]))
    );
    let s = stack.stats();
    assert_eq!(s.dns_answered, 5);
    assert_eq!(s.dns_refused, 3);
}

#[test]
fn concurrent_connections_each_get_their_own_host_connection() {
    let (sql, accepted) = line_server();
    let (stack, mut g) = start(NetConfig::new(endpoints(sql, sql)), &["sql.lan"]);
    g.configure();
    let hs: Vec<SocketHandle> = (0..6).map(|_| g.connect(VIP_SQL, 1433)).collect();
    for &h in &hs {
        g.established(h);
    }
    // Send in reverse order; each reply carries the host connection number
    // and must come back on the socket that sent the line.
    let mut ids = BTreeSet::new();
    for (i, &h) in hs.iter().enumerate().rev() {
        g.send_all(h, format!("HELLO {i}\n").as_bytes());
        let mut line = Vec::new();
        g.until("reply", |g| {
            let s = g.tcp(h);
            if s.can_recv() {
                s.recv(|b| {
                    line.extend_from_slice(b);
                    (b.len(), ())
                })
                .unwrap();
            }
            line.ends_with(b"\n")
        });
        let line = String::from_utf8(line).unwrap();
        let parts: Vec<&str> = line.trim().split(' ').collect();
        assert_eq!(parts[0], "ECHO");
        assert_eq!(parts[2..], ["HELLO", &i.to_string()]);
        ids.insert(parts[1].to_owned());
    }
    assert_eq!(ids.len(), 6, "six distinct host connections");
    assert_eq!(accepted.load(Ordering::SeqCst), 6);
    // Bulk both ways on one connection.
    let h = hs[0];
    let data: Vec<u8> = (0..1_000_000u32).map(|i| (i % 253) as u8).collect();
    let sum: u64 = data.iter().map(|&x| u64::from(x)).sum();
    g.send_all(h, b"SINK 1000000\n");
    g.send_all(h, &data);
    let r = g.recv_exact(h, format!("SUM {sum}\n").len());
    assert_eq!(String::from_utf8(r).unwrap(), format!("SUM {sum}\n"));
    g.send_all(h, b"SEND 700000\n");
    let r = g.recv_exact(h, 700_000);
    assert!(r.iter().enumerate().all(|(i, &b)| b == (i % 251) as u8));
    // Close everything from the guest side.
    for &h in &hs {
        g.tcp(h).close();
    }
    g.until("closed", |g| {
        hs.iter()
            .all(|&h| matches!(g.tcp(h).state(), tcp::State::Closed | tcp::State::TimeWait))
    });
    let recs = wait_records(&stack, 6);
    let conns = connections(&recs);
    assert_eq!(conns.len(), 6);
    assert!(conns.iter().all(|c| c.endpoint == "sql.lan"
        && c.virtual_addr == SocketAddrV4::new(VIP_SQL, 1433)
        && c.target == sql
        && c.outcome == ConnOutcome::Closed));
    let big = conns
        .iter()
        .find(|c| c.bytes_from_guest > 1_000_000)
        .unwrap();
    assert!(big.bytes_to_guest >= 700_000);
    let s = stack.stats();
    assert_eq!(s.connections, 6);
    assert_eq!(s.open_connections, 0);
}

#[test]
fn everything_else_is_refused_or_dropped() {
    let (sql, accepted) = line_server();
    let (stack, mut g) = start(NetConfig::new(endpoints(sql, sql)), &["sql.lan"]);
    g.configure();
    // Configured endpoint, not allowed: RST.
    let h = g.connect(VIP_WCF, 8733);
    g.refused(h);
    // Allowed address, other port: RST.
    let h = g.connect(VIP_SQL, 80);
    g.refused(h);
    // The gateway and the DNS server have no TCP service.
    let h = g.connect(GATEWAY_IP, 135);
    g.refused(h);
    let h = g.connect(DNS_IP, 53);
    g.refused(h);
    // Addresses outside the guest network (via the route the guest added)
    // and inside it but not an endpoint: no answer at all.
    let lan = g.connect(Ipv4Addr::new(192, 168, 100, 254), 80);
    let net = g.connect(Ipv4Addr::new(1, 1, 1, 1), 443);
    let other = g.connect(Ipv4Addr::new(10, 0, 2, 77), 1433);
    g.idle(Duration::from_millis(500));
    for h in [lan, net, other] {
        assert_eq!(g.tcp(h).state(), tcp::State::SynSent, "no SYN-ACK");
    }
    // UDP elsewhere than the DNS server.
    let mut s = udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
    );
    s.bind(5353).unwrap();
    let u = g.sockets.add(s);
    for dst in [
        Ipv4Addr::new(8, 8, 8, 8),
        Ipv4Addr::new(192, 168, 100, 4),
        GATEWAY_IP,
    ] {
        g.sockets
            .get_mut::<udp::Socket<'static>>(u)
            .send_slice(b"x", IpEndpoint::new(IpAddress::Ipv4(dst), 53))
            .unwrap();
    }
    g.idle(Duration::from_millis(200));
    // IPv6 frame.
    let mut v6 = vec![0u8; 80];
    v6[0..6].copy_from_slice(&guest_net::GATEWAY_MAC);
    v6[6..12].copy_from_slice(&GUEST_MAC);
    v6[12..14].copy_from_slice(&[0x86, 0xdd]);
    g.dev.end.to_stack.blocking_send(v6).unwrap();
    g.idle(Duration::from_millis(100));
    let s = stack.stats();
    assert_eq!(s.connections, 0);
    assert_eq!(accepted.load(Ordering::SeqCst), 0, "the host saw nothing");
    assert!(s.udp_dropped >= 3, "{s:?}");
    assert_eq!(s.ipv6_dropped, 1);
    // 10.0.2.77 is on-link and never answers ARP: no SYN leaves the guest.
    assert!(s.refused >= 6, "{s:?}");
    let recs = stack.take_records();
    let denied: Vec<(SocketAddrV4, DenyReason)> = recs
        .iter()
        .filter_map(|r| match r {
            NetRecord::Denied(d) => Some((d.destination, d.reason)),
            NetRecord::Connection(_) => None,
        })
        .collect();
    assert!(denied.contains(&(SocketAddrV4::new(VIP_WCF, 8733), DenyReason::NotAllowed)));
    assert!(denied.contains(&(SocketAddrV4::new(VIP_SQL, 80), DenyReason::NotAnEndpoint)));
    assert!(denied.contains(&(
        SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 443),
        DenyReason::NotAnEndpoint
    )));
}

#[test]
fn revocation_resets_live_connections_and_unresolves_names() {
    let (sql, _) = line_server();
    let (stack, mut g) = start(NetConfig::new(endpoints(sql, sql)), &["sql.lan"]);
    g.configure();
    let h = g.connect(VIP_SQL, 1433);
    g.established(h);
    g.send_all(h, b"PING\n");
    let r = g.recv_exact(h, "ECHO 1 PING\n".len());
    assert_eq!(r, b"ECHO 1 PING\n");
    stack.set_allowed(Vec::<String>::new());
    g.refused(h);
    let recs = wait_records(&stack, 1);
    let c = connections(&recs);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].outcome, ConnOutcome::Revoked);
    assert_eq!(c[0].bytes_from_guest, 5);
    assert_eq!(c[0].bytes_to_guest, 12);
    assert_eq!(g.dns("sql.lan", 1), Some((3, vec![])));
    let h = g.connect(VIP_SQL, 1433);
    g.refused(h);
    assert!(stack.allowed().is_empty());
}

#[test]
fn connection_limit_and_unreachable_target() {
    let (sql, _) = line_server();
    // An endpoint whose host port is closed.
    let closed = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let mut cfg = NetConfig::new(endpoints(sql, closed));
    cfg.max_connections = 2;
    cfg.connect_timeout = Duration::from_secs(3);
    let (stack, mut g) = start(cfg, &["sql.lan", "wcfhost"]);
    g.configure();
    let a = g.connect(VIP_SQL, 1433);
    let b = g.connect(VIP_SQL, 1433);
    g.established(a);
    g.established(b);
    let c = g.connect(VIP_SQL, 1433);
    g.refused(c);
    g.tcp(a).close();
    g.tcp(b).close();
    g.until("closed", |g| {
        [a, b]
            .iter()
            .all(|&h| matches!(g.tcp(h).state(), tcp::State::Closed | tcp::State::TimeWait))
    });
    let _ = wait_records(&stack, 3);
    // The closed host port: the guest connection is reset.
    let d = g.connect(VIP_WCF, 8733);
    g.refused(d);
    let recs = wait_records(&stack, 1);
    let conns = connections(&recs);
    assert_eq!(conns.len(), 1, "{recs:?}");
    assert_eq!(conns[0].outcome, ConnOutcome::TargetUnreachable);
    assert_eq!(conns[0].target, closed);
}

#[test]
fn public_only_endpoint_never_reaches_a_host_target() {
    let (sql, accepted) = line_server();
    let mut cfg = NetConfig::new(endpoints(sql, sql));
    // Filtered Internet: a pinned answer that points at loopback (DNS
    // rebinding, a host route) is refused before any host connection.
    cfg.public_endpoints = BTreeSet::from(["wcfhost".to_owned()]);
    cfg.connect_timeout = Duration::from_secs(3);
    let (stack, mut g) = start(cfg, &["sql.lan", "wcfhost"]);
    g.configure();
    let refused = g.connect(VIP_WCF, 8733);
    g.refused(refused);
    let recs = wait_records(&stack, 1);
    let conns = connections(&recs);
    assert_eq!(conns.len(), 1, "{recs:?}");
    assert_eq!(conns[0].outcome, ConnOutcome::TargetUnreachable);
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    // An ordinary endpoint of the same stack keeps working.
    let ok = g.connect(VIP_SQL, 1433);
    g.established(ok);
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn stop_resets_connections_and_ends_the_stack() {
    let (sql, _) = line_server();
    let (mut stack, mut g) = start(NetConfig::new(endpoints(sql, sql)), &["sql.lan"]);
    g.configure();
    let h = g.connect(VIP_SQL, 1433);
    g.established(h);
    assert!(stack.is_running());
    stack.stop();
    assert!(!stack.is_running());
    let recs = stack.take_records();
    let c = connections(&recs);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].outcome, ConnOutcome::Stopped);
    g.refused(h);
}

#[test]
fn reset_before_handshake_ack_releases_host_connection_slots() {
    let (server, accepted) = line_server();
    let mut config = NetConfig::new(endpoints(server, server));
    config.max_connections = 2;
    let (stack, mut guest) = start(config, &["sql.lan"]);
    guest.configure();
    // Our TCP peer receives SYN-ACK but withholds its final ACK, so the
    // production socket stays SynReceived while its host connection opens.
    guest.dev.drop_plain_ack = true;
    for attempt in 0..6 {
        let handle = guest.connect(VIP_SQL, 1433);
        guest.established(handle);
        guest.until("host connection accepted", |_| {
            accepted.load(Ordering::SeqCst) > attempt
        });
        assert_eq!(stack.stats().open_connections, 1);
        guest.tcp(handle).abort();
        guest.until("reset handshake frees its slot", |_| {
            stack.stats().open_connections == 0
        });
        guest.sockets.remove(handle);
    }
    let records = wait_records(&stack, 6);
    assert_eq!(connections(&records).len(), 6);
    assert!(
        connections(&records)
            .iter()
            .all(|record| record.outcome == ConnOutcome::ResetByGuest)
    );
    // Once the final ACK is allowed again, ordinary traffic still works.
    guest.dev.drop_plain_ack = false;
    let handle = guest.connect(VIP_SQL, 1433);
    guest.established(handle);
    guest.send_all(handle, b"after-reset\n");
    assert!(
        String::from_utf8(guest.recv_exact(handle, 19))
            .unwrap()
            .contains("after-reset")
    );
}

#[test]
fn bandwidth_limit_slows_transfers() {
    let (sql, _) = line_server();
    let mut cfg = NetConfig::new(endpoints(sql, sql));
    cfg.max_bytes_per_second = Some(256 * 1024);
    let (_stack, mut g) = start(cfg, &["sql.lan"]);
    g.configure();
    let h = g.connect(VIP_SQL, 1433);
    g.established(h);
    let t = Instant::now();
    g.send_all(h, b"SEND 786432\n");
    let _ = g.recv_exact(h, 786_432);
    let e = t.elapsed();
    // 768 KiB at 256 KiB/s after a 256 KiB burst: at least about 2 s.
    assert!(e >= Duration::from_millis(1700), "{e:?}");
}

#[test]
fn invalid_configurations_are_refused() {
    let a: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let mut eps = endpoints(a, a);
    eps[1].name = "SQL.lan".into();
    assert!(NetConfig::new(eps).validate().is_err(), "duplicate name");
    let mut eps = endpoints(a, a);
    eps[1].virtual_ip = VIP_SQL;
    eps[1].port = 1433;
    assert!(NetConfig::new(eps).validate().is_err(), "duplicate address");
    for ip in [
        GUEST_IP,
        GATEWAY_IP,
        DNS_IP,
        Ipv4Addr::new(10, 0, 2, 255),
        Ipv4Addr::new(10, 0, 3, 5),
    ] {
        let mut eps = endpoints(a, a);
        eps[0].virtual_ip = ip;
        assert!(NetConfig::new(eps).validate().is_err(), "{ip}");
    }
    let mut eps = endpoints(a, a);
    eps[0].name = "*.lan".into();
    assert!(NetConfig::new(eps).validate().is_err());
    let mut eps = endpoints(a, a);
    eps[0].port = 0;
    assert!(NetConfig::new(eps).validate().is_err());
    let (link, _end) = Link::pair();
    let mut eps = endpoints(a, a);
    eps[0].port = 0;
    assert!(NetStack::start(NetConfig::new(eps), link, []).is_err());
}

fn timed_config(sql: SocketAddr, timeout: Duration, keep_alive: Duration) -> NetConfig {
    NetConfig {
        guest_timeout: timeout,
        guest_keep_alive: keep_alive,
        ..NetConfig::new(endpoints(sql, sql))
    }
}

fn ping(g: &mut Guest, h: SocketHandle, text: &str) {
    g.send_all(h, format!("{text}\n").as_bytes());
    let expect = format!("ECHO 1 {text}\n");
    assert_eq!(g.recv_exact(h, expect.len()), expect.as_bytes());
}

#[test]
fn idle_connection_outlives_guest_timeout_with_keep_alive() {
    let (sql, _) = line_server();
    let timeout = Duration::from_secs(1);
    let (stack, mut g) = start(
        timed_config(sql, timeout, Duration::from_millis(200)),
        &["sql.lan"],
    );
    g.configure();
    let h = g.connect(VIP_SQL, 1433);
    g.established(h);
    ping(&mut g, h, "before");
    // Idle for three times the timeout; the guest keeps polling, so it
    // answers the keep-alive probes.
    g.idle(timeout * 3);
    assert_eq!(g.tcp(h).state(), tcp::State::Established);
    ping(&mut g, h, "after");
    assert_eq!(g.tcp(h).state(), tcp::State::Established);
    assert!(connections(&stack.take_records()).is_empty());
    assert_eq!(stack.stats().open_connections, 1);
}

#[test]
fn silent_guest_is_aborted_and_receives_the_reset() {
    let (sql, _) = line_server();
    let timeout = Duration::from_secs(1);
    let (stack, mut g) = start(
        timed_config(sql, timeout, Duration::from_millis(200)),
        &["sql.lan"],
    );
    g.configure();
    let h = g.connect(VIP_SQL, 1433);
    g.established(h);
    ping(&mut g, h, "hello");
    // The guest vanishes: no polling, so no ACK for the probes.
    std::thread::sleep(timeout * 2);
    g.until("reset", |g| g.tcp(h).state() == tcp::State::Closed);
    let recs = wait_records(&stack, 1);
    let c = connections(&recs);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].outcome, ConnOutcome::ResetByGuest);
    assert_eq!(stack.stats().open_connections, 0);
}

#[test]
#[ignore = "takes ~70 s: ARP entry must expire"]
fn reset_of_a_silent_guest_survives_an_expired_arp_entry() {
    let (sql, _) = line_server();
    // The first probe (64 s) and the abort (65 s) both find the neighbor
    // entry (60 s lifetime) expired, so nothing reaches the guest but ARP
    // requests: the RST must wait for the ARP answer.
    let (stack, mut g) = start(
        timed_config(sql, Duration::from_secs(65), Duration::from_secs(64)),
        &["sql.lan"],
    );
    g.configure();
    let h = g.connect(VIP_SQL, 1433);
    g.established(h);
    ping(&mut g, h, "hello");
    // Let the guest acknowledge the reply: nothing may be left in flight,
    // or the stack's retransmissions would provoke the reset by themselves.
    g.idle(Duration::from_millis(300));
    // Silent past the timeout, but back within the RST grace period.
    std::thread::sleep(Duration::from_secs(67));
    assert_eq!(g.tcp(h).state(), tcp::State::Established);
    g.until("reset", |g| g.tcp(h).state() == tcp::State::Closed);
    let recs = wait_records(&stack, 1);
    assert_eq!(connections(&recs).len(), 1);
    assert_eq!(stack.stats().open_connections, 0);
}

fn with_aliases(sql: SocketAddr, wcf: SocketAddr) -> NetConfig {
    let mut c = NetConfig::new(endpoints(sql, wcf));
    c.aliases = vec![
        ("PC-MORTALI".into(), "sql.lan".into()),
        ("sqlalias.corp".into(), "SQL.LAN".into()),
        ("wcf-alias".into(), "WcfHost".into()),
    ];
    c
}

#[test]
fn aliases_resolve_like_the_endpoint_name_while_it_is_allowed() {
    let (sql, accepted) = line_server();
    let (stack, mut g) = start(with_aliases(sql, sql), &["sql.lan"]);
    g.configure();
    for name in [
        "PC-MORTALI",
        "pc-mortali",
        // What Windows asks for a single-label name: the name with the
        // DHCP search suffix (and without it if unqualified queries are on).
        "PC-MORTALI.lightvm.internal",
        "sqlalias.corp",
        "sqlalias.corp.lightvm.internal",
    ] {
        assert_eq!(g.dns(name, 1), Some((0, vec![VIP_SQL])), "{name}");
    }
    assert_eq!(g.dns("pc-mortali", 28), Some((0, vec![])), "AAAA: no data");
    // The primary suffix of a domain-joined guest is tried first: refused,
    // then the search suffix answers.
    assert_eq!(g.dns("pc-mortali.corp.example", 1), Some((3, vec![])));
    // The alias of an endpoint not allowed does not resolve.
    assert_eq!(g.dns("wcf-alias", 1), Some((3, vec![])));
    stack.set_allowed(["sql.lan".to_owned(), "wcfhost".to_owned()]);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(g.dns("WCF-ALIAS", 1), Some((0, vec![VIP_WCF])));
    // An alias is never a key of the allowed set.
    stack.set_allowed(["pc-mortali".to_owned()]);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(g.dns("pc-mortali", 1), Some((3, vec![])));
    assert_eq!(g.dns("sql.lan", 1), Some((3, vec![])));
    let h = g.connect(VIP_SQL, 1433);
    g.refused(h);
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[test]
fn invalid_aliases_are_refused() {
    let a: SocketAddr = "127.0.0.1:1".parse().unwrap();
    for (alias, endpoint) in [
        ("SQL.LAN", "sql.lan"),
        ("wcfhost", "sql.lan"),
        ("x", "nope"),
        ("*.corp", "sql.lan"),
        ("10.0.2.5", "sql.lan"),
        ("x.lightvm.internal", "sql.lan"),
    ] {
        let mut c = with_aliases(a, a);
        c.aliases.push((alias.into(), endpoint.into()));
        assert!(c.validate().is_err(), "{alias} -> {endpoint}");
    }
    let mut c = with_aliases(a, a);
    c.aliases.push(("PC-mortali.".into(), "sql.lan".into()));
    assert!(c.validate().is_err(), "repeated alias");
    with_aliases(a, a).validate().unwrap();
}

#[test]
fn refused_summary_counts_destinations_and_names() {
    let (sql, _) = line_server();
    let (stack, mut g) = start(with_aliases(sql, sql), &["sql.lan"]);
    g.configure();
    assert!(g.dns("sql.lan", 1).is_some());
    for _ in 0..2 {
        assert_eq!(g.dns("WPAD", 1), Some((3, vec![])));
    }
    assert_eq!(g.dns("wcfhost", 1), Some((3, vec![])));
    let h = g.connect(VIP_WCF, 8733);
    g.refused(h);
    let h = g.connect(VIP_SQL, 445);
    g.refused(h);
    let mut s = udp::Socket::new(
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
        udp::PacketBuffer::new(vec![udp::PacketMetadata::EMPTY; 4], vec![0; 2048]),
    );
    s.bind(5353).unwrap();
    let u = g.sockets.add(s);
    g.sockets
        .get_mut::<udp::Socket<'static>>(u)
        .send_slice(b"x", IpEndpoint::new(IpAddress::Ipv4(GATEWAY_IP), 1434))
        .unwrap();
    g.until("datagram dropped", |_| stack.stats().udp_dropped >= 1);
    let r = stack.refused();
    let find = |ip: Ipv4Addr, port: u16| {
        r.destinations
            .iter()
            .find(|d| d.destination == SocketAddrV4::new(ip, port))
            .unwrap_or_else(|| panic!("{ip}:{port} in {r:?}"))
    };
    let wcf = find(VIP_WCF, 8733);
    assert_eq!(
        (wcf.transport, wcf.reason),
        (Transport::Tcp, DenyReason::NotAllowed)
    );
    assert!(wcf.count >= 1 && wcf.first_at <= wcf.last_at);
    assert_eq!(find(VIP_SQL, 445).reason, DenyReason::NotAnEndpoint);
    let udp = find(GATEWAY_IP, 1434);
    assert_eq!((udp.transport, udp.count), (Transport::Udp, 1));
    assert_eq!(
        r.attempts,
        r.destinations.iter().map(|d| d.count).sum::<u64>()
    );
    assert_eq!(r.other_attempts, 0);
    let names: Vec<(&str, u64)> = r
        .dns_names
        .iter()
        .map(|n| (n.name.as_str(), n.count))
        .collect();
    assert_eq!(names, [("wpad", 2), ("wcfhost", 1)]);
    assert_eq!(r.dns_queries, 3);
    let mut stack = stack;
    stack.stop();
    assert_eq!(stack.refused(), r, "kept after the stop");
}

#[test]
fn refused_summary_is_bounded_and_merges() {
    let t0 = std::time::SystemTime::UNIX_EPOCH;
    let t1 = t0 + Duration::from_secs(1);
    let mut s = RefusedSummary::default();
    for i in 0..100u16 {
        let d = SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 1), i);
        s.add_attempt(d, Transport::Tcp, DenyReason::NotAnEndpoint, 1, t1, t1);
        s.add_dns(&format!("n{i}.example"), 1, t1, t1);
    }
    assert_eq!(s.destinations.len(), MAX_SUMMARY_DESTINATIONS);
    assert_eq!(s.dns_names.len(), MAX_SUMMARY_NAMES);
    assert_eq!((s.attempts, s.other_attempts), (100, 36));
    assert_eq!((s.dns_queries, s.other_dns_queries), (100, 36));
    let mut later = RefusedSummary::default();
    let first = SocketAddrV4::new(Ipv4Addr::new(192, 168, 0, 1), 0);
    later.add_attempt(first, Transport::Tcp, DenyReason::NotAnEndpoint, 2, t0, t0);
    later.add_attempt(
        SocketAddrV4::new(Ipv4Addr::new(1, 1, 1, 1), 443),
        Transport::Udp,
        DenyReason::NotAnEndpoint,
        1,
        t0,
        t0,
    );
    later.add_dns("N0.example.", 1, t0, t0);
    later.ipv6_dropped = 3;
    s.merge(&later);
    assert_eq!((s.attempts, s.other_attempts), (103, 37));
    assert_eq!(s.destinations[0].count, 3);
    assert_eq!(
        (s.destinations[0].first_at, s.destinations[0].last_at),
        (t0, t1)
    );
    assert_eq!(s.dns_names[0].count, 2);
    assert_eq!(s.dns_queries, 101);
    assert_eq!(s.ipv6_dropped, 3);
}
