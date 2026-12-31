use test_log::test;

use super::*;

fn stack<const N: usize>() -> (Apps, Reactor, SpaceId, [WindowId; N]) {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    set_layout_mode(&mut reactor, LayoutMode::Stack);
    let mut windows = std::array::from_fn(|i| WindowId::new(11 + pid_t::try_from(i).unwrap(), 1));
    for window in windows {
        apps.make_app_and_settle(&mut reactor, window.pid, make_windows(1));
    }

    let origin = |window| reactor.windows.window(window).unwrap().frame_monotonic.origin;
    windows.sort_by(|&a, &b| {
        let (a, b) = (origin(a), origin(b));
        a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y))
    });

    (apps, reactor, space, windows)
}

fn observe_stack<const N: usize>(
    reactor: &mut Reactor,
    space: SpaceId,
    order: [WindowId; N],
    reordered: WindowId,
) {
    let ids = order.map(|window| reactor.test_window_server_id(window));
    let _order = override_space_window_list(space, &ids);
    reactor.handle_loop_event(Event::WindowReordered(reactor.test_window_server_id(reordered)));
    reactor.handle_loop_event(Event::WindowServerFocusChanged(
        order[0],
        space,
        Some(Instant::now()),
    ));
}

#[track_caller]
fn take_repair(apps: &mut Apps, expected: WindowId) -> focus::FocusAuthority {
    let requests = apps.requests();
    let [Request::RaiseBehind { window, authority, .. }] = requests.as_slice() else {
        panic!("expected a single background raise for {expected:?}: {requests:?}");
    };
    assert_eq!(*window, expected);

    authority.clone()
}

#[track_caller]
fn start_focus(apps: &mut Apps, reactor: &mut Reactor, window: WindowId) -> u64 {
    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
        window_id: window.into(),
        window_server_id: None,
    })));
    let requests = apps.requests();
    let [Request::Focus(target, authority, _)] = requests.as_slice() else {
        panic!("expected only a focus request for {window:?}: {requests:?}");
    };
    assert_eq!(*target, window);
    assert!(authority.try_issue());

    authority.generation
}

#[test]
fn missing_opposite_member_does_not_delay_a_confirmed_stack_raise() {
    let (mut apps, mut reactor, space, [a, b, c, d, e, _f]) = stack::<6>();
    observe_stack(&mut reactor, space, [d, a, b, c, e], d);
    let raise = take_repair(&mut apps, b);
    assert!(raise.try_issue());
    raise.acknowledge_raise();

    observe_stack(&mut reactor, space, [d, a, c, e], b);
    assert!(raise.is_current());
    assert!(apps.requests().is_empty());

    observe_stack(&mut reactor, space, [d, b, c, e], b);
    assert!(raise.is_current());
    assert!(apps.requests().is_empty());

    observe_stack(&mut reactor, space, [d, b, a, c, e], b);
    let next = take_repair(&mut apps, c);
    assert!(!raise.is_current());
    assert!(next.try_issue());

    observe_stack(&mut reactor, space, [d, c, b, a, e], c);
    assert!(reactor.focus.deadline().is_none());
    assert!(apps.requests().is_empty());
}

#[test]
fn missing_notifications_do_not_consume_the_stall_budget_when_order_progresses() {
    let (mut apps, mut reactor, space, [a, b, c, d, e, f]) = stack::<6>();
    observe_stack(&mut reactor, space, [f, a, b, c, d, e], f);
    let mut order = [f, a, b, c, d, e];
    for (index, window) in [b, c, d, e].into_iter().enumerate() {
        let raise = take_repair(&mut apps, window);
        assert!(raise.try_issue());
        if window == e {
            raise.acknowledge_raise();
        }

        order[1..=index + 2].rotate_right(1);
        let ids = order.map(|w| reactor.test_window_server_id(w));
        let _order = override_space_window_list(space, &ids);
        reactor.expire_focus(reactor.focus.deadline().expect("waiting for native order"));
    }

    assert!(apps.requests().is_empty());
    assert!(reactor.focus.deadline().is_none());
}

