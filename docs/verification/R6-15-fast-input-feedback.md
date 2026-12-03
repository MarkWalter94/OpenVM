# R6-15 — Fast keyboard input and feedback after input

- Execution date: 2026-12-03
- Scope: backlog item 18 (high priority); backlog item 16 (screenshot crop)
- Origin: agents report that typing is very slow and that after a click or a
  key they wait a fixed time before taking a screenshot, without any
  confirmation that the input did something
- Status: **verified in test and on the real Vista guest through MCP**

## Cause of the slow typing

Path of one character typed by `vm_keyboard_type`: MCP adapter → authenticated
IPC `submit` → core admission (authorization, input owner, quota, audit,
operation record) → QMP `input-send-event` → QEMU keyboard device.

- The adapter sends **one supervisor operation per character** and then
  sleeps a fixed 30 ms (`type_delay`). Each character also consumes one
  operation of the session quota (10,000 per session by default).
- The supervisor part is not the bottleneck: a keyboard batch takes about
  2 ms from IPC to QMP (`F2-01`; 1.9–3.6 ms in the run below), including
  the synchronous SQLite writes of the operation record.
- The agent IPC rate limit is 50 requests per second (burst 20): with one
  request per character an agent cannot exceed about 50 characters per
  second whatever the pause.
- The fixed pause exists because QEMU's PS/2 keyboard (the i8042 used by the
  Windows profiles) has a 16-byte queue and drops what does not fit
  (`hw/input/ps2.c`, `PS2_QUEUE_SIZE 16`): a long batch loses keys.

## Measurement on a real guest

Environment: VM "Vista VB6" (Windows Vista SP2 x86, 2 vCPU, imported from
VMware, i8042 keyboard), WHPX, QEMU 11.1.0, supervisor built from `main` on
2026-12-01, user role IPC. Notepad open in the guest; the text (letters,
digits, spaces: the same keys on US and Italian layouts) is typed through
`submit` input batches and read back from Notepad's Edit control with the
Tools `ui_tree` call, so the check is exact. Script `kb18.py` in the lab kit
(`E:\OpenVM-tests\vista-r611`, outside the repository).

Characters per batch (each character is 2 key events, 4 when shifted), pause
after each batch, 200 characters, two different texts each:

| Chars per batch | Pause | Result | Chars/s |
| --- | --- | --- | --- |
| 1 | 30 ms (today) | exact, both | 31 |
| 1 | 0 / 5 ms | exact (rate limit retries) | 131–133 |
| 2 | 0 / 5 ms | exact | 254–397 |
| 3 | 0 / 5 / 10 ms | exact | 222–1,151 |
| 4 | 5 / 10 ms | exact | 281–453 |
| 6 | 10 / 20 ms | **8–9 characters lost** | — |
| 8 | 10 / 20 ms | **55 lost, or 95 extra** (stuck keys) | — |
| 16 | 20 / 40 ms | **48–124 lost** | — |

Losses depend on the number of events in one batch, not on the pause: four
shifted characters are exactly 16 events. Batches packed by event budget,
one request every 20 ms (the agent rate limit), 400 characters, three texts
each:

| Event budget | Interval | Result | Chars/s |
| --- | --- | --- | --- |
| 12 | 20 ms | exact, 3 of 3 | 195–201 |
| 12 | 5 ms | exact, 3 of 3 | 650–735 |
| 14 | 20 ms | exact, 3 of 3 | 232–238 |
| 16 | 20 ms | exact, 3 of 3 | 266–269 |
| 12 and 16 | 20 ms, guest CPU busy (one busy loop) | exact, 6 of 6 | 195–269 |

Chosen: **at most 12 key events per batch, one batch every 20 ms**: a margin
of 4 events on the PS/2 queue, within the agent rate limit, about 200
characters per second (6.5 times today) and about one fifth of the session
operations.

## Design

- Protocol: agent call `observe` (`AgentCall::Observe`, reply
  `AgentObservation`). The supervisor captures the display as for a
  screenshot (same capability `vm.screenshot`, operation kind, audit and
  quota), keeps a fingerprint of 16-pixel tiles of the last 8 observations
  of the session and, given an earlier observation, says whether and where
  the display changed (`ScreenChange`: changed tiles and their bounding
  box). No image travels unless the agent asks for it: the capture becomes
  the session's last screenshot and its bytes can be fetched by chunks.
