# R6-13 — Unicode typing, guest clock sync and key names after real agent use

- Execution date: 2026-12-01
- Scope: ADR-0031, ADR-0036; follow-up of R6-11
- Origin: agent session in a Windows Vista x86 guest (VB6 applications,
  GUI scenarios), backlog items 10 (keyboard input) and 11 (guest clock)
- Status: **implemented and verified in test**; typing and clock sync
  verified on a real Vista guest; Linux guest not run

## Problems reported

| # | Symptom | Cause found |
| --- | --- | --- |
| 10 | Typing worked only with an explicit layout mapping; Ctrl+A did not select in VB6 TextBoxes | keyboard tools send US key positions; the classic VB6 TextBox has no Ctrl+A handler |
| 10 | Supervisor log: ``key `period` not allowed`` | the backend allowlist accepts QEMU qcodes only (`dot`); clients guess other names |
| 11 | Guest clock far slower than the host, logs hard to correlate | no time sync after start; QEMU starts without `-rtc` options (see findings) |

## Changes

Protocol and host:

- Tools call `type_text {text}` (`ToolCall::TypeText`): capability `ui.act`,
  so input ownership, the input-event quota and the audit apply as for
  `ui_invoke`. Text 1..4096 characters, at most 16384 UTF-8 bytes, no
  control characters except `\n`, `\r`, `\t`; checked before anything is
  sent, messages name the limit. RPC deadline 5 s. The audit records
  `reason: type_text` and the byte length, never the text.
- Clock sync: control command `clock_set {unix_ms, threshold_ms}` sent by
  the control-channel worker itself, never by a caller: right after each
  authenticated connection, then every 10 minutes while it stays up
  (`CLOCK_SYNC_PERIOD`), admitted on the run like the snapshot flush.
  Reply `{"result":"clock","drift_ms","set","code"?}`; `drift_ms` is guest
  minus host before any correction. Threshold 2000 ms.
- Status: `ToolsClockStatus {checked_at, drift_ms?, corrected, error?}`,
  in the agent VM view (`AgentVmView.tools_clock`, MCP `vm_status`
  `guest_clock`). Errors: guest codes (`clock_denied`, `clock_invalid`,
  `clock_failed`, `unsupported` from older Tools), `tools_timeout`,
  `invalid_reply`. The first failure of a run is audited once
  (`tools_call`, actor `system`, feature `clock_sync`); a connection lost
  mid-check is not. The run is never affected.
- VM setting `tools.clock_sync`, on by default (stored only when off;
  checkbox in the VM settings). Reason: a user testing software with a
  guest date of its own must be able to stop the host from resetting it.
- Key names: the QEMU backend maps common aliases to the allowlisted qcode
  before validation (`period`/`full_stop` -> `dot`, `enter`/`return` ->
  `ret`, `escape` -> `esc`, `space` -> `spc`, `control` -> `ctrl`, `del`,
  `ins`, `page_up`/`pagedown`..., `backquote`/`grave`, `quote`, `win`/`super`).
  The allowlist is unchanged; an unknown name is refused with a message
  that names real qcodes. MCP `vm_keyboard_press` accepts the same new
  aliases.
- MCP: tool `vm_guest_type_text`; help (`keys`, `limits`, tool sections)
  documents reliable combinations (`home` then `shift+end`; Ctrl+A not
  supported by the classic VB6 TextBox; `vm_ui_invoke` `set_value`), qcode
  names as US key positions and layout effects, and when to prefer
  `vm_guest_type_text` over `vm_keyboard_type`.

Guest (needs the rebuilt Tools package):

- TOOLS.EXE `type_text`: UTF-8 to UTF-16, `SendInput` with
  `KEYEVENTF_UNICODE` (press and release per UTF-16 unit, a surrogate pair
  as two consecutive units), `\r\n`/`\r`/`\n` as `VK_RETURN`, `\t` as
  `VK_TAB`; lone surrogates and other control characters refused; batches
  of 64 events with 8 ms pauses. Errors `type_limit`,
  `window_unavailable`, `input_blocked` (UIPI or secure desktop; part of
  the text may have been typed).
- TOOLS.EXE `clock_set`: drift from `GetSystemTimeAsFileTime`; beyond the
  threshold enables `SeSystemtimePrivilege` (`AdjustTokenPrivileges`) and
  calls `SetSystemTime`; failure gives `set: false, code: clock_denied`
  with the drift. Host times outside 2000..9999 are never applied. No new
  DLL imports (advapi32, kernel32, user32 already allowed).