#[test]
fn stack_repair_shares_one_budget_across_slow_apps() {
    let (mut apps, mut reactor, space, [a, b, c, d, e, f]) = stack::<6>();
    let ids = [f, a, b, c, d, e].map(|w| reactor.test_window_server_id(w));
    let _order = override_space_window_list(space, &ids);
    reactor.handle_event(Event::WindowServerFocusChanged(f, space, None));
    assert!(take_repair(&mut apps, b).try_issue());

    reactor.expire_focus(reactor.focus.deadline().unwrap());
    assert!(take_repair(&mut apps, c).try_issue());
    reactor.expire_focus(reactor.focus.deadline().unwrap());
    assert!(apps.requests().is_empty());
    assert!(reactor.focus.deadline().is_none());
}

#[test]
fn stack_repair_ignores_rift_panels_and_resumes_after_untracked_blockers_close() {
    for pid in [77, std::process::id() as pid_t] {
        let (mut apps, mut reactor, space, [a, b, c]) = stack::<3>();
        let panel = WindowServerId::new(770_001);
        reactor.windows.observe_native_window(make_ws_info(panel, pid, CGRect::ZERO));
        let [a_id, b_id, c_id] = [a, b, c].map(|w| reactor.test_window_server_id(w));
        let _order = override_space_window_list(space, &[panel, a_id, c_id, b_id]);
        reactor.handle_event(Event::WindowServerFocusChanged(a, space, None));

        if pid == 77 {
            assert!(apps.requests().is_empty());
            reactor.handle_loop_event(Event::WindowClosed(panel));
        }

        take_repair(&mut apps, b);
    }
}

#[test]
fn stack_repair_stops_when_two_raises_restore_the_original_disorder() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    observe_stack(&mut reactor, space, [d, c, a, b], d);
    take_repair(&mut apps, b);
    observe_stack(&mut reactor, space, [d, b, c, a], b);
    take_repair(&mut apps, c);

    observe_stack(&mut reactor, space, [d, c, a, b], c);
    observe_stack(&mut reactor, space, [d, c, a, b], a);
    assert!(apps.requests().is_empty());
    assert!(reactor.focus.deadline().is_none());

    observe_stack(&mut reactor, space, [d, c, b, a], b);
    observe_stack(&mut reactor, space, [d, a, b, c], a);
    take_repair(&mut apps, b);
}

#[test]
fn stack_order_recovers_when_focus_precedes_the_last_reorder_without_a_notification() {
    let (mut apps, mut reactor, space, [a, b, c]) = stack::<3>();
    observe_stack(&mut reactor, space, [c, b, a], c);
    let early = [c, a, b].map(|w| reactor.test_window_server_id(w));
    let _early = override_space_window_list(space, &early);
    reactor.handle_loop_event(Event::WindowServerFocusChanged(a, space, None));
    assert!(apps.requests().is_empty());

    reactor.expire_focus(reactor.focus.deadline().expect("wait for the front window"));
    assert!(apps.requests().is_empty());

    let late = [a, c, b].map(|w| reactor.test_window_server_id(w));
    let _late = override_space_window_list(space, &late);
    reactor.expire_focus(reactor.focus.deadline().expect("order still lagging"));
    let repair = take_repair(&mut apps, b);
    assert!(repair.try_issue());

    observe_stack(&mut reactor, space, [a, b, c], b);
    assert!(reactor.focus.deadline().is_none());
    assert!(apps.requests().is_empty());
}

#[test]
fn stack_order_stops_rechecking_a_stale_front_window_and_yields_to_new_focus() {
    let (mut apps, mut reactor, space, [a, b, c]) = stack::<3>();
    let order = [c, a, b].map(|w| reactor.test_window_server_id(w));
    let _order = override_space_window_list(space, &order);
    reactor.handle_loop_event(Event::WindowServerFocusChanged(a, space, None));
    let first = reactor.focus.deadline().expect("initial recheck");
    reactor.handle_loop_event(Event::WindowServerFocusChanged(b, space, None));
    let queries = window_server::window_order_query_count();
    reactor.expire_focus(first);
    assert_eq!(window_server::window_order_query_count(), queries);
    assert!(reactor.focus.deadline().is_none());

    reactor.handle_loop_event(Event::WindowServerFocusChanged(a, space, None));
    for _ in 0..4 {
        let Some(deadline) = reactor.focus.deadline() else {
            break;
        };
        reactor.expire_focus(deadline);
    }

    assert!(reactor.focus.deadline().is_none());
    assert!(apps.requests().is_empty());
}

