# R6-11 — Guest Tools transfers and shared folders after real agent use

- Execution date: 2026-12-01
- Scope: ADR-0031, ADR-0034, ADR-0038; follow-up of R6-09
- Origin: a day of agent-driven work in an imported Windows Vista x86 guest
  (VB6 builds, an application against SQL Server through the endpoint
  allowlist, about 40 GUI scenarios)
- Status: **implemented and verified in test**; real guest re-run and the
  i686 Tools package open

## Problems reported

| # | Symptom | Cause found |
| --- | --- | --- |
| 1 | Tools calls without an answer when Tools disconnected | IPC dispatch had no deadline; a reconnecting guest waited behind a stale connection |
| 2, 6-ter | After an interrupted upload every new upload hung until a guest reboot | stale control connection kept the guest transfer slots; slots never expired |
| 3 | `reset_by_guest` every few minutes on Vista | R6-09 (idle abort in the guest network stack), now in the product |
| 4 | Second upload with the same name neither replaced nor failed | the guest refused only at commit, and guest file errors nested in a reply were returned to the IPC client as success |
| 5 | `exec` capped at about 115 s, generic error above | 120000 ms cap on host and guest, validation message discarded |
| 6, 6-bis | 16 KiB hex chunks; a 10 MB upload never appeared, no error | small chunks; the silent nested errors of item 4 |
| 0 | Shared folders not usable | host file server closed a connection after 30 s idle and the guest did not retry; drive mapping attempted once at start |

## Changes

Host (works with the TOOLS.EXE already installed in guests):

- File chunks up to 65536 bytes (131072 hex characters); IPC frame 256 KiB;
  `list` and `read` allowed on `inbox` as well as `outbox`.
- Guest file errors become IPC errors with `details.reason`, `guest_code`
  and `operation`.
- Without `replace`, an existing inbox name fails before `begin`
  (`state_conflict`, reason `already_exists`). Commit returns
  `{size, sha256, verified}` after a verification listing.
- Upload registry per caller: sequential offsets, at most 8 open uploads,
  120 s idle expiry with a guest cancel, `file_abort`, and `tools_reset`
  (both channels closed; the guest drops its transfers and reconnects).
- A newer authenticated guest connection replaces an older one; pending
  calls fail at once with `tools_disconnected`. File RPCs time out after
  5 s, other RPCs after 3 s; every IPC Tools request is answered within
  12 s (`tools_timeout`).
- Limit errors name the limit. `exec` timeout up to 3600000 ms.
- Chunk writes and reads after the first are outside the session operation
  quota; audit per transfer (begin, commit, cancel, abort, expiry with size
  and SHA-256), failures always.
- File channel: no idle deadline between requests; still closed on
  suspend, stop and a replaced or expired grant.
- MCP: `vm_guest_files_abort`, `vm_guest_tools_reset`, share hints in
  `session_request` (in the purpose text the user approves), configured
  shares with the expected drive letter in `vm_status`.

Guest (needs the rebuilt Tools package):

- TOOLS.EXE re-checks share mappings every 30 s and after each control
  reconnect (Z: downward, not below G:), retries a file-channel request
  once when safe, answers PROPFIND with content type and dates, serves
  concurrent WebDAV connections, and runs as a single instance bound
  before any channel connects.
- Inbox: `replace` honoured with an atomic rename; `already_exists` at
  begin; `size_mismatch`, `checksum_mismatch`, `transfer_limit`; slots
  idle for 120 s released. TOOLS.PY has the same semantics and no longer
  leaks a slot.
- `exec` deadline up to 3600000 ms.

## Tests

GNU toolchain, 2 build jobs, no QEMU:

- `cargo test -p lightvm-proto -p lightvm-tools -p lightvm-mcp`: pass
  (control-channel takeover, unauthenticated connection does not replace,
  mid-call close, limit messages, file server idle and stale-grant cases).
- `cargo test -p lightvm-service --features supervisor --lib --test tools
  --test ipc --test f4 --test network --test core_path --test f2 --test f3
  --test f5_reports --test standing_grant --test user_snapshots`: pass,
  including nested error mapping, `already_exists` pre-check, receipt,
  expiry, abort, reset and the IPC deadline against a fake that behaves
  like the deployed TOOLS.EXE.
- `cargo test -p lightvm-desktop --lib transfers`: pass.
- Clippy `-D warnings` on the touched crates.
- TOOLS.EXE built for x86_64 with the production flags and
  `-Wall -Wextra -Werror`; native tests `test_util`, `test_exec`,
  `test_json`, `test_backoff` pass.
- Guest Tools package built with `packaging/tools/build.py` (Python 3.13.17,
  WinLibs GCC 16.2.0 i686 MSVCRT r3, zip SHA-256
  `805d3e022d005fe05a4bd53d80fef72fbb1f2ed8db6e14d51b6fa227980ffa8a`,
  extracted to `E:\OpenVM-tests\toolchains\winlibs-i686`): i686 link with
  `-Werror`, DLL import allowlist and PE subsystem 5.01 checks pass. Output
  `E:\OpenVM-tests\tools-package`.
- The same four native tests built as i686 and run on the host: pass.
- `test_guest.py` (18) and `test_exec.py` (6) pass under Python 3.14.4 in
  WSL Ubuntu (they are Linux tests: `O_DIRECTORY`, `/bin/sh`).

## Not verified

- A real guest: Vista WebClient drive mapping and re-mapping, Mini-Redirector
  acceptance of the PROPFIND properties, concurrent WebDAV connections,
  the single-instance mutex on XP, 64 KiB chunks against a real TOOLS.EXE,
  installation of the new package over the running Tools.
- The supervisor still serves one Tools RPC at a time; with a hung guest a
  begin or commit can take about 8 s.
- Resume after a disconnect: an upload must start again.
