//! Backlog item 17: what the notification area icon lists and which
//! notifications a change of the supervisor state raises; opening a VM from
//! the icon. The native icon itself is checked by hand (Windows only).

mod common;

use common::{FakeSupervisor, connected, session, session_request, vm, vm_id};
use egui_kittest::Harness;
use lightvm_desktop::{
    LightVmApp, Section,
    monitor::{Notifier, Snapshot, Target},
    service::{ServiceCommand, ServiceState},
};
use lightvm_proto::{SessionState, VmState, ipc::InputOwner};

fn with_agent(input: bool) -> ServiceState {
    let mut s = connected(vec![
        vm(1, "Vista VB6", VmState::Running),
        vm(2, "Ubuntu", VmState::Running),
        vm(3, "Old", VmState::Stopped),
    ]);
    s.agents
        .sessions
        .push(session(1, 1, "Claude Code", SessionState::Active, input));
    s
}

#[test]
fn snapshot_lists_running_vms_with_the_agent_driving_them() {
    let snap = Snapshot::from_state(&with_agent(true));
    assert_eq!(snap.entries.len(), 2, "the stopped VM is not listed");
    let vista = &snap.entries[0];
    assert_eq!(vista.vm_id, vm_id(1));
    let agent = vista.agent.as_ref().expect("agent on VM 1");
    assert_eq!(agent.client_name, "Claude Code");
    assert!(agent.has_input);
    assert_eq!(
        vista.label(),
        "Vista VB6 \u{2014} agent Claude Code, has control"
    );
    assert_eq!(snap.entries[1].label(), "Ubuntu");
    assert_eq!(snap.tooltip(), "LightVM: 2 VMs running, 1 used by agents");
    // Double click: the VM driven by the agent.
    assert_eq!(snap.default_target(), Some(vm_id(1)));
}

#[test]
fn snapshot_follows_the_input_owner() {
    let mut s = with_agent(true);
    s.agents.input_owners.insert(vm_id(1), InputOwner::User);
    let snap = Snapshot::from_state(&s);
    let agent = snap.entries[0].agent.as_ref().unwrap();
    assert!(!agent.has_input, "the user took control");
    assert!(snap.entries[0].label().ends_with("you have control"));

    s.agents.sessions[0].state = SessionState::Paused;
    assert!(
        Snapshot::from_state(&s).entries[0]
            .label()
            .ends_with("paused")
    );
}

#[test]
fn tooltip_counts_waiting_requests_and_single_vm_is_the_default() {
    let mut s = connected(vec![vm(2, "Ubuntu", VmState::Running)]);
    s.agents.requests.push(session_request(5, "Claude Code"));
    let snap = Snapshot::from_state(&s);
    assert_eq!(
        snap.tooltip(),
        "LightVM: 1 VM running\n1 agent request waiting"
    );
    assert_eq!(snap.default_target(), Some(vm_id(2)));
    let none = Snapshot::from_state(&connected(vec![vm(3, "Old", VmState::Stopped)]));
    assert_eq!(none.tooltip(), "LightVM: no VM running");
    assert_eq!(none.default_target(), None);
}

#[test]
fn the_first_update_raises_nothing() {
    let mut n = Notifier::new();
    let mut s = with_agent(false);
    s.agents.requests.push(session_request(5, "Claude Code"));
    assert!(n.update(&s).is_empty(), "what already exists is not news");
    assert!(n.update(&s).is_empty());
}

#[test]
fn request_then_approval_then_vm_start() {
    let mut n = Notifier::new();
    let mut s = connected(vec![vm(1, "Vista VB6", VmState::Stopped)]);
    assert!(n.update(&s).is_empty());

    // 1. The agent asks.
    s.agents.requests.push(session_request(5, "Claude Code"));
    let out = n.update(&s);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].title, "Agent Claude Code asks to use a VM");
    assert!(
        out[0].body.ends_with("Open LightVM to allow or deny."),
        "{}",
        out[0].body
    );
    assert!(!out[0].body.contains("482-913"), "no code to compare");
    assert_eq!(out[0].target, Target::Agents);

    // 2. Approved: the request goes, the session comes.
    s.agents.requests.clear();
    s.agents
        .sessions
        .push(session(1, 1, "Claude Code", SessionState::Active, true));
    let out = n.update(&s);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].title, "Agent Claude Code is using Vista VB6");
    assert_eq!(out[0].target, Target::Console(vm_id(1)));

    // 3. The agent starts the VM.
    s.vms[0] = vm(1, "Vista VB6", VmState::Running);
    let out = n.update(&s);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].title, "Agent Claude Code started Vista VB6");
    assert_eq!(out[0].target, Target::Console(vm_id(1)));

    // Nothing new: nothing raised.
    assert!(n.update(&s).is_empty());
    // A VM started by the user is not an agent event.
    s.vms.push(vm(2, "Ubuntu", VmState::Running));
    assert!(n.update(&s).is_empty());
}

#[test]
fn agent_text_is_one_bounded_line() {
    let mut n = Notifier::new();
    let mut s = connected(vec![]);
    n.update(&s);
    let mut r = session_request(5, "Evil\nAgent");
    r.purpose = "x".repeat(500);
    s.agents.requests.push(r);
    let out = n.update(&s);
    assert_eq!(out[0].title, "Agent Evil Agent asks to use a VM");
    assert!(out[0].body.chars().count() < 200, "{}", out[0].body);
}

#[test]
fn choosing_a_vm_from_the_icon_opens_its_console() {
    let (fake, hs) = FakeSupervisor::new(with_agent(true));
    let mut app = LightVmApp::new(false);
    app.set_supervisor(fake);
    let mut h = Harness::builder()
        .with_size(egui::vec2(1100.0, 860.0))
        .build_ui_state(|ui, app: &mut LightVmApp| app.ui(ui), app);
    h.run_steps(2);
    let ctx = h.ctx.clone();
    h.state_mut()
        .open_monitor_target(&ctx, Target::Console(vm_id(1)));
    h.run_steps(2);
    assert_eq!(h.state().section(), Section::Console);
    assert!(hs.sent().contains(&ServiceCommand::OpenConsole(vm_id(1))));

    let ctx = h.ctx.clone();
    h.state_mut().open_monitor_target(&ctx, Target::Agents);
    h.run_steps(2);
    assert_eq!(h.state().section(), Section::Agents);
}