#[test]
fn late_stack_raise_can_repair_an_edge_that_was_previously_visible() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    let ids = [d, a, b, c].map(|w| reactor.test_window_server_id(w));
    let _order = override_space_window_list(space, &ids);
    reactor.handle_event(Event::WindowServerFocusChanged(d, space, None));
    assert!(take_repair(&mut apps, b).try_issue());
    reactor.expire_focus(reactor.focus.deadline().unwrap());
    assert!(take_repair(&mut apps, c).try_issue());
    observe_stack(&mut reactor, space, [d, c, a, b], c);
    assert!(apps.requests().is_empty());

    observe_stack(&mut reactor, space, [d, b, c, a], b);
    take_repair(&mut apps, c);
}

#[test]
fn stack_repair_resumes_when_native_focus_outlasts_the_command() {
    for outcome in ["click", "expired", "failed"] {
        let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
        observe_stack(&mut reactor, space, [a, b, c, d], a);
        let generation = start_focus(&mut apps, &mut reactor, d);
        let ids = [d, a, b, c].map(|w| reactor.test_window_server_id(w));
        let _order = override_space_window_list(space, &ids);
        reactor.handle_event(Event::WindowServerFocusChanged(d, space, None));
        assert!(apps.requests().is_empty());

        match outcome {
            "click" => reactor.handle_event(Event::FocusInput(Some((Some(ids[0]), CGPoint::ZERO)))),
            "expired" => {
                reactor.expire_focus(reactor.focus.deadline().unwrap());
                reactor.handle_loop_event(Event::KeyboardInput(KeyIntent::Typing));
            }
            _ => reactor.handle_event(Event::FocusExecuted(
                d,
                generation,
                focus::FocusExecution::Failed,
            )),
        }

        take_repair(&mut apps, b);
    }
}

#[test]
fn retry_an_acknowledged_stall_once_then_repair_the_other_side() {
    for (acknowledged, attempts) in [(false, 1), (true, 2)] {
        let (mut apps, mut reactor, space, [a, b, c, d, e]) = stack::<5>();
        let ids = [c, a, b, e, d].map(|w| reactor.test_window_server_id(w));
        let _order = override_space_window_list(space, &ids);
        reactor.handle_event(Event::WindowServerFocusChanged(c, space, None));

        for _ in 0..attempts {
            let raise = take_repair(&mut apps, b);
            assert!(raise.try_issue());
            if acknowledged {
                raise.acknowledge_raise();
            }

            let queries = window_server::window_order_query_count();
            reactor.expire_focus(reactor.focus.deadline().expect("waiting for native order"));
            assert_eq!(window_server::window_order_query_count(), queries + 1);
            assert!(!raise.is_current());
        }

        assert!(take_repair(&mut apps, d).try_issue());
        reactor.expire_focus(reactor.focus.deadline().unwrap());
        assert!(reactor.focus.deadline().is_none());
        assert!(apps.requests().is_empty());
    }
}

#[test]
fn rejected_stack_raise_does_not_block_an_inner_edge_or_retry() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    let ids = [d, a, b, c].map(|w| reactor.test_window_server_id(w));
    let _order = override_space_window_list(space, &ids);
    reactor.handle_event(Event::WindowServerFocusChanged(d, space, None));
    let first = take_repair(&mut apps, b);
    assert!(first.try_issue());

    reactor.handle_loop_event(Event::StackRaiseFailed(first.generation));
    let second = take_repair(&mut apps, c);
    reactor.handle_loop_event(Event::StackRaiseFailed(first.generation));
    assert!(second.is_current());
    reactor.handle_loop_event(Event::StackRaiseFailed(second.generation));

    assert!(reactor.focus.deadline().is_none());
    assert!(apps.requests().is_empty());
}

