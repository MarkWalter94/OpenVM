//! Agents page and agent session indicator (F4), whole app with a stand-in
//! supervisor: agent access off by default and remembered, the pairing file
//! kept up to date, the one-click approval on any page (ADR-0040), the full
//! approval form (one VM, capabilities, duration, limits, lease, input), denial,
//! pause/resume/revocation, input ownership in the console, the indicator
//! on every page (full screen console included) with the Emergency Stop,
//! the session page. No process, no IPC.

mod common;

use common::{FakeSupervisor, at, connected, session, session_id, session_request, vm, vm_id};
use egui::accesskit::Role;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT as _, Queryable as _};
use lightvm_desktop::console::{ConsoleTarget, LiveConsole};
use lightvm_desktop::pairing::PairingFile;
use lightvm_desktop::service::{
    AgentControl, AgentOp, Approval, RequestStatus, ServiceCommand, ServiceState,
};
use lightvm_desktop::settings::UiSettings;
use lightvm_desktop::{LightVmApp, Section};
use lightvm_proto::ipc::{InputOwner, SessionApproval};
use lightvm_proto::{Capability, InputEvent, SessionState, TerminationCause, VmState};

const CLIENT: &str = "claude-desktop";

fn catalog() -> ServiceState {
    connected(vec![
        vm(1, "lab", VmState::Running),
        vm(2, "ubuntu-dev", VmState::Stopped),
    ])
}

fn with_request(access: bool) -> ServiceState {
    let mut s = catalog();
    s.agents.access = Some(access);
    s.agents.sessions_loaded = true;
    s.agents.requests = vec![session_request(3, CLIENT)];
    s
}

fn with_session(state: SessionState, input: bool) -> ServiceState {
    let mut s = catalog();
    s.agents.access = Some(true);
    s.agents.sessions_loaded = true;
    s.agents.sessions = vec![session(1, 1, CLIENT, state, input)];
    if input {
        s.agents.input_owners.insert(
            vm_id(1),
            InputOwner::Agent {
                session_id: session_id(1),
            },
        );
    }
    s
}

fn app(state: ServiceState) -> (LightVmApp, common::Handles) {
    let (fake, hs) = FakeSupervisor::new(state);
    let mut app = LightVmApp::new(false);
    app.set_supervisor(fake);
    app.set_fixed_time(Some(common::now()));
    (app, hs)
}

fn harness(app: LightVmApp) -> Harness<'static, LightVmApp> {
    let mut h = Harness::builder()
        .with_size(egui::vec2(1100.0, 860.0))
        .build_ui_state(|ui, app: &mut LightVmApp| app.ui(ui), app);
    h.run_steps(4);
    h
}

fn button<'a>(h: &'a Harness<'_, LightVmApp>, label: &'a str) -> egui_kittest::Node<'a> {
    h.get_by_role_and_label(Role::Button, label)
}

fn enabled(h: &Harness<'_, LightVmApp>, label: &str) -> bool {
    !button(h, label).accesskit_node().is_disabled()
}

/// Clicks a button through AccessKit, as assistive technology does: also
/// below the fold of the long approval form, and never on a tooltip left
/// by the previous click.
fn click(h: &mut Harness<'_, LightVmApp>, label: &str) {
    button(h, label).click_accesskit();
    h.run_steps(4);
}

/// Clicks any control (checkbox, radio, choice) by label through AccessKit.
/// Closes the one-click dialog (Esc: the request is put off).
fn close_dialog(h: &mut Harness<'_, LightVmApp>) {
    h.key_press(egui::Key::Escape);
    h.run_steps(4);
}

/// Closes the one-click dialog and opens the full form of the request from
/// AI Workspace.
fn review(h: &mut Harness<'_, LightVmApp>) {
    close_dialog(h);
    if h.state().section() != Section::Agents {
        goto(h, Section::Agents);
    }
    click(h, &format!("Review the request of {CLIENT}"));
}

fn tap(h: &mut Harness<'_, LightVmApp>, label: &str) {
    h.get_by_label(label).click_accesskit();
    h.run_steps(2);
}

fn checked(h: &Harness<'_, LightVmApp>, label: &str) -> bool {
    h.get_by_label(label).accesskit_node().toggled() == Some(egui::accesskit::Toggled::True)
}

fn goto(h: &mut Harness<'_, LightVmApp>, section: Section) {
    click(h, section.label());
}

/// Commands except the periodic re-reads.
fn actions(hs: &common::Handles) -> Vec<ServiceCommand> {
    hs.actions()
        .into_iter()
        .filter(|c| {
            !matches!(
                c,
                ServiceCommand::GetAgentAccess
                    | ServiceCommand::ListSessionRequests
                    | ServiceCommand::ListSessions
                    | ServiceCommand::ListSessionReports
                    | ServiceCommand::GetSessionReport(_)
                    | ServiceCommand::GetSessionReportEvents { .. }
            )
        })
        .collect()
}

