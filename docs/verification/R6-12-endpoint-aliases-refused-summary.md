# R6-12 — Endpoint aliases and summary of refused attempts

- Execution date: 2026-12-01
- Scope: ADR-0033; follow-up of R6-06 and R6-11
- Origin: agent use in an imported Windows Vista guest with network mode
  `endpoints` (endpoint `sqlhost` → `127.0.0.1:14330`)
- Status: **implemented, verified in test and on a real Vista guest**

## Problems reported

| # | Symptom | Cause found |
| --- | --- | --- |
| 12 | The application used the host computer's name; a SQL alias had to be configured in the guest | each endpoint resolved only by its one `name` |
| 13 | No way to show the user that nothing reached an unapproved destination | refused attempts were audited one by one (first 256 per run) and counted, with no per-run view by destination |

## Changes

Endpoint aliases:

- `NetworkEndpoint.aliases`: up to 8 extra guest names per endpoint
  (`MAX_ENDPOINT_ALIASES`), same syntax checks as `name` (DNS host
  syntax, no wildcard, not numeric, not under `lightvm.internal`). Names
  and aliases are unique together in the VM without regard to case.
  Filtered Internet refuses aliases (it needs exact names). The field is
  absent from JSON when empty: existing catalogs and requests stay valid.
- The guest DNS answers an alias with the endpoint's virtual address,
  with and without `.lightvm.internal`, only while the endpoint is
  allowed. Grants, the allowed set and the audit keep using `name`; the
  port is the endpoint's (no port mapping). Unknown names stay
  `NXDOMAIN`.
- Single-label names on Windows: the DNS client appends its suffixes
  instead of asking the bare name, so for `PC-MORTALI` it asks
  `PC-MORTALI.<primary suffix>` (if the guest has one: refused) and then
  `PC-MORTALI.lightvm.internal` from DHCP option 15, which resolves. A
  guest that asks the bare name also gets the answer. LLMNR and NetBIOS
  fallbacks are dropped (multicast and UDP), as before.
- Desktop VM settings: an aliases field per endpoint (names separated by
  commas), checked with the endpoint names. The agent view lists the
  aliases of granted endpoints (`AgentEndpointView.aliases`).

Refused summary:

- `guest-net` keeps a bounded summary per stack: refused TCP attempts
  and dropped UDP datagrams by destination (address, port, transport,
  reason, count, first and last time; at most 64 destinations, further
  attempts counted in `other_attempts`), DNS names answered `NXDOMAIN`
  (at most 64, further queries counted), dropped IPv6 and other frames.
  UDP datagrams now carry their destination into the summary. No
  payload is recorded.
- The service merges the summaries of a run (a cold reboot keeps adding
  to the same run) and exposes them as `NetworkRefusedSummary`:
  `VmSummary.network_refused` (UI `vm_status`, `list_vms`) and
  `AgentVmView.network_refused` (agent `vm.status`), while the VM runs
  with the allowlist or filtered Internet.
- When the run's network ends, one audit event
  `network_refused_summary` (actor `system`) with `network.refused` and a
  one-line `reason` ("3 refused attempts to 1 destination, 1 refused DNS
  query"); also an event of the session report.
- Desktop Dashboard: under a running VM on the allowlist, one line
  "Network allowlist: N refused attempts to M destinations, K refused DNS
  queries"; the destinations and names (most frequent first) on hover.

- MCP `vm_status` and `vm_list`: `network_refused` and, per endpoint,
  `aliases` (mapped from the agent view).

## Tests

GNU toolchain, 2 build jobs, no QEMU, after a code review of the change:

- `cargo test -p lightvm-proto`, `-p guest-net --lib --test stack`,
  `-p vm-core --test network --test tools`, `-p lightvm-service
  --features supervisor --lib --test network --test tools --test ipc`:
  pass. They cover alias validation (syntax, limit, uniqueness across
  endpoints, filtered Internet), aliases resolving in the stack only
  while the endpoint is allowed, the refused summary through the stack
  with its bounds and merge, the aliases passed to the stack, the summary
  record and the summary in the VM status and agent view.
- `cargo test -p lightvm-mcp --lib --test stdio --test standing --test
  session_request_race`: pass.
- `cargo test -p lightvm-desktop --lib --test vm_settings_ui --test
  agents_ui`: pass.
- Clippy `-D warnings` on the crates above (all targets; the service
  with `supervisor` on the lib and the tests listed). rustfmt adds no
  difference on the changed code.

## Real guest run (Vista VB6 lab VM, 2026-12-01)

Supervisor built from `main`, VM "Vista VB6" (Vista SP2 x86, network
mode `endpoints`, endpoint `sqlhost` with the alias `sqlalias` added for
the run and removed afterwards):

- `nslookup sqlalias` and `ping sqlalias` resolve through the DHCP search
  suffix to `sqlalias.lightvm.internal` → `10.0.2.100`, as expected for a
  single-label name; `www.example.com` gets `Non-existent domain`.
- `network_refused` in the VM status after a few minutes: NetBIOS
  broadcasts (UDP 10.0.2.255:137 and :138), DNS names the guest asked on
  its own (`time.windows.com`, the antivirus update hosts,
  `wpad.lightvm.internal`, `isatap.lightvm.internal`, a domain
  controller lookup) and the names of the test, each with counts and
  times. TCP attempts to the gateway port 21 and to `10.0.2.100:80`
  appear as `not_an_endpoint`, three SYN each. ICMP to an address that
  is not an endpoint is counted in `other_dropped`; Windows does not
  send a SYN to an address that does not answer ARP, so such attempts
  never reach the summary.

## Not verified

- The Dashboard line follows the VM list refreshes; it does not update
  on its own while nothing else changes.