#[test]
fn same_window_click_keeps_repair_moving_on_reorder_without_republishing_tabs() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    let (tx, mut tabs) = actor::channel();
    reactor.channels.stack_line_tx = Some(tx);
    reactor.config.settings.ui.stack_line.enabled = true;
    observe_stack(&mut reactor, space, [d, a, b, c], d);
    assert!(last_groups(&mut tabs).is_some());
    let first = take_repair(&mut apps, b);

    let queries = window_server::window_order_query_count();
    reactor.handle_event(Event::FocusInput(Some((
        Some(reactor.test_window_server_id(d)),
        CGPoint::ZERO,
    ))));
    assert!(first.is_current());
    assert_eq!(window_server::window_order_query_count(), queries);
    assert!(first.try_issue());

    let ids = [d, b, a, c].map(|w| reactor.test_window_server_id(w));
    let _order = override_space_window_list(space, &ids);
    reactor.handle_loop_event(Event::WindowReordered(ids[1]));
    let second = take_repair(&mut apps, c);
    reactor.handle_loop_event(Event::WindowServerFocusChanged(d, space, None));
    assert_eq!(window_server::window_order_query_count(), queries + 1);
    assert!(apps.requests().is_empty());

    observe_stack(&mut reactor, space, [d, c, b, a], c);
    assert!(!second.is_current());
    assert_eq!(window_server::window_order_query_count(), queries + 2);
    assert!(last_groups(&mut tabs).is_none());
    assert!(apps.requests().is_empty());
}

#[test]
fn six_window_jump_costs_four_raises_and_five_order_samples() {
    let (mut apps, mut reactor, space, [a, b, c, d, e, f]) = stack::<6>();
    observe_stack(&mut reactor, space, [a, b, c, d, e, f], a);
    assert!(apps.requests().is_empty());

    let queries = window_server::window_order_query_count();
    let mut order = [f, a, b, c, d, e];
    observe_stack(&mut reactor, space, order, f);
    for (index, window) in [b, c, d, e].into_iter().enumerate() {
        let authority = take_repair(&mut apps, window);
        assert!(authority.try_issue());
        order[1..=index + 2].rotate_right(1);
        observe_stack(&mut reactor, space, order, window);
    }

    assert_eq!(window_server::window_order_query_count(), queries + 5);
    assert!(reactor.focus.deadline().is_none());
    assert!(apps.requests().is_empty());
}

#[test]
fn issued_stack_raise_is_remembered_when_focus_moves_again() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    observe_stack(&mut reactor, space, [d, a, b, c], d);
    let first = take_repair(&mut apps, b);
    assert!(first.try_issue());

    let generation = start_focus(&mut apps, &mut reactor, c);
    assert!(!first.is_current());
    reactor.handle_event(Event::ApplicationGloballyActivated(c.pid));
    let activation = apps.requests();
    assert!(activation.iter().all(|r| matches!(r, Request::ApplicationGloballyActivated(_))));
    reactor.handle_event(Event::ApplicationActivated(c.pid, Quiet::No));
    reactor.handle_event(Event::WindowServerFocusChanged(b, space, None));
    reactor.handle_event(Event::FocusExecuted(
        c,
        generation,
        focus::FocusExecution::Issued,
    ));
    let corrections = apps.requests();
    assert!(
        matches!(corrections.as_slice(), [Request::Focus(target, ..)] if *target == c),
        "{corrections:?}"
    );
}

#[test]
fn coalesces_reorders_and_focus_changes_and_ignores_stale_samples() {
    for change_focus in [false, true] {
        let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
        let (tx, mut samples) = actor::channel();
        reactor.channels.events_tx = Some(tx);
        let initial = if change_focus {
            [a, d, b, c]
        } else {
            [d, c, a, b]
        };
        observe_stack(&mut reactor, space, initial, initial[0]);
        let (_, Event::StackOrderSample(first, order)) = samples.try_recv().unwrap() else {
            panic!("expected initial order");
        };
        let queries = window_server::window_order_query_count();

        for window in [d, b, c, a] {
            observe_stack(&mut reactor, space, [d, a, b, c], window);
        }
        assert_eq!(window_server::window_order_query_count(), queries);
        assert!(apps.requests().is_empty());

        let ids = [d, a, b, c].map(|w| reactor.test_window_server_id(w));
        let _order = override_space_window_list(space, &ids);
        reactor.handle_loop_event(Event::StackOrderSample(first, order.clone()));
        assert_eq!(window_server::window_order_query_count(), queries + 1);
        assert!(apps.requests().is_empty());

        reactor.handle_loop_event(Event::StackOrderSample(first, order));
        assert!(apps.requests().is_empty());
        reactor.handle_loop_event(samples.try_recv().expect("expected latest order").1);
        take_repair(&mut apps, b);
        assert!(samples.try_recv().is_err());
    }
}