const BANNER_STOP: &str = "Emergency Stop: stop all VMs and agent sessions";

#[test]
fn agent_access_is_off_by_default_and_explains_what_it_allows() {
    let mut s = catalog();
    s.agents.access = Some(false);
    let (app, hs) = app(s);
    let mut h = harness(app);
    goto(&mut h, Section::Agents);
    assert!(!checked(&h, "Allow agent requests"));
    h.get_by_label("Turning it off ends agent sessions. VMs keep running.");
    h.get_by_label("Off");
    // No pairing file without agent access.
    h.get_by_label("Agents cannot connect.");
    assert!(h.query_by_label("Pair a client").is_none());
    h.get_by_label("No session requests.");
    h.get_by_label("No agent session is active.");
    // No text field, no indicator without sessions or requests.
    assert_eq!(common::text_fields(&h), 0);
    assert!(h.query_by_label(BANNER_STOP).is_none());

    tap(&mut h, "Allow agent requests");
    h.run_steps(4);
    assert_eq!(actions(&hs), [ServiceCommand::SetAgentAccess(true)]);
    hs.update(|s| {
        s.agents.access = Some(true);
        s.agents.control = Some(AgentControl {
            op: AgentOp::SetAccess(true),
            status: RequestStatus::Done(()),
        });
    });
    h.run_steps(4);
    assert!(checked(&h, "Allow agent requests"));
    // Remembered for the next start (ADR-0040).
    assert!(h.state().settings().agent_access);
    // Pairing file being written (the unattended access state is not read
    // yet in this test, so the app does not ask for it).
    h.get_by_label("Setting up…");

    tap(&mut h, "Allow agent requests");
    h.run_steps(4);
    assert!(!h.state().settings().agent_access);

    // Unknown state (not read yet): the switch waits.
    hs.update(|s| s.agents.access = None);
    h.run_steps(4);
    assert!(
        h.get_by_label("Allow agent requests")
            .accesskit_node()
            .is_disabled()
    );
}

/// Catalog with agent access on and the unattended access read (none).
fn access_on() -> ServiceState {
    let mut s = catalog();
    s.agents.access = Some(true);
    s.agents.standing.loaded = true;
    s
}

fn pairing_file(expires_at: lightvm_proto::UtcTimestamp) -> RequestStatus<PairingFile> {
    RequestStatus::Done(PairingFile {
        path: r"C:\Users\u\AppData\Local\LightVM\pairing\pairing.json".into(),
        expires_at,
    })
}

#[test]
fn pairing_file_is_written_and_renewed_while_access_is_on() {
    let (app, hs) = app(access_on());
    let mut h = harness(app);
    // No pairing yet: written at once, once (the request is pending).
    assert_eq!(hs.pairings(), 1);
    h.run_steps(4);
    assert_eq!(hs.pairings(), 1);
    goto(&mut h, Section::Agents);
    h.get_by_label("Setting up…");
    assert!(h.query_by_label("Pair a client").is_none());

    // Written, valid 10 minutes: nothing more, the status says so; the
    // credential itself is never shown.
    hs.update(|s| s.agents.pairing = pairing_file(at(600)));
    h.run_steps(4);
    assert_eq!(hs.pairings(), 1);
    h.get_by_label("Agents can connect");
    assert_eq!(common::text_fields(&h), 0);

    // Less than 5 minutes left: renewed.
    hs.update(|s| s.agents.pairing = pairing_file(at(299)));
    h.run_steps(4);
    assert_eq!(hs.pairings(), 2);

    // Failed: the reason, and no new attempt before the retry interval.
    hs.update(|s| {
        s.agents.pairing =
            RequestStatus::Failed(lightvm_desktop::service::Failure::new("disk full"))
    });
    h.run_steps(4);
    assert_eq!(hs.pairings(), 2);
    h.get_by_label_contains("Connection setup failed: disk full.");
    h.state_mut().set_pairing_retry(std::time::Duration::ZERO);
    h.run_steps(1);
    assert_eq!(hs.pairings(), 3, "retried after the interval");

    // Agent access off: nothing written.
    hs.update(|s| {
        s.agents.access = Some(false);
        s.agents.pairing = RequestStatus::Idle;
    });
    h.run_steps(4);
    assert_eq!(hs.pairings(), 3);
    h.get_by_label("Agents cannot connect.");
}

#[test]
fn no_pairing_before_the_unattended_access_is_read() {
    let mut s = access_on();
    s.agents.standing.loaded = false;
    let (app, hs) = app(s);
    let mut h = harness(app);
    h.run_steps(4);
    assert_eq!(hs.pairings(), 0, "its pairing file could be replaced");
    hs.update(|s| s.agents.standing.loaded = true);
    h.run_steps(4);
    assert_eq!(hs.pairings(), 1);
}

