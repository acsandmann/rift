use test_log::test;

use super::*;

const SCREEN: CGRect = CGRect {
    origin: CGPoint { x: 0., y: 0. },
    size: CGSize { width: 1000., height: 1000. },
};

/// One settled window per workspace, each in its own app, with the first one shown.
fn one_window_per_workspace(count: usize) -> (Apps, Reactor) {
    let (mut apps, mut reactor) = test_context();
    reactor.handle_event(space_state_event(vec![SCREEN], vec![Some(SpaceId::new(1))]));
    for idx in 0..count {
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(idx));
        apps.simulate_until_quiet(&mut reactor);
        apps.make_app_and_settle(&mut reactor, idx as i32 + 1, make_windows(1));
    }
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    let _ = apps.requests();
    (apps, reactor)
}

fn app(pid: pid_t) -> WindowId { WindowId::new(pid, 1) }

/// Switches, then moves the deadline out of reach of a slow machine.
fn switch(reactor: &mut Reactor, workspace: usize) {
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(workspace));
    for (_, held) in &mut reactor.workspace_switch_manager.held_parks {
        held.deadline = Instant::now() + Duration::from_secs(3600);
    }
}

fn ack(reactor: &mut Reactor, wid: WindowId) {
    let write = reactor.window_tx_store.get(&reactor.test_window_server_id(wid)).unwrap();
    let frame = write.target().expect("pending write");
    let event = Event::WindowFrameChanged(wid, frame, Some(write.txid), Requested(true), None);
    reactor.handle_event(event);
}

/// The windows written since the last call, and whether each write shows its window.
fn writes(apps: &mut Apps) -> Vec<(WindowId, bool)> {
    let mut writes: Vec<_> = frame_writes(apps)
        .into_iter()
        .map(|(wid, frame)| (wid, SCREEN.contains(frame.mid())))
        .collect();
    writes.sort_unstable();
    writes
}

#[test]
fn the_old_window_is_parked_once_the_new_one_has_landed() {
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    switch(&mut reactor, 1);
    assert_eq!(writes(&mut apps), [(app(2), true)]);
    reactor.arrange_test(false, Some(SpaceId::new(1)));
    assert_eq!(writes(&mut apps), [], "a later layout does not send the park");

    ack(&mut reactor, app(2));
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    assert!(reactor.workspace_switch_manager.held_parks.is_empty());
}

#[test]
fn a_silent_app_delays_the_parks_only_until_the_deadline() {
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    switch(&mut reactor, 1);
    let _ = writes(&mut apps);
    let deadline = reactor.workspace_switch_manager.held_parks[0].1.deadline;
    reactor.release_parks(deadline - Duration::from_millis(1));
    assert_eq!(writes(&mut apps), []);
    reactor.release_parks(deadline);
    assert_eq!(writes(&mut apps), [(app(1), false)]);
}

#[test]
fn a_new_switch_replaces_the_parks_and_reveals_it_supersedes() {
    let (mut apps, mut reactor) = one_window_per_workspace(3);
    switch(&mut reactor, 1);
    assert_eq!(writes(&mut apps), [(app(2), true)]);
    // Returning to workspace 0 before app(2) lands skips rewriting app(1)
    // (still onscreen) and parks app(2) immediately.
    switch(&mut reactor, 0);
    assert_eq!(writes(&mut apps), [(app(2), false)]);
    assert!(reactor.workspace_switch_manager.held_parks.is_empty());
    ack(&mut reactor, app(2));

    switch(&mut reactor, 1);
    switch(&mut reactor, 2);
    assert_eq!(writes(&mut apps), [(app(2), true), (app(3), true)]);
    ack(&mut reactor, app(3));
    assert_eq!(writes(&mut apps), [(app(1), false), (app(2), false)]);
}

#[test]
fn empty_target_mission_control_claims_and_superseded_reveals() {
    // Switching to an empty workspace parks immediately without holding.
    let (mut apps, mut reactor) = one_window_per_workspace(1);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    assert_eq!(writes(&mut apps), [(app(1), false)]);
    assert!(reactor.workspace_switch_manager.held_parks.is_empty());

    // Mission Control drops held parks.
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    switch(&mut reactor, 1);
    let _ = writes(&mut apps);
    let deadline = reactor.workspace_switch_manager.held_parks[0].1.deadline;
    reactor.handle_event(Event::MissionControlNativeEntered);
    reactor.release_parks(deadline);
    assert_eq!(writes(&mut apps), []);

    // Claimed windows are not parked when reveals land.
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    switch(&mut reactor, 1);
    let _ = writes(&mut apps);
    let claim = reactor.claim_window(
        app(1),
        crate::model::window_store::ClaimOwner(101),
        rift_protocol::WindowClaimFlags::empty(),
    );
    assert_eq!(claim, Ok(()));
    ack(&mut reactor, app(2));
    assert_eq!(writes(&mut apps), []);

    // A newer write on a revealed window stops blocking parks.
    let (mut apps, mut reactor) = one_window_per_workspace(2);
    switch(&mut reactor, 1);
    let _ = writes(&mut apps);
    let id = reactor.test_window_server_id(app(2));
    reactor.window_tx_store.begin_interactive_resize(id, SCREEN);
    reactor.release_parks(Instant::now());
    assert_eq!(writes(&mut apps), [(app(1), false)]);
}

#[test]
fn an_old_window_that_moves_during_the_hold_stays_held() {
    for animate in [false, true] {
        let (mut apps, mut reactor) = one_window_per_workspace(2);
        let (animation_tx, _animation_rx) = animation::AnimationSender::channel();
        reactor.animation_tx = animate.then_some(animation_tx);
        reactor.config.settings.animate = animate;
        switch(&mut reactor, 1);
        let _ = writes(&mut apps);

        // Its own late reveal landing, then a resize while it loads.
        let id = reactor.test_window_server_id(app(1));
        for height in [1000., 900.] {
            let frame = CGRect::new(SCREEN.origin, CGSize::new(1000., height));
            let txid = reactor.window_tx_store.get(&id).unwrap().txid;
            let up = Some(MouseState::Up);
            let event = Event::WindowFrameChanged(app(1), frame, Some(txid), Requested(false), up);
            reactor.handle_event(event);
            assert_eq!(writes(&mut apps), [], "animate: {animate}");
        }
        ack(&mut reactor, app(2));
        assert_eq!(writes(&mut apps), [(app(1), false)], "animate: {animate}");
    }
}