#[test]
fn moving_a_new_or_known_panel_above_the_target_revokes_a_queued_raise() {
    for known in [false, true] {
        let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
        let panel = WindowServerId::new(770_001);
        reactor.windows.observe_native_window(make_ws_info(panel, 77, CGRect::ZERO));
        let [a_id, b_id, c_id, d_id] = [a, b, c, d].map(|w| reactor.test_window_server_id(w));
        let mut initial = vec![d_id, a_id, b_id, c_id];
        if known {
            initial.insert(3, panel);
        }
        let _order = override_space_window_list(space, &initial);
        reactor.handle_event(Event::WindowServerFocusChanged(d, space, None));
        let repair = take_repair(&mut apps, b);

        let _order = override_space_window_list(space, &[d_id, panel, a_id, b_id, c_id]);
        reactor.handle_loop_event(Event::WindowReordered(panel));
        assert!(!repair.try_issue());
        assert!(apps.requests().is_empty());

        let _order = override_space_window_list(space, &[d_id, a_id, b_id, panel, c_id]);
        reactor.handle_loop_event(Event::WindowReordered(panel));
        take_repair(&mut apps, b);
    }
}

#[test]
fn skipped_stack_raise_waits_for_confirmed_focus_without_holding_a_deadline() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    let ids = [d, a, b, c].map(|w| reactor.test_window_server_id(w));
    let _order = override_space_window_list(space, &ids);
    reactor.handle_event(Event::WindowServerFocusChanged(d, space, None));
    let first = take_repair(&mut apps, b);
    let queries = window_server::window_order_query_count();

    reactor.handle_loop_event(Event::StackRaiseSkipped(first.generation));
    assert!(!first.is_current());
    assert!(reactor.focus.deadline().is_none());
    assert_eq!(window_server::window_order_query_count(), queries);
    assert!(apps.requests().is_empty());

    reactor.handle_loop_event(Event::WindowServerFocusChanged(d, space, None));
    let second = take_repair(&mut apps, b);
    reactor.handle_loop_event(Event::StackRaiseSkipped(first.generation));
    assert!(second.is_current());
    reactor.handle_event(Event::FocusInput(Some((
        Some(reactor.test_window_server_id(c)),
        CGPoint::ZERO,
    ))));
    assert!(!second.is_current());
}

#[test]
fn leaving_the_active_space_revokes_queued_stack_repairs() {
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    for transition in ["mission control", "disconnected", "fullscreen"] {
        let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
        observe_stack(&mut reactor, space, [d, a, b, c], d);
        let raise = take_repair(&mut apps, b);

        reactor.handle_loop_event(match transition {
            "mission control" => Event::MissionControlNativeEntered,
            "disconnected" => space_state_event(vec![], vec![]),
            _ => space_state_event(vec![screen], vec![None]),
        });

        assert!(!raise.try_issue(), "{transition}");
        assert!(reactor.focus.deadline().is_none());
    }
}

#[test]
fn stack_repair_protects_excluded_windows_only_on_the_same_layer() {
    for managed in [None, Some(false)] {
        let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
        let utility = WindowId::new(77, 1);
        let id = WindowServerId::new(770_001);
        let frame = CGRect::new(CGPoint::new(30., 30.), CGSize::new(200., 200.));
        reactor.add_test_window_with_manageability(utility, id, Some(space), frame, false);
        reactor.windows.window_mut(utility).unwrap().manage_override = managed;

        observe_stack(&mut reactor, space, [d, utility, a, b, c], d);
        assert!(apps.requests().is_empty(), "excluded utility: {managed:?}");

        let mut info = reactor.windows.get_window_server_info(id).unwrap();
        info.layer = 3;
        reactor.windows.track_window_server_info(info);
        observe_stack(&mut reactor, space, [d, utility, a, b, c], utility);
        take_repair(&mut apps, b);
    }
}

#[test]
fn hiding_an_excluded_window_unblocks_the_stack_without_a_focus_change() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    let utility = WindowId::new(77, 1);
    let id = WindowServerId::new(770_001);
    let frame = CGRect::new(CGPoint::new(30., 30.), CGSize::new(200., 200.));
    reactor.add_test_window_with_manageability(utility, id, Some(space), frame, false);
    let ids = [d, utility, a, b, c].map(|w| reactor.test_window_server_id(w));
    let _order = override_space_window_list(space, &ids);
    reactor.handle_event(Event::WindowServerFocusChanged(d, space, None));
    assert!(apps.requests().is_empty());

    reactor.handle_loop_event(Event::WindowServerHidden(id));
    take_repair(&mut apps, b);
}