#[test]
fn remembered_access_is_turned_on_again_once_per_connection() {
    let mut s = catalog();
    s.agents.access = None;
    let (mut a, hs) = app(s);
    a.set_settings(
        UiSettings {
            agent_access: true,
            ..UiSettings::default()
        },
        None,
        None,
    );
    let mut h = harness(a);
    let turned_on = |hs: &common::Handles| {
        hs.sent()
            .iter()
            .filter(|c| **c == ServiceCommand::SetAgentAccess(true))
            .count()
    };
    // Not read yet: nothing.
    assert_eq!(turned_on(&hs), 0);
    // Read off (supervisor start): turned on once, even if it stays off.
    hs.update(|s| s.agents.access = Some(false));
    h.run_steps(4);
    assert_eq!(turned_on(&hs), 1);
    h.run_steps(4);
    assert_eq!(turned_on(&hs), 1);
    // Reconnection: once more.
    hs.update(|s| s.connected = false);
    h.run_steps(4);
    hs.update(|s| s.connected = true);
    h.run_steps(4);
    assert_eq!(turned_on(&hs), 2);
    assert!(
        hs.sent()
            .iter()
            .all(|c| *c != ServiceCommand::SetAgentAccess(false))
    );

    // Not left on by the user: never turned on.
    let mut s = catalog();
    s.agents.access = Some(false);
    let (a, hs) = app(s);
    let mut h = harness(a);
    h.run_steps(4);
    assert_eq!(turned_on(&hs), 0);
}

