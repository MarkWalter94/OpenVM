# R6-09 — Guest Tools channel lost after idle, automatic reconnection

- Execution date: 2026-10-26
- Scope: ADR-0031, ADR-0034, ADR-0038 (Tools control channel over the
  isolated guest network of ADR-0033); follow-up of R6-08
- Status: **fixed and verified in test**; real Windows 10 guest re-run open

## Symptom

During the Agilis Windows 10 x64 lab (`lab/agilis-win10-20261026`, ignored),
`TOOLS.EXE` (i686, started at logon by a scheduled task) connected, served
`exec_start`/`exec_poll` and inbox uploads for a few minutes, then the
channel dropped. From then on `guest_tools` answered `StateConflict "LightVM
Tools are not connected in the guest"` and the guest never reconnected until
a VM stop/start. Repeated on every run.

## Evidence

The supervisor audit of that lab records exactly one Tools connection per run,
closed with reason `reset_by_guest`, always 120.3 s after the last RPC:

| last `tools_call` (UTC) | `network_connection` closed | gap |
| --- | --- | --- |
| 13:16:17.311 | 13:18:17.657 | 120.3 s |
| 13:24:35.479 | 13:26:35.771 | 120.3 s |

No later connection attempt reached the host in either run.

## Cause

Three defects compose:

1. **Idle abort in the guest network stack.** `guest-net` set a 120 s
   smoltcp timeout on every guest socket, documented as "stops
   acknowledging". In smoltcp 0.14 that timeout is measured from the last
   segment *received* (`remote_last_ts`), also when nothing is in flight, so a
   healthy connection idle for 120 s was aborted. The control channel is idle
   whenever the agent driving it pauses.
2. **Lost RST.** The abort emits a single RST. After 120 s of silence the
   guest's ARP entry in the stack (60 s lifetime, refreshed only by ARP) has
   expired, so emission fails with neighbor pending; smoltcp would retry on the
   next poll, but `reap_finished` removed every `Closed` socket at once. The
   guest never learned that the connection was gone. The same single-shot RST
   applied to aborts started by the host side (`end()`). The audit label
   `reset_by_guest` is the fallback for a `Closed` socket that the stack did
   not close itself.
3. **No dead-peer detection in TOOLS.EXE.** After the handshake the control
   channel waits with `SO_RCVTIMEO=0` and no keep-alive, so the guest stayed
   blocked in `recv` forever; its reconnect loop (fixed 1 s retry) was never
   reached. The host `ControlServer` saw EOF and reported "not connected".

The R6-08 fix (host notices idle EOF from a restarted guest) covers the
opposite direction and was not involved.

## Fix

- `guest-net`: `NetConfig::guest_timeout` (default 120 s) and
  `guest_keep_alive` (default 30 s, validated shorter than the timeout).
  Guest sockets send keep-alive probes when idle; an alive guest answers them,
  so only a vanished guest is aborted.
- `guest-net`: a `Closed` socket whose RST is still unsent (remote endpoint
  set) is kept until the RST leaves or a 5 s grace expires; it no longer
  counts as a live connection nor hides a new SYN from the same port.
- `TOOLS.EXE`: `SO_KEEPALIVE` with `SIO_KEEPALIVE_VALS` 30 s / 5 s (best
  effort) on both channels; a stale connection now fails `recv` and the loop
  reconnects. Reconnect attempts back off 1, 2, 4, 8, 16, 30 s (cap) and reset
  after an authenticated connect (`apps/guest-tools/windows/backoff.h`).

## Tests

Host: Windows 11 Pro 26200, `stable-x86_64-pc-windows-gnu` toolchain (the
pinned MSVC toolchain cannot link on this workstation), separate target dir.

- `guest-net/tests/stack.rs`
  - `idle_connection_outlives_guest_timeout_with_keep_alive` (timeout 1 s,
    keep-alive 200 ms, 3 s idle, data still flows, no record). Fails without
    the keep-alive at the state assertion after the idle period.
  - `silent_guest_is_aborted_and_receives_the_reset`: a guest that stops
    answering for 2× the timeout is aborted and gets the RST when it resumes.
  - `reset_of_a_silent_guest_survives_an_expired_arp_entry`, ignored by
    default (~67 s, the ARP entry must expire). Passes with `--ignored`;
    with the previous reaping it fails waiting for the reset (77 s).
- `guest-net/tests/tools_reconnect.rs`
  `tools_channel_recovers_without_restarting_the_vm`: production
  `ControlServer` behind a `NetStack` (timeout 1 s, keep-alive 200 ms) and a
  smoltcp guest that behaves like TOOLS.EXE (hello, replies, backoff
  reconnect). In sequence: first call; 3 s idle then a call on the same
  connection; host-side `disconnect()` then guest reconnect and call; guest
  frozen 2 s then RST, reconnect and call. ~5.2 s. With keep-alive disabled it
  fails at the idle step ("idle connection must not reconnect").
- `apps/guest-tools/windows/test_backoff.c` (native): backoff sequence, cap,
  reset and overflow; `SO_KEEPALIVE` off before and on after
  `socket_keepalive` on a loopback socket. Prints `ok`. `test_exec.c`
  (PASS) and `test_json.c` still pass.

Commands:

```text
cargo test -p guest-net                       # 3 consecutive runs, all ok
cargo test -p guest-net --test stack -- --ignored
cargo test -p lightvm-tools
cargo clippy -p guest-net -p lightvm-tools --all-targets -- -D warnings
cargo check -p lightvm-service --all-features
gcc -Wall -Wextra -Werror test_backoff.c -lws2_32
```

`tools.c` + `json.c` compile and link warning-free with the production
freestanding flags for x64, and compile with `-m32`; no i686 link was done
(no `i686-w64-mingw32` toolchain or Python for `packaging/tools/build.py` on
this host).

## Not verified

- A real Windows guest re-run: idle > 120 s, then `guest_tools`, and a
  forced drop with automatic reconnect. The lab VM was in use by another job.
  The host-side fix alone already keeps an idle channel open for the existing
  TOOLS.EXE; the guest-side keep-alive/backoff needs the rebuilt i686 package.
- Windows XP keep-alive behavior; the 11 MB upload interruption was not
  reproduced separately (any pause of the client > 120 s, e.g. while hashing
  the source, matches the cause above; an RPC over the 3 s `RPC_TIMEOUT`
  closes the channel with a FIN, which the guest sees).
