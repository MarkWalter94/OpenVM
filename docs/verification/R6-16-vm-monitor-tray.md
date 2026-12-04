# R6-16 — VM monitor in the notification area and takeover in the report

- Execution date: 2026-12-03
- Scope: backlog item 17
- Origin: the user wants to see which VMs are running, also those opened by
  an agent, and to open one to watch the agent work and step in
- Status: **implemented, verified in test**; the icon was added on the
  Windows 11 host; menu, double click and notifications not yet checked by
  hand; no run with a real agent

## Changes

- Desktop app, `monitor.rs` (every platform, pure logic): the list of
  running VMs (starting, running, stopping) with the agent session driving
  each one (client name; agent has control, the user has control, or
  paused), the tooltip text, and the notifications raised by a change of
  the supervisor state:
  - an agent asks to use a VM (client, purpose, verification code; opens
    the AI Workspace page);
  - an agent session becomes active on a VM, also through a standing grant
    (opens the live console of that VM);
  - a VM starts inside an agent session already active (opens its console).
  The first state seen raises nothing, so restarting or reconnecting the
  app does not repeat old notifications. Agent text is reduced to one
  bounded line.
- Desktop app, `tray.rs` (Windows): icon added with `Shell_NotifyIconW` by a
  hidden window on its own thread, with the version 4 shell behaviour.
  - Click or right click: menu with one "Watch …" line per running VM, the
    waiting agent requests and "Open LightVM".
  - Double click: the console of the only running VM, else of the first VM
    driven by an agent, else the Dashboard.
  - Click on a notification: its target.
  - The icon is added again when Explorer restarts (`TaskbarCreated`).
  - Notifications are shell balloons, shown as toasts by Windows 10 and 11.
  Each choice brings the main window back (visible, not minimized, focused)
  and opens the target. The icon is on only in the desktop binary, not in
  smoke runs or tests; no new dependency (Windows bindings already in the
  lockfile, two more features).
- Watching and stepping in: the live console of an agent's VM is
  read-only while the agent has control; "Take control" and "Give control"
  already existed (`SetInputOwner`, audited as `InputControl`).
- Session report: new event `input_control` (`vm_id`, `owner`: agent, user
  or other_session as seen from the session; `by`: user or approval) in the
  report of the session that gains or loses control: control handed with
  the approval, taken back by the user, given back by the user, given to
  another session. Also shown in `vm.logs` and in the app's report view.
  The automatic return at the end of a session stays in the audit only: the
  report is already closed with the termination event.
- An agent whose input is refused because the user has control is told to
  send no input, wait and check `input_owner` with `vm_status` (supervisor
  reply and MCP adapter).

## Test

- `apps/desktop/tests/monitor_ui.rs` (7 tests): list and labels, input
  owner and pause, tooltip and waiting requests, default target of the
  double click, first update silent, request → approval → VM start
  notifications, a VM started by the user raises nothing, agent text bounded,
  opening a console and the AI Workspace from the icon.
- `lightvm-service`: `reports::tests::input_control_is_recorded_in_the_sessions_concerned`
  and `f5_reports.rs` `input_control_changes_are_in_the_session_report`
  (through IPC with a fake backend: approval with control, user takes
  control, agent input refused with `input_not_owned`, control given back,
  input accepted again, `vm.logs` line, closed report with three events).
- Real host: the release app on Windows 11 adds the icon (app log
  "notification area icon added").

- Real agent on the Vista x86 lab guest (2026-12-04, app and MCP adapter
  built from this tree, client `r617-lab` through `lightvm-mcp`): request
  notification and one-click **Allow** (ADR-0040) in 3 s; the agent typed in
  Notepad while the console was read-only; **Take control** at 14:08:27
  refused its input (`permission_denied`, told to wait); **Give control** at
  14:08:48 and it typed again. The report holds the three `input_control`
  events (approval, user, user) and no screenshots: settle samples of
  `observe_ms` enter the report only when the agent fetches their image.

## Console pointer fix found in the lab

With the guest pointer captured, the host pointer never moved: winit on
Windows clips a pointer that is both grabbed (`CursorGrab::Confined`) and
hidden to the window centre (measured: clip rectangle 1×1 pixel after the
capture click), so the console sent one position and then only buttons and
keys. The console now hides the pointer over the image without confining
it; checked by hand on the Vista guest. Refused console input is written to
the app log with the batch geometry; the supervisor logs a geometry re-read.

## Not verified

- Focus Assist / Do Not Disturb hides the toasts; the icon may sit in the
  overflow area until the user pins it.
- Closing the main window still ends the app (with the usual question when
  VMs run): the icon does not keep the app alive.
- Linux and macOS: no icon.