- MCP adapter: `vm_keyboard_type` packs key events in batches of at most 12
  and starts them on fixed 20 ms deadlines (a late wake-up shortens the
  next pause); a batch refused by the rate limit (not executed) is resent
  after the wait the service names, within bounds. The fixed 30 ms pause
  per character is gone.
- Optional `observe_ms` / `observe_image` on `vm_mouse_move`,
  `vm_mouse_click`, `vm_keyboard_press` and `vm_keyboard_type`: observation
  before the input, polls (first after 100 ms, then every 150 ms) until two
  polls in a row change at most 8 tiles, or until the time runs out; then
  the change since before the input and, if asked, the image of the changed
  region.
- `vm_screenshot` with `region` (item 16): crop in display pixels before
  scaling; a region outside the display is `invalid_argument`.

## Test

- `lightvm-service/tests/observe.rs` (8 tests): change and no change,
  region, reference unknown or from another session, geometry change, the
  last 8 observations kept, cleanup with the session, quota and audit.
- `lightvm-mcp`: unit tests for batch packing (event budget, shifted
  characters never split, order kept), deadlines, rate-limit retries and the
  settle state machine; stdio test `fast_input_feedback_and_region_crop`
  against the fake service.
- Full regression (`scripts/regression.ps1`): fmt, clippy (four
  configurations), 1,208 tests, schema, licences, SBOM: all passed.

## Real guest through MCP

Same VM and Notepad as above, release supervisor and MCP adapter built from
the working tree, a real MCP client on stdio (`r615mcp.py` in the lab kit)
with an agent session approved through IPC with `vm.input`,
`vm.screenshot` and `ui.inspect`.

Typing, 15 lines of 66 characters (1,004 characters with the line ends,
letters in both cases and digits) in a maximized Notepad: the monospace
lines have equal length, so a lost or extra key shows as a ragged right
edge or a wrong line number in the screenshot. The guest Tools were not
connected during this run (below), so no exact read-back through UI
Automation; the IPC measurements above read it back exactly.

| Adapter | Batches | Time | Chars/s | Result |
| --- | --- | --- | --- | --- |
| 30 ms pause per character (before) | 1,004 operations | about 32 s | 31 | — |
| pause of 20 ms after each send | 232 | 7.2 s | 139 | exact, 2 of 2 |
| fixed 20 ms deadlines | 232 | 4.8 s | 211 | exact, 2 of 2 |

The pause after each send lasted about 31 ms: on Windows a 20 ms sleep wakes
at the next 15.6 ms timer tick. Fixed deadlines bring it to 20.5 ms per
batch on average.

Feedback after input, `observe_ms` 2000–3000:

| Input | Changed tiles (of 1,900) | Settled after | Region |
| --- | --- | --- | --- |
| type "Prova riscontro 18" | 24 | 426 ms | text area |
| `shift` alone | 4–6 | 276–298 ms | notification area only |
| `ctrl+a` (selection) | 24 | 427 ms | text area |
| click on "File" | 156 | 427 ms | the open menu |
| `esc` | 154 | 424 ms | the closed menu |

With the first threshold (2 tiles) almost no observation settled: the
animated network icon in the notification area changes 4 tiles at every
poll, and every input ran to the end of `observe_ms` (2–3 s). With 8 tiles
the same inputs settle in about 430 ms. The region image of the menu click
shows the open File menu.

`vm_screenshot` with `region` returned a 400×120 crop of the window top; a
region wider than the display was refused with `invalid_argument`.

## Not verified and limits

- The change compares the whole display: anything else that changes
  meanwhile (a notification balloon, the clock, an animated icon) is in the
  changed tiles and widens the region. During one run a Windows Security
  Center balloon gave 105 changed tiles to a `shift` press. The help says
  so.
- A typed text with no visible change yet (slow application) is reported
  as unchanged once the screen settles: `changed: false` does not prove the
  input was lost.
- `vm_keyboard_type` maps characters with the US layout (`layout: us`):
  on a guest with the Italian layout, symbols and accented letters land on
  other keys; letters, digits and spaces are the same. Tracked in the
  backlog (item 18); `vm_guest_type_text` through Tools types any text.
- Once, `ctrl+a` sent right after a double click in Notepad's text area had
  no effect (the double click had selected a word); not reproduced and not
  explained.
- The guest Tools did not reconnect after the guest restart that preceded
  these runs: the first call returned `permission_denied`, then
  `tools_disconnected`. Tracked with backlog item 20.
- Only one guest (Vista x86, i8042 keyboard). Guests with a USB keyboard
  (`usb-kbd`) have their own queue, not measured.
