# R6-14 — Wait primitives for agents

- Execution date: 2026-12-01
- Scope: ADR-0036 (UI inspection), guest exec; backlog item 9
- Origin: agent session in a Windows Vista x86 guest: waiting for a
  window, a text or the end of a process took screenshot loops or manual
  polling
- Status: **implemented, verified in test**; real guest not run

## Changes

Two MCP tools that poll for the agent inside the adapter. The supervisor
engine serves one call at a time, so a wait inside it would block every
other client: the adapter repeats bounded calls that already exist and
each of them is authorized, admitted and audited as before.

- `vm_wait_ui`: reads the UI tree (`ui_tree`, capability `ui.inspect`)
  until an element matching every given condition appears (`until:
  appears`, default) or no element matches (`until: disappears`).
  Conditions, at least one: `text` (contained in the name or the value,
  without regard to case), `control_type` (without regard to case),
  `automation_id` (exact). `timeout_ms` 1..120000 (default 30000),
  `interval_ms` 250..10000 (default 1000), `max_depth`/`max_nodes` as for
  `vm_ui_tree`. Result: `met`, `elapsed_ms`, `polls`, `tree` (id of the
  last tree read, so its elements work with `vm_ui_invoke`), `matches`
  (at most 20 nodes) and `truncated`. `disappears` is never met on a
  truncated tree, where an element beyond the limits is not seen.
- `vm_guest_exec_wait`: polls `exec_poll` (capability `guest.exec`) until
  `running` is false. Same `timeout_ms` and `interval_ms`. Result: `done`,
  `elapsed_ms`, `polls` and the last poll reply. The poll output is
  cumulative, so repeated polls lose nothing; the job keeps running after
  a wait that ends first.
- Bounds are checked before the first read. A read error (for example
  `tools_disconnected`) ends the wait with that error. Each read is one
  session operation (default quota 10000).
- Help: both tools in the tool list and with their own sections.

Guest Tools fix found on the real guest:

- TOOLS.EXE reported every UI element as `Custom`: the control type
  table was indexed from 30000 (the UI Automation *property* ids) instead
  of `UIA_ButtonControlTypeId` (50000). `control_type` matching in
  `vm_wait_ui` could never find a `Window` or an `Edit`. Fixed; TOOLS.PY
  is not affected (it reports AT-SPI role names).

## Real guest run (Vista VB6 lab VM, 2026-12-01)

A VB6 form compiled in the guest (TextBox, two Labels, CommandButton),
UI inspection enabled for the run:

- Before the fix every node was `Custom`; after it the tree reads
  `Window 'R614 Prova'`, `Button 'Conferma'`, `Edit` with the TextBox
  value and focus, `TitleBar` with its buttons.
- VB6 Labels are windowless and do not appear in the tree at all: their
  text (for example a result message set by the program) cannot be read
  or waited for through UI Automation. A TextBox has no name (no label
  association); its automation id is the VB6 control index.
- `vm_wait_ui` and `vm_guest_exec_wait` were not run through an MCP
  client: an agent session needs the user's approval in the app.

## Tests

GNU toolchain, 2 build jobs, no QEMU:

- `cargo test -p lightvm-mcp --lib --test stdio --test standing --test
  session_request_race`: pass, including the new unit tests (conditions
  without regard to case, text in name or value, exact automation id,
  bounds) and the catalogue checks (every tool has help, input and output
  schemas are objects, no host path fields).
- Clippy `-D warnings` on `lightvm-mcp` (all targets).
- Tools package rebuilt with `packaging/tools/build.py` (i686, import
  checks pass) and installed in the lab guest; `test_util` passes.

## Not verified

- The polling loops against a supervisor: the MCP tests have no fake
  guest Tools; the loops only reuse `vm_ui_tree` and
  `vm_guest_exec_poll` calls.
- The two MCP tools against the real guest through an approved session.