- TOOLS.PY `type_text`: `xdotool type --file -` (X11) or `wtype -`
  (Wayland), text on stdin; `unsupported` when neither is installed.
  The host waits 5 s for the reply and the supervisor engine is not
  given a longer deadline, so xdotool pauses 8 ms between keys only for
  short texts: the pauses of one call fit in 3 s (`TYPE_BUDGET_MS`;
  4096 characters type without pauses).
  `clock_set`: `time.clock_settime_ns`; `clock_denied` without root.
- Pure helpers in `guest_util.h` (`type_events`, clock conversions and
  threshold) with native tests.

## QEMU clock findings (no command-line change)

- The command line has no `-rtc` option, so QEMU's default applies: RTC
  base UTC. Windows reads the RTC as local time unless
  `RealTimeIsUniversal` is set, so a Windows guest starts shifted by the
  host's UTC offset. QEMU documents `base=localtime` as required for a
  correct date in Windows. Not changed here: it would move the boot clock
  of every existing Windows VM and imported VM by the UTC offset at once,
  and the Tools clock sync now corrects the guest after the first
  connection. Candidate for a per-guest-OS decision.
- `driftfix=slew` (QEMU: re-injects RTC interrupts lost by Windows' ACPI
  HAL) depends on the interrupt controller reporting coalesced RTC
  interrupts; whether that holds with the WHPX interrupt controller is not
  established from code or documentation. Not changed.
- Hyper-V enlightenments (`hv-time` and the others) are implemented by
  QEMU for KVM; they are not applicable under WHPX and Vista/XP do not use
  them. Not changed.
- The slow clock observed on Vista x86 is consistent with lost guest timer
  ticks (a tick-counting guest falls behind when its vCPU is not scheduled
  in time). The periodic sync bounds the error to the drift accumulated in
  10 minutes when the guest may set its clock; otherwise `drift_ms` lets
  the agent correct guest log times.

## Tests

GNU toolchain, 2 build jobs, private target directory, no QEMU, after a
code review of the change:

- `cargo test -p lightvm-proto` (`guest_text_clock`: text bounds, clock
  reply validation, `clock_sync` default and storage), `-p lightvm-tools`
  (clock check first on each connection with status and drift,
  `clock_denied` keeps the connection, sync off unless enabled,
  `type_text` needs `ui.act` and is bounded before sending),
  `-p qemu-backend --lib` (key aliases), `-p vm-core --test tools`,
  `-p lightvm-service --features supervisor --lib --test tools --test
  ipc` (`type_text` through the engine with length-only audit, clock
  failure audited once per run), `-p lightvm-mcp --lib --test stdio
  --test standing --test session_request_race`: pass.
- Clippy `-D warnings` on lightvm-proto, lightvm-tools, lightvm-mcp,
  qemu-backend, vm-core (all targets) and lightvm-service (`supervisor`,
  lib and the tests above). rustfmt adds no difference on the changed
  code.
- Native guest tests `test_util` (typing plan and clock helpers) and
  `test_backoff` built for i686 with `-Wall -Wextra -Werror`: pass.
- Tools package built with `packaging/tools/build.py` and the i686
  toolchain: import and subsystem checks pass.
- `test_guest.py` in WSL Ubuntu: 28 tests pass (clock and typing cases
  with mocked helpers, xdotool pause within the host deadline).

## Real guest run (Vista VB6 lab VM, 2026-12-01)

TOOLS.EXE built from `main` installed in the guest (user with
administrator rights, the VM's usual Tools start):

- Before the swap the old guest Tools answered the clock check with
  `unsupported`: one `tools_call` audit event, feature `clock_sync`,
  actor `system`; no repeat. The guest clock was one hour behind the
  host (14.46 against 15.46: RTC in UTC read as local time).
- After the new Tools connected the guest clock read 15.48.54 against
  the host's 15:48:55: the clock was set (`SetSystemTime` succeeded with
  this Tools process; a UAC-filtered token is still expected to give
  `clock_denied`).
- `type_text` into a VB6 TextBox (test form compiled in the guest):
  `Caffè più €5` came out as typed; two Japanese characters became `??`
  (ANSI control, code page 1252), as documented. The value read back by
  `ui_tree` matched (`'Città è ok'` after `set_value`).
- `ui_invoke` `set_value` with accented text and `invoke` of the VB6
  button worked; the button's code ran.

## Not verified

- `type_text` with surrogate pairs and UIPI refusals; `SetSystemTime`
  with a UAC-filtered token (expected `clock_denied`); XP.
- TOOLS.PY typing with real `xdotool`/`wtype`; clock as root.
- Key aliases through a real QEMU (`input-send-event` with `dot`).
- MCP `vm_guest_type_text` and `guest_clock` from a real client.