#[test]
fn emergency_stop_turns_the_remembered_access_off() {
    let dir = std::env::temp_dir().join(format!("lightvm-agent-access-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("settings.json");
    let (mut a, hs) = app(with_session(SessionState::Active, false));
    a.set_settings(
        UiSettings {
            agent_access: true,
            ..UiSettings::default()
        },
        Some(file.clone()),
        None,
    );
    let mut h = harness(a);
    click(&mut h, BANNER_STOP);
    assert!(actions(&hs).contains(&ServiceCommand::EmergencyStop));
    assert!(!h.state().settings().agent_access);
    assert!(!UiSettings::load(&file).0.agent_access, "saved");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn request_is_approved_with_one_vm_and_the_chosen_limits() {
    let (app, hs) = app(with_request(true));
    let mut h = harness(app);
    // The one-click dialog on the Dashboard has only Allow and Deny; the
    // full form is in AI Workspace (Customize… on the request).
    assert_eq!(h.state().quick_approval(), Some(3));
    assert!(h.query_by_label("Customize…").is_none());
    review(&mut h);
    assert_eq!(h.state().section(), Section::Agents);
    assert_eq!(h.state().reviewing(), Some(3));
    assert_eq!(h.state().quick_approval(), None);
    assert!(!h.state().dialog_open());
    // The request: client, purpose as text, what it asks for; no code.
    h.get_by_label(CLIENT);
    h.get_by_label("Check that the text editor saves a file in the home folder");
    h.get_by_label_contains("Asks for lab:");
    h.get_by_label("expires in 4:12");
    assert!(h.query_by_label_contains("482-913").is_none());

    let approve = format!("Approve the session of {CLIENT}");
    // The VM asked for is preselected: ready at once.
    assert!(enabled(&h, &approve));
    assert!(checked(&h, "lab"));
    assert!(!checked(&h, "ubuntu-dev"));
    // Everything requested is ticked, reset too (Customize narrows it).
    assert!(checked(&h, "Take screenshots"));
    assert!(checked(&h, "Use keyboard and mouse"));
    assert!(checked(&h, "Reset the VM"));
    assert!(!checked(&h, "Stop the VM"));
    assert_eq!(
        h.query_all_by_label("Can lose unsaved work").count(),
        3,
        "stop, reset and baseline restore marked"
    );
    assert_eq!(common::text_fields(&h), 0);

    // Choices: other VM, 4 hours, small limits, 5 s; input handed over
    // at once as in the one-click approval.
    tap(&mut h, "ubuntu-dev");
    assert!(checked(&h, "Give control now"));
    tap(&mut h, "4 hours");
    tap(&mut h, "Small");
    tap(&mut h, "5 s");
    h.run_steps(4);
    h.get_by_label("1,000 operations, 20,000 input events, 200 screenshots");
    assert!(enabled(&h, &approve));
    click(&mut h, &approve);
    let expected = SessionApproval {
        tools: Default::default(),
        vm_id: vm_id(2),
        capabilities: [
            Capability::VmList,
            Capability::VmStatus,
            Capability::VmReset,
            Capability::VmScreenshot,
            Capability::VmInput,
        ]
        .into(),
        duration_s: 4 * 3600,
        quotas: Some(lightvm_desktop::agents::QuotaPreset::Small.quotas()),
        lease_ms: Some(5_000),
        give_input: true,
        network_endpoints: Vec::new(),
    };
    assert_eq!(
        actions(&hs),
        [ServiceCommand::ApproveSession {
            request_id: 3,
            approval: expected,
        }]
    );
    h.get_by_label("Working…");
    assert!(!enabled(&h, &approve));

    // Refused (another session): the form stays, with the reason.
    hs.update(|s| {
        s.agents.approval = Some(Approval {
            request_id: 3,
            status: RequestStatus::Failed(lightvm_desktop::service::Failure::coded(
                lightvm_proto::ErrorCode::ResourceLimit,
                "one live session",
            )),
        });
    });
    h.run_steps(4);
    h.get_by_label("Another agent session is active. End it first.");
    assert!(enabled(&h, &approve));

    // Approved: the form closes, the session is listed.
    hs.update(|s| {
        s.agents.approval = Some(Approval {
            request_id: 3,
            status: RequestStatus::Done(session_id(1)),
        });
        s.agents.requests.clear();
        s.agents.sessions = vec![session(1, 2, CLIENT, SessionState::Active, true)];
    });
    h.run_steps(4);
    assert_eq!(h.state().reviewing(), None);
    h.get_by_label("No session requests.");
    h.get_by_label("VM ubuntu-dev \u{b7} 52 min left");
    h.get_by_label(
        "12 of 10,000 operations \u{b7} 340 of 200,000 input events \u{b7} 4 of 2,000 screenshots",
    );
}

/// ADR-0033: the endpoints of the chosen VM are offered unticked; ticking
/// one grants `network.endpoints` with exactly that endpoint; the request's
/// hint is shown; a NAT VM that runs is flagged.
#[test]
fn network_endpoints_are_granted_only_when_ticked() {
    let mut s = with_request(true);
    s.agents.requests[0].requested_endpoints = vec!["sql.lan".into()];
    s.vms[0].config.network = lightvm_proto::NetworkProfile::Endpoints;
    s.vms[0].config.endpoints = vec![
        lightvm_proto::NetworkEndpoint {
            name: "sql.lan".into(),
            host: "sqlserver.corp.example".into(),
            port: 1433,
            virtual_ip: std::net::Ipv4Addr::new(10, 0, 2, 100),
            aliases: Vec::new(),
        },
        lightvm_proto::NetworkEndpoint {
            name: "wcf".into(),
            host: "127.0.0.1".into(),
            port: 8733,
            virtual_ip: std::net::Ipv4Addr::new(10, 0, 2, 101),
            aliases: Vec::new(),
        },
    ];
    let (a1, hs) = app(s);
    let mut h = harness(a1);
    // The one-click approval grants the endpoints asked for, without a
    // list to read.
    assert!(h.query_by_label_contains("Network").is_none());
    assert!(h.query_by_label_contains("Not included").is_none());
    review(&mut h);
    h.get_by_label_contains("Network: sql.lan.");
    let sql = "sql.lan \u{2192} sqlserver.corp.example:1433";
    let wcf = "wcf \u{2192} 127.0.0.1:8733";
    assert!(checked(&h, sql), "asked for: ticked");
    assert!(!checked(&h, wcf), "not asked for");
    h.get_by_label("Ticked endpoints receive whatever the guest sends.");
    click(&mut h, &format!("Approve the session of {CLIENT}"));
    let sent: Vec<SessionApproval> = actions(&hs)
        .into_iter()
        .filter_map(|c| match c {
            ServiceCommand::ApproveSession { approval, .. } => Some(approval),
            _ => None,
        })
        .collect();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].capabilities.contains(&Capability::NetworkEndpoints));
    assert_eq!(sent[0].network_endpoints, ["sql.lan"]);

    // Another VM without endpoints: nothing to tick, no capability.
    let mut s = with_request(true);
    s.vms[0].config.network = lightvm_proto::NetworkProfile::Nat;
    s.vms[0].config.endpoints = vec![lightvm_proto::NetworkEndpoint {
        name: "sql.lan".into(),
        host: "127.0.0.1".into(),
        port: 1433,
        virtual_ip: std::net::Ipv4Addr::new(10, 0, 2, 100),
        aliases: Vec::new(),
    }];
    let (a2, _hs) = app(s);
    let mut h = harness(a2);
    review(&mut h);
    h.get_by_label_contains("agents cannot use its NAT network");
    tap(&mut h, "ubuntu-dev");
    h.get_by_label("No endpoints in the VM settings: offline.");
}

#[test]
fn request_can_be_denied_from_the_card_and_from_the_form() {
    let (app, hs) = app(with_request(true));
    let mut h = harness(app);
    goto(&mut h, Section::Agents);
    // Put off the one-click dialog: the request stays on the page.
    close_dialog(&mut h);
    assert_eq!(h.state().quick_approval(), None);
    click(&mut h, &format!("Deny the request of {CLIENT}"));
    assert_eq!(actions(&hs), [ServiceCommand::DenySession(3)]);
    hs.clear();
    click(&mut h, &format!("Review the request of {CLIENT}"));
    click(&mut h, &format!("Deny the request of {CLIENT}"));
    assert_eq!(actions(&hs), [ServiceCommand::DenySession(3)]);
    assert_eq!(h.state().reviewing(), None);
    // Closed by the supervisor (denied, expired or withdrawn): gone.
    hs.update(|s| s.agents.requests.clear());
    h.run_steps(4);
    h.get_by_label("No session requests.");
}

#[test]
fn session_can_be_paused_resumed_and_revoked_with_confirmation() {
    let (app, hs) = app(with_session(SessionState::Active, false));
    let mut h = harness(app);
    let banner =
        "Agent session active on lab \u{b7} claude-desktop \u{b7} control: you \u{b7} 52 min left";
    h.get_by_label(banner);
    click(&mut h, "Pause the agent session");
    assert_eq!(actions(&hs), [ServiceCommand::PauseSession(session_id(1))]);
    hs.clear();
    hs.update(|s| {
        s.agents.sessions[0].state = SessionState::Paused;
        s.agents.control = Some(AgentControl {
            op: AgentOp::Pause(session_id(1)),
            status: RequestStatus::Done(()),
        });
    });
    h.run_steps(4);
    h.get_by_label_contains("Agent session paused on lab");
    click(&mut h, "Resume the agent session");
    assert_eq!(actions(&hs), [ServiceCommand::ResumeSession(session_id(1))]);
    hs.clear();
    hs.update(|s| {
        s.agents.sessions[0].state = SessionState::Active;
        s.agents.control = Some(AgentControl {
            op: AgentOp::Resume(session_id(1)),
            status: RequestStatus::Done(()),
        });
    });
    h.run_steps(4);

    // Revoke from the Agents page: confirmation first, nothing sent on
    // Cancel.
    goto(&mut h, Section::Agents);
    click(&mut h, &format!("Revoke the session of {CLIENT}"));
    assert!(h.state().dialog_open());
    h.get_by_label("Revoke the session of \u{201c}claude-desktop\u{201d}?");
    h.get_by_label_contains("The VM keeps running.");
    // The dialog blocks the window, but the Emergency Stop stays reachable
    // above it (pointer click, as the user does).
    button(&h, "Emergency Stop: stop all VMs and agent sessions now").click();
    h.run_steps(4);
    assert_eq!(actions(&hs), [ServiceCommand::EmergencyStop]);
    assert!(h.state().dialog_open());
    hs.clear();
    click(&mut h, "Cancel");
    assert!(!h.state().dialog_open());
    assert!(actions(&hs).is_empty());
    click(&mut h, &format!("Revoke the session of {CLIENT}"));
    click(&mut h, "Revoke session");
    assert_eq!(actions(&hs), [ServiceCommand::RevokeSession(session_id(1))]);
    h.get_by_label("Working…");
    hs.update(|s| {
        s.agents.control = Some(AgentControl {
            op: AgentOp::Revoke(session_id(1)),
            status: RequestStatus::Done(()),
        });
        s.agents.sessions[0].state = SessionState::Terminated;
        s.agents.sessions[0].termination = Some(TerminationCause::Revoked);
    });
    h.run_steps(4);
    assert!(!h.state().dialog_open());
    // The indicator is gone with the session; it is in the history.
    assert!(h.query_by_label(BANNER_STOP).is_none());
    h.get_by_label("Session history");
    h.get_by_label_contains("revoked by you");
}

#[test]
fn indicator_is_on_every_page_with_the_emergency_stop() {
    let (fake, hs) = FakeSupervisor::new(with_session(SessionState::Active, true));
    let console = LiveConsole::synthetic(
        ConsoleTarget {
            vm_id: vm_id(1),
            vm_name: "lab".into(),
            run_id: common::run_id(1),
        },
        common::deterministic_frame(1280, 800),
    );
    let mut app = LightVmApp::with_live_console(console);
    app.set_supervisor(fake);
    app.set_fixed_time(Some(common::now()));
    let mut h = harness(app);
    let banner = "Agent session active on lab \u{b7} claude-desktop \u{b7} control: agent \u{b7} 52 min left";
    for s in [
        Section::Dashboard,
        Section::Console,
        Section::Agents,
        Section::Settings,
    ] {
        goto(&mut h, s);
        h.get_by_label(banner);
        assert!(enabled(&h, BANNER_STOP), "{s:?}");
        assert!(enabled(&h, "Pause the agent session"));
        assert!(enabled(&h, "Revoke the agent session"));
        assert!(enabled(&h, "Take keyboard and mouse back from the agent"));
        hs.clear();
        click(&mut h, BANNER_STOP);
        assert_eq!(actions(&hs), [ServiceCommand::EmergencyStop], "{s:?}");
    }
    // Full screen console: side panel hidden, indicator still there.
    goto(&mut h, Section::Console);
    click(&mut h, "Full screen");
    assert!(h.state().fullscreen());
    assert!(
        h.query_by_role_and_label(Role::Button, "Settings")
            .is_none()
    );
    h.get_by_label(banner);
    hs.clear();
    click(&mut h, BANNER_STOP);
    assert_eq!(actions(&hs), [ServiceCommand::EmergencyStop]);
    // Even with the supervisor disconnected the button stays clickable.
    hs.update(|s| s.connected = false);
    h.run_steps(4);
    assert!(enabled(&h, BANNER_STOP));
    // Details from the indicator: the session page.
    click(&mut h, "Open the agent session");
    assert_eq!(h.state().section(), Section::Agents);
    assert_eq!(h.state().agent_session(), Some(session_id(1)));
    assert!(!h.state().fullscreen());
}

fn key_events(hs: &common::Handles) -> usize {
    hs.sent()
        .into_iter()
        .filter_map(|c| match c {
            ServiceCommand::Input(b) => Some(b.events),
            _ => None,
        })
        .flatten()
        .filter(|e| matches!(e, InputEvent::Key(_)))
        .count()
}

fn type_a(h: &mut Harness<'_, LightVmApp>) {
    for pressed in [true, false] {
        h.event(egui::Event::Key {
            key: egui::Key::A,
            physical_key: Some(egui::Key::A),
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
    }
    h.run_steps(4);
    common::settle(h, |a| a);
}

#[test]
fn console_input_is_not_sent_while_the_agent_has_control() {
    let (fake, hs) = FakeSupervisor::new(with_session(SessionState::Active, false));
    let console = LiveConsole::synthetic(
        ConsoleTarget {
            vm_id: vm_id(1),
            vm_name: "lab".into(),
            run_id: common::run_id(1),
        },
        common::deterministic_frame(1280, 800),
    );
    let mut app = LightVmApp::with_live_console(console);
    app.set_supervisor(fake);
    app.set_fixed_time(Some(common::now()));
    app.set_section(Section::Console);
    let mut h = harness(app);
    // The user types: sent.
    h.get_by_label("Console of lab").click();
    h.run_steps(4);
    type_a(&mut h);
    assert_eq!(key_events(&hs), 2);
    assert!(
        h.query_by_label("Take keyboard and mouse control back")
            .is_none()
    );

    // Hand input to the agent from the indicator.
    hs.clear();
    click(&mut h, "Give keyboard and mouse to the agent");
    assert_eq!(
        actions(&hs),
        [ServiceCommand::SetInputOwner {
            vm_id: vm_id(1),
            owner: InputOwner::Agent {
                session_id: session_id(1)
            },
        }]
    );
    // The supervisor reports the new owner (event).
    hs.update(|s| {
        s.agents.input_owners.insert(
            vm_id(1),
            InputOwner::Agent {
                session_id: session_id(1),
            },
        );
        s.agents.sessions[0].input_owner = true;
    });
    h.run_steps(4);
    h.get_by_label_contains("Input controlled by the agent \u{201c}claude-desktop\u{201d}");
    assert!(h.state().live_console().unwrap().input_blocked());
    hs.clear();
    h.get_by_label("Console of lab").click();
    h.run_steps(4);
    type_a(&mut h);
    let pointer = egui::pos2(500.0, 500.0);
    h.hover_at(pointer);
    h.run_steps(4);
    assert!(
        hs.sent()
            .iter()
            .all(|c| !matches!(c, ServiceCommand::Input(_))),
        "user input sent while the agent has control: {:?}",
        hs.sent()
    );

    // Take control: request, then the owner event restores the input.
    click(&mut h, "Take keyboard and mouse control back");
    assert_eq!(
        actions(&hs),
        [ServiceCommand::SetInputOwner {
            vm_id: vm_id(1),
            owner: InputOwner::User,
        }]
    );
    h.get_by_label("Take keyboard and mouse control back");
    assert!(
        !enabled(&h, "Take keyboard and mouse control back"),
        "taking"
    );
    hs.update(|s| {
        s.agents.control = Some(AgentControl {
            op: AgentOp::InputOwner(vm_id(1), InputOwner::User),
            status: RequestStatus::Done(()),
        });
        s.agents.input_owners.insert(vm_id(1), InputOwner::User);
        s.agents.sessions[0].input_owner = false;
    });
    h.run_steps(4);
    assert!(
        h.query_by_label("Take keyboard and mouse control back")
            .is_none()
    );
    assert!(!h.state().live_console().unwrap().input_blocked());
    hs.clear();
    h.get_by_label("Console of lab").click();
    h.run_steps(4);
    type_a(&mut h);
    assert_eq!(key_events(&hs), 2, "input sent again");
}

#[test]
fn session_page_shows_objective_limits_and_events() {
    let mut s = with_session(SessionState::Active, true);
    s.agents
        .record(at(-8 * 60), Some(session_id(1)), "Session started".into());
    s.agents.record(
        at(-7 * 60),
        Some(session_id(1)),
        "Keyboard and mouse handed to the agent".into(),
    );
    s.agents
        .record(at(-60), None, "Agent access turned on".into());
    let (a2, _hs) = app(s);
    let mut h = harness(a2);
    goto(&mut h, Section::Agents);
    click(&mut h, &format!("Details of the session of {CLIENT}"));
    h.get_by_label("Session \u{b7} claude-desktop");
    h.get_by_label("Agent session on lab");
    h.get_by_label("Check that the text editor saves a file in the home folder");
    h.get_by_label("Take screenshots");
    h.get_by_label("From 2026-10-11 09:04 UTC to 2026-10-11 10:04 UTC");
    h.get_by_label("09:04:00 UTC");
    h.get_by_label("Session started");
    h.get_by_label("Keyboard and mouse handed to the agent");
    // Events of other sessions or of the switch are not mixed in.
    assert!(h.query_by_label("Agent access turned on").is_none());
    assert_eq!(common::text_fields(&h), 0);
    click(&mut h, "Back to Agents");
    assert_eq!(h.state().agent_session(), None);
}

#[test]
fn agents_page_without_supervisor_explains_why() {
    let mut app = LightVmApp::new(false);
    app.set_section(Section::Agents);
    let h = harness(app);
    h.get_by_label("Supervisor not running.");
}

const ALLOW_TITLE: &str = "Allow \u{201c}claude-desktop\u{201d} to use a VM?";

/// The approval the one-click Allow sends for `session_request` on `vm`:
/// everything asked for (list, status, screen, input and reset), keyboard
/// and mouse handed over, the default duration, limits and lease.
fn safe_approval(vm: lightvm_proto::VmId) -> SessionApproval {
    SessionApproval {
        tools: Default::default(),
        vm_id: vm,
        capabilities: [
            Capability::VmList,
            Capability::VmStatus,
            Capability::VmReset,
            Capability::VmScreenshot,
            Capability::VmInput,
        ]
        .into(),
        duration_s: 3600,
        quotas: None,
        lease_ms: None,
        give_input: true,
        network_endpoints: Vec::new(),
    }
}

#[test]
fn new_request_is_allowed_in_one_click_from_the_dashboard() {
    let (app, hs) = app(catalog());
    let mut h = harness(app);
    assert_eq!(h.state().quick_approval(), None);
    // A request arrives while the user is on the Dashboard.
    hs.update(|s| {
        s.agents.access = Some(true);
        s.agents.requests = vec![session_request(3, CLIENT)];
    });
    h.run_steps(4);
    assert_eq!(h.state().section(), Section::Dashboard);
    assert_eq!(h.state().quick_approval(), Some(3));
    assert!(h.state().dialog_open());
    h.get_by_label(ALLOW_TITLE);
    h.get_by_label("Check that the text editor saves a file in the home folder");
    h.get_by_label("VM: lab");
    // Only Allow and Deny: no list of permissions, no boxes.
    assert!(h.query_by_label_contains("Take screenshots").is_none());
    assert!(h.query_by_label_contains("Not included").is_none());
    assert!(h.query_by_label("Customize…").is_none());
    assert!(h.query_by_label("Later").is_none());
    // No code to compare, no text field.
    assert!(h.query_by_label_contains("482-913").is_none());
    assert_eq!(common::text_fields(&h), 0);

    click(&mut h, "Allow");
    assert_eq!(
        actions(&hs),
        [ServiceCommand::ApproveSession {
            request_id: 3,
            approval: safe_approval(vm_id(1)),
        }]
    );
    h.get_by_label("Working…");
    assert!(!enabled(&h, "Allow"));

    // Refused: the reason in the dialog, Allow again possible.
    hs.update(|s| {
        s.agents.approval = Some(Approval {
            request_id: 3,
            status: RequestStatus::Failed(lightvm_desktop::service::Failure::coded(
                lightvm_proto::ErrorCode::ResourceLimit,
                "one live session",
            )),
        });
    });
    h.run_steps(4);
    h.get_by_label("Another agent session is active. End it first.");
    assert!(enabled(&h, "Allow"));

    // Approved: the request goes, the dialog with it.
    hs.update(|s| {
        s.agents.approval = Some(Approval {
            request_id: 3,
            status: RequestStatus::Done(session_id(1)),
        });
        s.agents.requests.clear();
        s.agents.sessions = vec![session(1, 1, CLIENT, SessionState::Active, true)];
    });
    h.run_steps(4);
    assert_eq!(h.state().quick_approval(), None);
    assert!(h.query_by_label(ALLOW_TITLE).is_none());
}

#[test]
fn failed_allow_of_a_request_gone_meanwhile_is_explained() {
    let (app, hs) = app(with_request(true));
    let mut h = harness(app);
    click(&mut h, "Allow");
    hs.update(|s| {
        s.agents.requests.clear();
        s.agents.approval = Some(Approval {
            request_id: 3,
            status: RequestStatus::Failed(lightvm_desktop::service::Failure::coded(
                lightvm_proto::ErrorCode::NotFound,
                "gone",
            )),
        });
    });
    h.run_steps(4);
    h.get_by_label("The session was not allowed");
    h.get_by_label_contains("The request is no longer waiting");
    click(&mut h, "Close");
    assert_eq!(h.state().quick_approval(), None);
    assert!(!h.state().dialog_open());
}

#[test]
fn deny_from_the_dialog_and_one_request_at_a_time() {
    let mut s = with_request(true);
    let mut second = session_request(4, "other-agent");
    second.requested_at = at(-10);
    s.agents.requests.push(second);
    let (app, hs) = app(s);
    let mut h = harness(app);
    // Oldest first.
    h.get_by_label(ALLOW_TITLE);
    click(&mut h, "Deny");
    assert_eq!(actions(&hs), [ServiceCommand::DenySession(3)]);
    // Still listed until the supervisor confirms: the dialog moves on.
    assert_eq!(h.state().quick_approval(), Some(4));
    h.get_by_label("Allow \u{201c}other-agent\u{201d} to use a VM?");
    hs.clear();
    close_dialog(&mut h);
    assert_eq!(h.state().quick_approval(), None);
    assert!(actions(&hs).is_empty(), "closing sends nothing");
    // The indicator still says a request waits, without a code.
    h.get_by_label("Agent \u{201c}claude-desktop\u{201d} asks for a session (and 1 more)");
    // From the AI Workspace the dialog comes back on request.
    goto(&mut h, Section::Agents);
    assert_eq!(h.state().quick_approval(), None);
    click(&mut h, "Allow the request of other-agent");
    assert_eq!(h.state().quick_approval(), Some(4));
    click(&mut h, "Allow");
    assert!(matches!(
        actions(&hs).as_slice(),
        [ServiceCommand::ApproveSession { request_id: 4, .. }]
    ));
}

#[test]
fn ambiguous_vm_must_be_chosen() {
    let mut s = with_request(true);
    s.agents.requests[0].requested_vms = Vec::new();
    let (mut a, hs) = app(s);
    a.set_section(Section::Agents);
    let mut h = harness(a);
    h.get_by_label("Choose a VM:");
    assert!(!enabled(&h, "Allow"));
    tap(&mut h, "ubuntu-dev");
    h.run_steps(2);
    assert!(enabled(&h, "Allow"));
    click(&mut h, "Allow");
    assert_eq!(
        actions(&hs),
        [ServiceCommand::ApproveSession {
            request_id: 3,
            approval: safe_approval(vm_id(2)),
        }]
    );

    // Two known VMs asked for: only those are offered.
    let mut s = with_request(true);
    s.vms.push(vm(3, "win11", VmState::Stopped));
    s.agents.requests[0].requested_vms = vec![vm_id(1), vm_id(3)];
    let (mut a, _hs) = app(s);
    a.set_section(Section::Agents);
    let h = harness(a);
    h.get_by_label("win11");
    assert!(h.query_by_label("ubuntu-dev").is_none());

    // A single VM in the catalog: preselected.
    let mut s = with_request(true);
    s.vms.truncate(1);
    s.agents.requests[0].requested_vms = Vec::new();
    let (a, _hs) = app(s);
    let h = harness(a);
    h.get_by_label("VM: lab");
    assert!(enabled(&h, "Allow"));
}

#[test]
fn no_dialog_over_another_dialog_or_while_closing() {
    let (app, hs) = app(with_session(SessionState::Active, false));
    let mut h = harness(app);
    goto(&mut h, Section::Agents);
    click(&mut h, &format!("Revoke the session of {CLIENT}"));
    assert!(h.state().dialog_open());
    hs.update(|s| s.agents.requests = vec![session_request(3, "other-agent")]);
    h.run_steps(4);
    assert_eq!(h.state().quick_approval(), None);
    click(&mut h, "Cancel");
    h.run_steps(2);
    assert_eq!(h.state().quick_approval(), Some(3));
    // The Emergency Stop stays reachable above it.
    button(&h, "Emergency Stop: stop all VMs and agent sessions now");

    // Supervisor disconnected: nothing to decide.
    hs.update(|s| s.connected = false);
    h.run_steps(4);
    assert_eq!(h.state().quick_approval(), None);
}
