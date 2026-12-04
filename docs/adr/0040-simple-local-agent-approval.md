# ADR-0040 — Simple local approval of agent sessions: one click, no verification code, remembered agent access, automatic pairing file (owner decision; amends ADR-0006)

- Status: Accepted (2026-12-04): implemented in the desktop app and the MCP adapter, verified in test (`apps/desktop/tests/agents_ui.rs`, `standing_ui.rs`)
- Date: 2026-12-04
- Owner: project owner

## Context

Approving an agent session took several steps: turn agent access on after every start of LightVM, open the AI Workspace, press **Pair a client…** and **Write pairing file** (a credential valid 10 minutes, to write again for every new client start), wait for the request, compare a six-digit verification code with the one the agent shows, tick a confirmation, then approve. The project owner judged it far too heavy for a program that only talks to processes of the same user on the same computer: *"I get a notification and accept, no codes, this is not the internet."*

The verification code was meant to prove that the request in the app is the one the user's agent made. Under the threat model of ADR-0006 the supervisor endpoint is a local pipe reachable by processes of the same user, and the pairing credential sits in a file readable by any program running under that account (deviation recorded in ADR-0006). A same-user program that can read the pairing file can also read what the agent prints, so the code added steps without adding a boundary the rest of the design does not already lack. The supervisor never checked the code: the approval sent by the app over IPC carries none.

## Decisions of the owner (2026-12-04)

| # | Decision |
| --- | --- |
| D1 | **One-click approval.** When a request arrives the app shows, on any page, a small dialog with the client name and purpose (plain text, bounded), the VM and what the agent will be able to do in plain words, with **Allow**, **Deny**, **Later** and **Customize…** (the full approval form). |
| D2 | **No verification code** in the local approval, anywhere in the app. |
| D3 | **Agent access remembered** across restarts of LightVM. |
| D4 | **Automatic pairing**: no "Pair a client" step; the app keeps the pairing file up to date while agent access is on. |

## Decision

- **Allow** builds the approval from the defaults of the full form: the VM the agent asked for when it names exactly one known VM, else the only VM of the catalog, else a choice in the dialog (Allow stays disabled until the user picks one); the capabilities it asked for that cannot lose work (list, status and screenshots when it asked for none); keyboard and mouse handed over at once when input is granted; 1 hour; standard limits and lease; no network endpoints, no guest Tools resources. What the agent asked for and does not receive is listed in one line. Anything else goes through **Customize…**. Several requests are shown one at a time, oldest first; the dialog waits while another dialog of the app is open or the app is closing; a refused approval shows its reason in the dialog.
- **Verification code.** Removed from the app (request card, indicator, approval form, notification). The supervisor and the IPC protocol are unchanged: `verification_code` stays in `SessionRequested` and in the adapter's structured `session_request`/`session_status` output for compatibility, and no text asks anyone to compare it.
- **Agent access.** The supervisor still starts with the switch **off** (no change on the service side). The app stores the user's choice (`agent_access` in its settings): once per connection, when it reads the switch off and the choice is on, it turns it on again. Turning the switch off from the app clears the choice; any **Emergency Stop** from the app clears it too, so access stays off until the user turns it on again.
- **Pairing file.** While the switch is on, the supervisor is connected, the unattended access state has been read and **no standing grant is live** (its credential is in the same file and is never overwritten, ADR-0039), the app requests a new pairing credential when there is none or the one written expires within 5 minutes (credential lifetime unchanged: 10 minutes), never while a request is pending, and after a failure at most every 30 s. The AI Workspace shows a status line instead of the button. Turning access off still removes the file.

## Consequences

- Still required: an explicit decision of the user for **every** session (Allow is a click, never automatic); one session at a time; the grant limits (one VM, capabilities, duration, quotas, lease, input ownership) enforced by the supervisor; Pause, Take control, Revoke and Emergency Stop; the audit log and the session reports.
- The standing grant (ADR-0039) is unchanged and remains the only way to approve sessions without a click.
- A same-user process that reads the pairing file can ask for a session while agent access is on, as before; the user sees its client name and purpose in the dialog and decides. The credential grants nothing by itself.
- ADR-0006's "MCP disabled by default at every startup" holds for the supervisor; at the app level the user's choice to leave agent access on now persists until turned off or an Emergency Stop.