#[test]
fn stack_repair_leaves_floating_windows_above_tiles() {
    let (mut apps, mut reactor, space, [a, b, c, floating]) = stack::<4>();
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, floating));
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    apps.simulate_until_quiet(&mut reactor);
    assert!(reactor.layout_manager.layout_engine.is_window_floating(floating));

    observe_stack(&mut reactor, space, [c, floating, a, b], c);
    assert!(apps.requests().is_empty());
    observe_stack(&mut reactor, space, [c, a, b, floating], floating);
    take_repair(&mut apps, b);
}

#[test]
fn native_stack_focus_jump_repairs_hidden_edges_without_requesting_focus() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    let mut observe = |key, order: [WindowId; 4], reordered: Option<WindowId>| {
        let server_ids = order.map(|window| reactor.test_window_server_id(window));
        let _order = override_space_window_list(space, &server_ids);
        if let Some(window) = reordered {
            reactor
                .handle_loop_event(Event::WindowReordered(reactor.test_window_server_id(window)));
        }

        reactor.handle_event(Event::WindowServerFocusChanged(key, space, None));
        match apps.requests().as_slice() {
            [] => None,
            [Request::RaiseBehind { window, focused, .. }] if *focused == key => Some(*window),
            other => panic!("unexpected focus or layout request: {other:?}"),
        }
    };

    assert_eq!(observe(a, [a, b, c, d], None), None);
    assert_eq!(observe(d, [a, b, c, d], None), None, "focus before reorder");
    assert_eq!(observe(d, [d, a, b, c], Some(d)), Some(b));
    assert_eq!(observe(d, [d, a, b, c], Some(b)), None, "B hasn't moved");
    assert_eq!(observe(d, [d, b, a, c], Some(b)), Some(c));
    assert_eq!(observe(d, [d, c, b, a], Some(c)), None);

    let queries = window_server::window_order_query_count();
    assert_eq!(observe(d, [d, c, b, a], None), None);
    assert_eq!(window_server::window_order_query_count(), queries);
    assert_eq!(observe(d, [d, a, b, c], Some(a)), Some(b), "external reorder");
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(d));
    assert_eq!(
        reactor.layout_manager.layout_engine.selected_window(space),
        Some(d)
    );
}

#[test]
fn stack_repair_waits_for_command_focus_and_yields_to_new_input() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    let order = [d, a, b, c].map(|window| reactor.test_window_server_id(window));
    let _order = override_space_window_list(space, &order);
    reactor.handle_event(Event::WindowServerFocusChanged(a, space, None));
    let generation = start_focus(&mut apps, &mut reactor, d);

    reactor.handle_event(Event::ApplicationGloballyActivated(d.pid));
    reactor.handle_event(Event::ApplicationActivated(d.pid, Quiet::No));
    reactor.handle_event(Event::WindowServerFocusChanged(d, space, None));
    assert!(!apps.requests().iter().any(|r| matches!(r, Request::RaiseBehind { .. })));
    reactor.handle_event(Event::FocusExecuted(
        d,
        generation,
        focus::FocusExecution::Issued,
    ));
    let authority = take_repair(&mut apps, b);

    reactor.handle_event(Event::FocusInput(None));
    assert!(!authority.is_current());
    assert!(apps.requests().is_empty());
}

#[test]
fn stack_order_needs_two_participating_windows_on_the_same_side() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = stack::<4>();
    reactor.handle_event(Event::WindowMinimized(b));
    apps.simulate_until_quiet(&mut reactor);
    let _order =
        override_space_window_list(space, &[d, a, c].map(|w| reactor.test_window_server_id(w)));

    let queries = window_server::window_order_query_count();
    reactor.handle_event(Event::WindowServerFocusChanged(c, space, None));
    assert_eq!(window_server::window_order_query_count(), queries);
    reactor.handle_event(Event::WindowServerFocusChanged(d, space, None));
    assert!(
        matches!(apps.requests().as_slice(), [Request::RaiseBehind { window, .. }] if *window == c)
    );

    reactor.config.settings.layout.stack.stack_offset = 0.0;
    let queries = window_server::window_order_query_count();
    reactor.handle_event(Event::WindowServerFocusChanged(a, space, None));
    assert_eq!(window_server::window_order_query_count(), queries);
}
