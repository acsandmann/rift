use objc2_core_foundation::{CGPoint, CGSize};
use test_log::test;

use super::testing::*;
use super::*;
use crate::actor::app::{AppThreadHandle, Request, pid_t};
use crate::actor::window_notify::Request::VerifyFocus;
use crate::actor::wm_controller::WmEvent;
use crate::common::config::{LayoutMode, OuterGaps, WorkspaceSelector};
use crate::layout_engine::systems::{LayoutSystem, WindowChange};
use crate::layout_engine::{Direction, LayoutCommand, LayoutEvent};
use crate::model::window_store::NativeFullscreenTransition;
use crate::sys::app::{AppInfo, WindowInfo};
use crate::sys::geometry::{Round, SameAs};
use crate::sys::window_server::WindowServerId;

fn frame_writes(apps: &mut Apps) -> Vec<(WindowId, CGRect)> {
    apps.requests()
        .into_iter()
        .filter_map(|request| match request {
            Request::SetWindowFrames(frames, ..) => Some(frames),
            _ => None,
        })
        .flatten()
        .collect()
}

#[track_caller]
fn next_raise(raises: &mut actor::Receiver<FocusPlan>) -> FocusPlan {
    raises.try_recv().expect("expected focus plan").1
}

fn active_container_tree(reactor: &Reactor, space: SpaceId) -> rift_protocol::ContainerTreeNode {
    reactor.query_layout_state(Some(space.get()), None).unwrap().container_tree
}

#[test]
fn diagnostics_include_the_legacy_workspace_and_window_ids() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, SpaceId::new(1), 1, make_windows(1));

    let snapshot: serde_json::Value =
        serde_json::from_str(&reactor.serialize_state().unwrap()).unwrap();
    let workspace = &snapshot["spaces"][0]["workspaces"][0];
    let id = serde_json::json!({ "pid": 1, "idx": 1 });
    assert_eq!(workspace["id"], "00000011");
    assert_eq!(workspace["id_num"], 11);
    assert_eq!(workspace["windows"][0]["id"], id);
    assert_eq!(snapshot["window_to_workspace"][0]["window"]["id"], id);
    assert_eq!(snapshot["window_to_workspace"][0]["workspace"], "00000011");
}

#[test]
fn startup_ready_waits_for_queryable_authoritative_space_and_fires_once() {
    let mut reactor = test_reactor_with_workspace_count(9);
    reactor.config.settings.default_disable = true;
    let (tx, mut rx) = tokio::sync::oneshot::channel();
    reactor.startup_ready = Some(tx);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    reactor.handle_event(space_state_event(vec![screen], vec![None]));
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    assert_eq!(rx.try_recv(), Ok(()));
    assert!(reactor.startup_ready.is_none());
    assert_eq!(reactor.default_query_space(), Some(space));
    assert_eq!(reactor.query_workspaces(None).len(), 9);
    assert_eq!(
        reactor.query_layout_state(None, None).unwrap().space_id,
        space.get()
    );

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    assert!(reactor.startup_ready.is_none());
}

#[test]
fn window_added_at_its_target_publishes_membership_without_writing_a_frame() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, Vec::new());
    let (tx, mut broadcasts) = actor::channel();
    reactor.channels.event_broadcaster = tx;
    apps.requests();

    let window = WindowId::new(1, 1);
    let info = make_window_info(screen, Some(WindowServerId::new(10001)), "Existing frame", None);
    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::WindowCreated(window, info, None, None));

    assert_eq!(&reactor.layout_calculations[before..], &[space]);
    assert!(
        !apps
            .requests()
            .iter()
            .any(|request| matches!(request, Request::SetWindowFrames(..)))
    );
    let events: Vec<_> = std::iter::from_fn(|| broadcasts.try_recv().ok())
        .map(|(_, event)| event)
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                BroadcastEvent::WindowsChanged { space_id, windows, .. }
                    if *space_id == space.get() && windows == &[window.to_debug_string()]
            ))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event, BroadcastEvent::LayoutChanged { space_id, .. } if *space_id == space.get()
            ))
            .count(),
        1
    );
}

#[test]
fn pinning_a_dormant_workspace_publishes_the_source_replacement() {
    let (_, mut reactor, a, b) = two_displays(shared_settings());
    let moved = reactor.layout_manager.layout_engine.workspaces().active_workspace(b).unwrap();
    reactor
        .layout_manager
        .layout_engine
        .workspaces_mut()
        .create_workspace(b, Some("Dormant replacement".into()))
        .unwrap();
    let next = SpaceId::new(3);
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(next)],
        |snapshot| {
            snapshot.display_space_ids.insert("test-display-1".into(), vec![b, next]);
            snapshot.membership_complete = true;
        },
    ));
    assert!(reactor.space_state.screen_by_space(b).is_none());
    let workspaces = reactor.layout_manager.layout_engine.workspaces();
    assert_eq!(workspaces.active_workspace(b), Some(moved));
    let mut config = reactor.config.clone();
    config
        .virtual_workspaces
        .workspace_rules
        .push(crate::common::config::WorkspaceLayoutRule {
            workspace: WorkspaceSelector::Name(workspaces[moved].name.clone()),
            layout: None,
            display: Some(vec!["test-display-0".into()]),
        });
    let (tx, mut broadcasts) = actor::channel();
    reactor.channels.event_broadcaster = tx;

    reactor.handle_event(Event::ConfigUpdated(Box::new(config)));

    let workspaces = reactor.layout_manager.layout_engine.workspaces();
    assert_eq!(workspaces[moved].space, a);
    let replacement = workspaces.active_workspace(b).expect("source still owns a workspace");
    assert_ne!(moved, replacement);
    use rift_protocol::EventKind::{WindowsChanged, WorkspaceChanged};
    let mut events: Vec<_> = std::iter::from_fn(|| broadcasts.try_recv().ok())
        .filter_map(|(_, event)| match event {
            BroadcastEvent::WorkspaceChanged { space_id, workspace_id, .. }
            | BroadcastEvent::WindowsChanged { space_id, workspace_id, .. } => {
                Some((space_id, event.kind(), workspace_id))
            }
            _ => None,
        })
        .collect();
    events.sort_by_key(|&(space, _, _)| space);
    let destination = protocol_workspace_id(workspaces.active_workspace(a).unwrap());
    let source = protocol_workspace_id(replacement);
    assert_eq!(events, [
        (a.get(), WorkspaceChanged, destination),
        (a.get(), WindowsChanged, destination),
        (b.get(), WorkspaceChanged, source),
        (b.get(), WindowsChanged, source),
    ]);
}

#[test]
fn discovery_commits_three_affected_displays_and_delivers_one_focus() {
    let settings = crate::common::config::VirtualWorkspaceSettings {
        app_rules: vec![crate::common::config::AppWorkspaceRule {
            app_id: Some("com.testapp1".into()),
            title_substring: Some("Focus this window".into()),
            focus: true,
            workspace: Some(WorkspaceSelector::Index(1)),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut reactor = test_reactor_with_workspace_settings(&settings);
    let mut apps = Apps::new();
    let spaces = [1, 2, 3, 4].map(SpaceId::new);
    let screens = [0., 1000., 2000., 3000.]
        .map(|x| CGRect::new(CGPoint::new(x, 0.), CGSize::new(1000., 800.)));
    reactor.handle_event(space_state_event(screens.to_vec(), spaces.map(Some).to_vec()));
    reactor.handle_events(apps.make_app(1, Vec::new()));
    let (tx, mut raises) = actor::channel();
    reactor.focus_plans = Some(tx);

    let visible = [1, 2, 3].map(|idx| WindowId::new(1, idx));
    let windows = visible
        .into_iter()
        .zip(screens)
        .map(|(wid, frame)| {
            let idx = wid.idx.get();
            let title = if idx == 2 {
                "Focus this window"
            } else {
                "Tiled window"
            };
            (
                wid,
                make_window_info(
                    frame,
                    Some(WindowServerId::new(10000 + idx)),
                    title,
                    Some("com.testapp1"),
                ),
            )
        })
        .collect();
    reactor.layout_calculations.clear();
    reactor.discover_test_windows(1, windows, visible.to_vec());

    assert_eq!(reactor.layout_calculations, spaces[..3]);
    let request = next_raise(&mut raises);
    assert_eq!(
        request.focus_window.map(|(window, _)| window),
        Some(WindowId::new(1, 2))
    );
    assert_eq!(request.focus_quiet, Quiet::Yes);
    assert!(raises.try_recv().is_err());
}

#[test]
fn a_reconciliation_error_still_finishes_applied_membership() {
    let (mut reactor, window, _, space, _, _) = reactor_with_window_on_space1();
    let (tx, mut broadcasts) = actor::channel();
    reactor.channels.event_broadcaster = tx;
    let mut changes = Changes::default();
    let mut invalid = reactor.config.clone();
    invalid.virtual_workspaces.default_workspace_count = 0;
    let before = reactor.layout_calculations.len();

    reactor.reconcile_layout_event(&mut changes, LayoutEvent::WindowAdded(space, window));
    let error = reactor
        .dispatch(Event::ConfigUpdated(Box::new(invalid)), &mut changes)
        .unwrap_err();
    reactor.finish(changes, None, Some(error));

    assert_eq!(&reactor.layout_calculations[before..], &[space]);
    assert!(
        std::iter::from_fn(|| broadcasts.try_recv().ok()).any(|(_, event)| matches!(
            event, BroadcastEvent::WindowsChanged { windows, .. }
                if windows == [window.to_debug_string()]
        ))
    );
}

#[test]
fn geometry_commands_request_arrangement_without_camera_movement() {
    let (mut reactor, _, _, _, _, _) = reactor_with_window_on_space1();
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    for command in [
        LayoutCommand::MoveNode(Direction::Left),
        LayoutCommand::ResizeWindowBy { amount: 0.1 },
        LayoutCommand::ToggleOrientation,
        LayoutCommand::Balance,
        LayoutCommand::JoinWindow(Direction::Right),
        LayoutCommand::CenterSelection,
        LayoutCommand::AdjustMasterRatio(0.1),
    ] {
        let before = reactor.layout_calculations.len();
        reactor.handle_test_layout_command(command.clone());
        assert_eq!(reactor.layout_calculations.len() - before, 1, "{command:?}");
    }
}

#[test]
fn scrolling_fullscreen_animates_enter_exit_and_reversal_via_ordinary_transitions() {
    use crate::actor::app::FrameSource;

    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let (left, right) = (WindowId::new(1, 1), WindowId::new(2, 1));
    let inset = CGRect::new(CGPoint::new(10., 10.), CGSize::new(980., 980.));
    for animate in [false, true] {
        for (command, expected) in [
            (LayoutCommand::ToggleFullscreen, screen),
            (LayoutCommand::ToggleFullscreenWithinGaps, inset),
        ] {
            let (mut apps, mut reactor) = test_context();
            let layout = &mut reactor.config.settings.layout;
            layout.gaps.outer = OuterGaps {
                top: 10.,
                left: 10.,
                bottom: 10.,
                right: 10.,
            };
            layout.scrolling.animate = Some(animate);
            layout.scrolling.column_width_ratio = 0.5;
            layout.scrolling.preserve_window_sizes = false;
            reactor.layout_manager.layout_engine.set_layout_settings(layout);
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
            reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                workspace: None,
                mode: LayoutMode::Scrolling,
            });
            apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
            apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
            reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, right));
            apps.simulate_until_quiet(&mut reactor);
            let (normal_left, normal_right) =
                (apps.windows[&left].frame, apps.windows[&right].frame);
            assert!(normal_right.origin.x >= 500.);

            let (sender, receiver) = super::animation::AnimationSender::channel();
            reactor.animation_tx = Some(sender);
            reactor.config.settings.animate = animate;
            reactor.config.settings.animation_easing =
                crate::common::config::AnimationEasing::Spring;
            let mut presenter = super::animation::AnimationManager::new();
            let mut now = Instant::now();
            let mut step = |apps: &mut Apps, reactor: &mut Reactor, ticks: u32| {
                let mut seen = Vec::new();
                for message in receiver.commands.try_iter() {
                    presenter.handle_message(message);
                }
                for _ in 0..ticks {
                    now += Duration::from_millis(16);
                    presenter.tick_at(now);
                    apps.simulate_until_quiet(reactor);
                    seen.push(apps.windows[&right].frame);
                    for message in receiver.commands.try_iter() {
                        presenter.handle_message(message);
                    }
                }
                seen
            };

            reactor.handle_test_layout_command(command.clone());
            step(&mut apps, &mut reactor, 0);
            if !animate {
                assert_eq!(
                    frame_writes(&mut apps).into_iter().find(|(wid, _)| *wid == right),
                    Some((right, expected))
                );
                continue;
            }

            let start = apps.requests();
            assert!(start.iter().any(|r| matches!(
                r,
                Request::BeginWindowAnimation(w, FrameSource::Ordinary, _) if *w == right
            )));
            assert!(!start.iter().any(|r| matches!(
                r,
                Request::BeginWindowAnimation(_, FrameSource::Viewport, _)
                    | Request::SetWindowFrames(..)
            )));
            apps.simulate_events_for_requests(start);

            let enter = step(&mut apps, &mut reactor, 80);
            assert!(enter.iter().any(|f| {
                f.size.width > normal_right.size.width + 1.
                    && f.size.width < expected.size.width - 1.
            }));
            assert_eq!(apps.windows[&right].frame, expected);

            // Exit fullscreen: must not snap narrow at the left edge.
            reactor.handle_test_layout_command(command.clone());
            step(&mut apps, &mut reactor, 0);
            let exit_start = apps.requests();
            assert!(!exit_start.iter().any(|r| matches!(
                r,
                Request::BeginWindowAnimation(_, FrameSource::Viewport, _)
                    | Request::SetWindowFrames(..)
            )));
            apps.simulate_events_for_requests(exit_start);
            for frame in step(&mut apps, &mut reactor, 80) {
                assert!(
                    frame.origin.x > expected.origin.x + 1.
                        || frame.size.width > normal_right.size.width + 1.,
                    "right column snapped narrow at left edge: {frame:?}"
                );
            }
            assert_eq!(
                (apps.windows[&left].frame, apps.windows[&right].frame),
                (normal_left, normal_right)
            );

            // Mid-flight reversal settles cleanly.
            reactor.handle_test_layout_command(command.clone());
            step(&mut apps, &mut reactor, 3);
            reactor.handle_test_layout_command(command);
            step(&mut apps, &mut reactor, 80);
            assert_eq!(
                (apps.windows[&left].frame, apps.windows[&right].frame),
                (normal_left, normal_right)
            );
        }
    }
}

#[test]
fn scrolling_resize_places_the_new_geometry_on_the_first_frame() {
    use crate::actor::app::FrameMode;
    use crate::layout_engine::ResizeOrientation::Horizontal;

    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let left = WindowId::new(1, 1);
    let right = WindowId::new(2, 1);
    for (selected, command, width) in [
        (left, LayoutCommand::ResizeWindowShrink(Horizontal), 450.),
        (right, LayoutCommand::ResizeWindowGrow(Horizontal), 550.),
    ] {
        let (mut apps, mut reactor) = test_context();
        let layout = &mut reactor.config.settings.layout;
        layout.gaps = Default::default();
        layout.scrolling.animate = Some(true);
        layout.scrolling.column_width_ratio = 0.5;
        layout.scrolling.preserve_window_sizes = false;
        reactor.layout_manager.layout_engine.set_layout_settings(layout);
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode: LayoutMode::Scrolling,
        });
        apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
        apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, selected));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(
            apps.windows[&left].frame.max().x,
            apps.windows[&right].frame.origin.x
        );
        assert_eq!(apps.windows[&right].frame.max().x, screen.max().x);
        let neighbor = if selected == left { right } else { left };
        let wsid = reactor.windows.window(neighbor).unwrap().info.sys_id.unwrap();
        let target = apps.windows[&neighbor].frame;
        let snapped = CGRect::new(target.origin, CGSize::new(target.size.width, 990.));
        let tx = reactor.window_tx_store.begin(wsid, Some(target));
        reactor.window_tx_store.acknowledge(wsid, tx, snapped);
        reactor.windows.window_mut(neighbor).unwrap().frame_monotonic = snapped;
        apps.windows.get_mut(&neighbor).unwrap().frame = snapped;

        let (sender, receiver) = super::animation::AnimationSender::channel();
        reactor.animation_tx = Some(sender);
        reactor.handle_test_layout_command(command);
        let mut presenter = super::animation::AnimationManager::new();
        for message in receiver.commands.try_iter() {
            presenter.handle_message(message);
        }
        presenter.tick_at(Instant::now());
        let requests = apps.requests();
        assert!(requests.iter().all(|r| !matches!(
            r,
            Request::BeginWindowAnimation(..)
                | Request::EndWindowAnimation(..)
                | Request::InteractiveFramesPending(..)
        )));
        let find = |wid, mode| {
            requests.iter().position(|r| matches!(r, Request::SetWindowFrames(fs, _, m, true, _) if *m == mode && fs.iter().any(|(id, _)| *id == wid)))
        };
        assert_eq!(
            find(neighbor, FrameMode::Position).unwrap() < find(selected, FrameMode::Full).unwrap(),
            width < 500.,
            "unexpected resize batch ordering: {requests:?}"
        );
        for request in &requests {
            if let Request::SetWindowFrames(frames, _, FrameMode::Full, ..) = request {
                for &(window, frame) in frames {
                    if window == selected {
                        assert!(
                            frame.origin.x >= screen.origin.x && frame.max().x <= screen.max().x,
                            "resizing a fully visible column requested a frame outside the screen: {frame:?}"
                        );
                    }
                }
            }
        }
        apps.simulate_events_for_requests(requests);

        assert_eq!(apps.windows[&selected].frame.size.width, width);
        assert_eq!(
            apps.windows[&left].frame.max().x,
            apps.windows[&right].frame.origin.x
        );
    }
}

#[test]
fn no_op_layout_command_does_not_schedule_arrange() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

    let before = reactor.layout_calculations.len();
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));
    assert_eq!(reactor.layout_calculations.len(), before);
}

#[test]
fn combined_inventory_geometry_changes_arrange_and_notify_once() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    apps.requests();
    let (tx, rx) = super::animation::AnimationSender::channel();
    reactor.animation_tx = Some(tx);
    reactor.config.settings.animate = true;
    let (tx, mut broadcasts) = crate::actor::channel();
    reactor.channels.event_broadcaster = tx;
    let windows: Vec<_> = (1..=3).map(|idx| WindowId::new(1, idx)).collect();
    let observed = windows
        .iter()
        .map(|&wid| {
            let mut info = reactor.windows.window(wid).unwrap().info.clone();
            info.frame.origin.x += 40.0;
            (wid, info)
        })
        .collect();
    let before = reactor.layout_calculations.len();
    reactor.discover_test_windows(1, observed, windows.clone());
    assert_eq!(reactor.layout_calculations.len() - before, 1);
    let message = rx.commands.try_recv().expect("animation command");
    assert!(matches!(message, super::animation::Message::Replace(_)));
    assert!(rx.commands.try_recv().is_err(), "duplicate animation command");
    super::animation::AnimationManager::new().handle_message(message);
    let mut animated: Vec<_> = apps
        .requests()
        .into_iter()
        .filter_map(|request| match request {
            Request::BeginWindowAnimation(window, _, _) => Some(window),
            _ => None,
        })
        .collect();
    animated.sort();
    assert_eq!(animated, windows);
    assert_eq!(
        std::iter::from_fn(|| broadcasts.try_recv().ok())
            .filter(|(_, event)| matches!(event, BroadcastEvent::LayoutChanged { .. }))
            .count(),
        1
    );
}

#[test]
fn membership_removal_events_retile_once_and_ignore_repeated_notifications() {
    for kind in 0..3 {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
        let removed = WindowId::new(1, 2);
        let wsid = reactor.test_window_server_id(removed);
        let event = || match kind {
            0 => Event::WindowMinimized(removed),
            1 => Event::WindowDestroyed(removed),
            _ => Event::WindowClosed(wsid),
        };
        let before = reactor.layout_calculations.len();
        reactor.handle_event(event());
        assert_eq!(reactor.layout_calculations.len() - before, 1, "{:?}", event());
        reactor.handle_event(event());
        assert_eq!(reactor.layout_calculations.len() - before, 1);
        apps.simulate_until_quiet(&mut reactor);
        let layout = test_layout(&mut reactor, space, screen);
        assert_eq!(layout.len(), 1);
        assert_eq!(layout[0].0, WindowId::new(1, 1));
        assert!(apps.windows[&layout[0].0].frame.same_as(layout[0].1));
    }
}

#[test]
fn inventory_does_not_replace_geometry_owned_by_pending_rift_transaction() {
    let (mut reactor, wid, wsid, _, _, frame) = reactor_with_window_on_space1();
    reactor.discover_test_windows(
        wid.pid,
        vec![(wid, make_window_info(frame, Some(wsid), "Window", None))],
        vec![wid],
    );
    let layout_updates = reactor.layout_calculations.len();

    let mut target = frame;
    target.origin.x = 200.0;
    let txid = reactor.window_tx_store.begin(wsid, None);
    reactor.window_tx_store.insert(wsid, txid, target);

    let mut parked = frame;
    parked.origin.x += frame.size.width;
    reactor.discover_test_windows(
        wid.pid,
        vec![(wid, make_window_info(parked, Some(wsid), "Window", None))],
        vec![wid],
    );

    assert!(
        reactor.windows.window(wid).unwrap().frame_monotonic.same_as(frame),
        "inventory must not feed a transient Rift-owned frame back into model geometry"
    );
    assert_eq!(
        reactor.window_tx_store.get(&wsid).and_then(|record| record.target()),
        Some(target)
    );
    assert_eq!(
        reactor.layout_calculations.len(),
        layout_updates,
        "a passive inventory refresh must not schedule another arrange"
    );

    reactor.window_tx_store.clear_target(&wsid);
    reactor.discover_test_windows(
        wid.pid,
        vec![(wid, make_window_info(parked, Some(wsid), "Window", None))],
        vec![wid],
    );
    assert!(
        reactor.windows.window(wid).unwrap().frame_monotonic.same_as(frame),
        "after inventory geometry becomes authoritative, arrange must restore the tiled frame"
    );
    assert_eq!(
        reactor.window_tx_store.get(&wsid).and_then(|record| record.target()),
        Some(frame),
        "the authoritative inventory change must trigger a corrective frame transaction"
    );
    assert_eq!(
        reactor.layout_calculations.len(),
        layout_updates + 1,
        "an authoritative inventory geometry change must still arrange once"
    );
}

#[test]
fn layout_query_exposes_active_and_inactive_workspace_container_trees() {
    let mut reactor = test_reactor();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.handle_test_layout_event(LayoutEvent::SpaceExposed(space, screen.size));
    for window in [WindowId::new(42, 1), WindowId::new(42, 2)] {
        reactor.insert_test_window_state(window, screen, None, true);
        reactor.assign_test_window_to_active_workspace(space, window);
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, window));
    }

    let state = reactor.query_layout_state(None, None).expect("layout state");
    assert_eq!(state.space_id, space.get());
    assert!(state.is_active_workspace);
    assert_eq!(state.selected_window, state.container_tree.children[1].window_id);
    assert_eq!(
        state.container_tree.node_type,
        rift_protocol::ContainerNodeType::Container
    );
    assert_eq!(state.container_tree.children.len(), 2);
    assert!(state.container_tree.frame.size.width > 0.0);
    assert!(state.container_tree.frame.size.height > 0.0);
    assert!(state.container_tree.children.iter().all(|node| node.frame.size.width > 0.0));
    assert!(state.container_tree.children.iter().all(|node| node.frame.size.height > 0.0));
    assert_eq!(
        state
            .container_tree
            .children
            .iter()
            .filter(|node| node.window_id.is_some())
            .count(),
        2
    );

    let original_workspace = state.workspace_id;
    reactor.handle_test_layout_command(LayoutCommand::NextWorkspace(Some(false)));
    let inactive = reactor
        .query_layout_state(Some(space.get()), Some(original_workspace))
        .expect("inactive workspace layout state");
    assert!(!inactive.is_active_workspace);
    assert_eq!(inactive.workspace_id, original_workspace);
    assert!(reactor.query_layout_state(Some(space.get()), Some(usize::MAX)).is_none());
}

#[test]
fn config_reload_propagates_non_keybinding_changes_to_wm_controller() {
    let mut reactor = test_reactor();
    let (wm_tx, mut wm_rx) = actor::channel();
    reactor.channels.wm_sender = Some(wm_tx);

    let mut updated = reactor.config.clone();
    updated.settings.focus_follows_mouse = !updated.settings.focus_follows_mouse;
    updated.settings.mouse_follows_focus = !updated.settings.mouse_follows_focus;
    updated.settings.mouse_hides_on_focus = !updated.settings.mouse_hides_on_focus;

    reactor.handle_event(Event::ConfigUpdated(Box::new(updated.clone())));

    let (_, event) = wm_rx.try_recv().expect("config update should reach wm controller");
    let WmEvent::ConfigUpdated(actual) = event else {
        panic!("expected config update, got {event:?}");
    };
    assert_eq!(
        actual.settings.focus_follows_mouse,
        updated.settings.focus_follows_mouse
    );
    assert_eq!(
        actual.settings.mouse_follows_focus,
        updated.settings.mouse_follows_focus
    );
    assert_eq!(
        actual.settings.mouse_hides_on_focus,
        updated.settings.mouse_hides_on_focus
    );
}

#[test]
fn it_ignores_stale_resize_events() {
    let (mut apps, mut reactor) = test_context();
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
        vec![Some(SpaceId::new(1))],
    ));

    reactor.handle_events(apps.make_app(1, make_windows(2)));
    let requests = apps.requests();
    assert!(!requests.is_empty());
    let events_1 = apps.simulate_events_for_requests(requests);

    reactor.handle_events(apps.make_app(2, make_windows(2)));
    assert!(!apps.requests().is_empty());

    for event in dbg!(events_1) {
        reactor.handle_event(event);
    }
    let requests = apps.requests();
    assert!(
        requests.is_empty(),
        "got requests when there should have been none: {requests:?}"
    );
}

#[test]
fn inventory_from_an_older_space_topology_is_discarded_and_retried() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let old_space = SpaceId::new(1);
    let new_space = SpaceId::new(59);
    let pid = 91;
    let wid = WindowId::new(pid, 1);
    let (app_tx, mut app_rx) = actor::channel();

    reactor.handle_event(space_state_event(vec![screen], vec![Some(old_space)]));
    reactor.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.stale-inventory".into()),
            localized_name: Some("Stale Inventory".into()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });

    reactor.request_window_inventory(pid);
    let (_, Request::RefreshWindowInventory(stale_token)) =
        app_rx.try_recv().expect("the initial inventory should be requested")
    else {
        panic!("expected a window inventory request");
    };

    reactor.handle_loop_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_loop_event(Event::WindowsDiscovered {
        pid,
        token: stale_token,
        successful: true,
        new: vec![(wid, make_window_info(screen, None, "Late Window", None))],
        known_visible: vec![wid],
    });

    assert!(
        !reactor.windows.contains_window(wid),
        "a reply requested for the old Space topology must not mutate window state"
    );
    assert!(!reactor.window_inventory_manager.in_flight.contains_key(&pid));
    assert!(reactor.window_inventory_manager.pending.contains(&pid));
    assert!(app_rx.try_recv().is_err());
    reactor.handle_loop_event(space_state_event(vec![screen], vec![Some(new_space)]));
    let (_, Request::RefreshWindowInventory(fresh_token)) = app_rx
        .try_recv()
        .expect("discarding a stale reply should immediately request a fresh inventory")
    else {
        panic!("expected a replacement window inventory request");
    };
    assert_ne!(fresh_token.request_id, stale_token.request_id);
    assert_ne!(fresh_token.topology_revision, stale_token.topology_revision);
    for token in [stale_token, fresh_token] {
        reactor.handle_loop_event(Event::WindowsDiscovered {
            pid,
            token,
            successful: true,
            new: vec![],
            known_visible: vec![],
        });
        assert_eq!(
            reactor.window_inventory_manager.in_flight.get(&pid),
            (token == stale_token).then_some(&fresh_token)
        );
    }
    assert!(!reactor.window_inventory_manager.pending.contains(&pid));
}

#[test]
fn it_sends_writes_when_stale_read_state_looks_same_as_written_state() {
    let (mut apps, mut reactor) = test_context();
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
        vec![Some(SpaceId::new(1))],
    ));

    reactor.handle_events(apps.make_app(1, make_windows(2)));
    let events_1 = apps.simulate_events();
    let state_1 = apps.windows.clone();
    assert!(!state_1.is_empty());

    for event in events_1 {
        reactor.handle_event(event);
    }
    assert!(apps.requests().is_empty());

    reactor.handle_events(apps.make_app(2, make_windows(1)));
    let _events_2 = apps.simulate_events();

    reactor.handle_event(Event::WindowDestroyed(WindowId::new(2, 1)));
    let _events_3 = apps.simulate_events();
    let state_3 = apps.windows;

    // These should be the same, because we should have resized the first
    // two windows both at the beginning, and at the end when the third
    // window was destroyed.
    for (wid, state) in dbg!(state_1) {
        assert!(state_3.contains_key(&wid), "{wid:?} not in {state_3:#?}");
        assert_eq!(state.frame, state_3[&wid].frame);
    }
}

#[test]
fn a_destroyed_window_takes_its_size_constraints_with_it() {
    let (mut apps, mut reactor) = test_context();
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
        vec![Some(SpaceId::new(1))],
    ));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    let wid = WindowId::new(1, 1);
    assert!(reactor.layout_manager.layout_engine.has_window_constraints(wid));
    reactor.handle_event(Event::WindowDestroyed(wid));
    assert!(!reactor.layout_manager.layout_engine.has_window_constraints(wid));
}

#[test]
fn a_quitting_app_takes_its_windows_size_constraints_with_it() {
    let (mut apps, mut reactor) = test_context();
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
        vec![Some(SpaceId::new(1))],
    ));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    let has_constraints =
        |reactor: &Reactor, wid| reactor.layout_manager.layout_engine.has_window_constraints(wid);
    let quitting = [WindowId::new(1, 1), WindowId::new(1, 2)];
    let staying = WindowId::new(2, 1);
    assert!(quitting.iter().all(|&wid| has_constraints(&reactor, wid)));
    reactor.handle_event(Event::ApplicationThreadTerminated(1));
    assert!(quitting.iter().all(|&wid| !has_constraints(&reactor, wid)));
    assert!(has_constraints(&reactor, staying));
}

#[test]
fn it_manages_windows_on_enabled_spaces() {
    let (mut apps, mut reactor) = test_context();
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(SpaceId::new(1))]));

    reactor.handle_events(apps.make_app(1, make_windows(1)));

    let _events = apps.simulate_events();
    assert_eq!(
        full_screen,
        apps.windows.get(&WindowId::new(1, 1)).expect("Window was not resized").frame,
    );
}

#[test]
fn it_clears_screen_state_when_no_displays_are_reported() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(SpaceId::new(1))]));
    assert_eq!(1, reactor.space_state.screens.len());

    reactor.handle_event(space_state_event(vec![], vec![]));
    assert!(reactor.space_state.screens.is_empty());
    assert_eq!(reactor.raw_command_space(), None);
    assert_eq!(reactor.space_state.menu_bar_space, None);
    assert!(reactor.space_state.display_space_ids.is_empty());

    reactor.handle_event(space_state_event(vec![], vec![]));
    assert!(reactor.space_state.screens.is_empty());
    assert_eq!(reactor.raw_command_space(), None);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(SpaceId::new(1))]));
    assert_eq!(1, reactor.space_state.screens.len());
}

#[test]
fn workspace_command_space_follows_forwarded_space_snapshot() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let old_space = SpaceId::new(1);
    let new_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(old_space)]));
    make_active_app_with_count(&mut apps, &mut reactor, 1, 1, Some(WindowId::new(1, 1)));

    assert_eq!(reactor.workspace_command_space(), Some(old_space));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(new_space)]));

    assert_eq!(
        reactor.workspace_command_space(),
        Some(new_space),
        "workspace commands must follow the forwarded active screen space, not stale main-window space",
    );
}

#[test]
fn forwarded_active_spaces_filter_active_workspace_context() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let inactive_space = SpaceId::new(1);
    let active_space = SpaceId::new(2);

    reactor.handle_event(space_state_event_with(
        vec![left, right],
        vec![Some(inactive_space), Some(active_space)],
        |state| {
            state.active_spaces = [active_space].into_iter().collect();
            state.menu_bar_space = Some(active_space);
            state.command_space = Some(active_space);
        },
    ));

    assert!(!reactor.is_space_active(inactive_space));
    assert!(reactor.is_space_active(active_space));
    assert_eq!(
        reactor.space_state.active_spaces,
        [active_space].into_iter().collect(),
        "the stored forwarded state should reflect the authority's active-space set",
    );
}

#[test]
fn forwarded_space_snapshot_respects_default_disable_policy() {
    let mut reactor = test_reactor();
    reactor.config.settings.default_disable = true;

    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

    assert!(
        !reactor.is_space_active(space),
        "forwarded raw active spaces must still be filtered by default_disable policy"
    );
}

#[test]
fn forwarded_space_snapshot_respects_one_space_policy() {
    let mut reactor = test_reactor();
    reactor.one_space = true;

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    assert!(reactor.is_space_active(space1));
    assert!(
        !reactor.is_space_active(space2),
        "forwarded raw active spaces must not bypass one_space filtering"
    );
}

#[test]
fn forwarded_space_snapshot_respects_toggled_space_activation_policy() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let other_screen = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let other_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen, other_screen], vec![
        Some(space),
        Some(other_space),
    ]));
    assert!(reactor.is_space_active(space));

    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::ToggleSpaceActivated,
    )));
    assert!(!reactor.is_space_active(space));

    reactor.handle_event(space_state_event_with(
        vec![screen, other_screen],
        vec![Some(space), Some(other_space)],
        |snapshot| {
            snapshot
                .display_space_ids
                .insert(snapshot.screens[0].display_uuid.clone(), vec![
                    SpaceId::new(4),
                    space,
                    SpaceId::new(3),
                ]);
            snapshot.display_space_ids.remove(&snapshot.screens[1].display_uuid);
        },
    ));

    assert!(
        !reactor.is_space_active(space),
        "forwarded raw active spaces must not re-enable a space disabled by ToggleSpaceActivated"
    );

    let displays = reactor.query_displays();
    let display = serde_json::to_value(rift_protocol::DisplayData::from(displays[0].clone()))
        .expect("serialize display query");
    assert_eq!(display["is_visible_space"], true);
    assert_eq!(display["is_active_space"], false);
    assert_eq!(display["is_active_context"], true);
    assert_eq!(display["active_space_ids"], serde_json::json!([]));
    assert_eq!(display["inactive_space_ids"], serde_json::json!([4, 1, 3]));
    assert!(displays[1].is_visible_space);
    assert!(displays[1].is_active_space);
    assert!(!displays[1].is_active_context);
    assert_eq!(displays[1].active_space_ids, [other_space.get()]);
    assert!(displays[1].inactive_space_ids.is_empty());

    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::ToggleSpaceActivated,
    )));
    let displays = reactor.query_displays();
    assert!(displays[0].is_active_space);
    assert_eq!(displays[0].active_space_ids, [space.get()]);
    assert_eq!(displays[0].inactive_space_ids, [4, 3]);
}

#[test]
fn gesture_routes_exclude_disabled_displays_and_clear_when_all_are_disabled() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));
    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);
    reactor.update_event_tap_layout_mode();
    let initial = input_rx.try_recv().unwrap().1;
    assert!(matches!(initial, input::Request::LayoutModesChanged(modes) if modes.len() == 2));

    for (space, expected) in [
        (left_space, vec![right_space]),
        (right_space, vec![]),
        (left_space, vec![left_space]),
    ] {
        reactor.space_state.command_space = Some(space);
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::ToggleSpaceActivated,
        )));
        let modes = std::iter::from_fn(|| input_rx.try_recv().ok())
            .filter_map(|(_, request)| match request {
                input::Request::LayoutModesChanged(modes) => Some(modes),
                _ => None,
            })
            .last()
            .expect("activation changes must update gesture routing, including an empty set");
        assert_eq!(
            modes.into_iter().map(|(space, _)| space).collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn layout_commands_follow_active_display_space_across_active_displays() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    let source = WindowId::new(1, 1);
    let target_a = WindowId::new(1, 2);
    let target_b = WindowId::new(1, 3);
    let windows = [
        (source, WindowServerId::new(101), left_space, left),
        (target_a, WindowServerId::new(102), right_space, right),
        (target_b, WindowServerId::new(103), right_space, right),
    ];

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));

    reactor.add_test_app(1);

    reactor.handle_test_layout_event(LayoutEvent::SpaceExposed(left_space, left.size));
    reactor.handle_test_layout_event(LayoutEvent::SpaceExposed(right_space, right.size));

    let left_workspace = reactor.test_workspace(left_space, 0);
    let right_workspace = reactor.test_workspace(right_space, 0);

    for (wid, wsid, space, frame) in windows {
        reactor.add_test_window(wid, wsid, Some(space), frame);
        let workspace = if space == left_space {
            left_workspace
        } else {
            right_workspace
        };
        assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
    }

    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(right_space, target_a));

    assert_eq!(reactor.workspace_command_space(), Some(left_space));
    assert_eq!(reactor.command_context_space(), Some(left_space));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(target_a)
    );

    reactor.handle_test_layout_command(LayoutCommand::NextWindow);

    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(source),
        "non-workspace layout commands should follow the active display space"
    );
}

#[test]
fn workspace_commands_follow_active_display_space_across_active_displays() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    let source = WindowId::new(1, 1);
    let target = WindowId::new(1, 2);
    let windows = [
        (source, WindowServerId::new(201), left_space, left),
        (target, WindowServerId::new(202), right_space, right),
    ];

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));

    reactor.add_test_app(1);

    reactor.handle_test_layout_event(LayoutEvent::SpaceExposed(left_space, left.size));
    reactor.handle_test_layout_event(LayoutEvent::SpaceExposed(right_space, right.size));

    let left_workspaces = reactor.test_workspace_ids(left_space);
    let right_workspaces = reactor.test_workspace_ids(right_space);
    let left_workspace = left_workspaces[0];
    let next_left_workspace = left_workspaces[1];
    let right_workspace = right_workspaces[0];

    for (wid, wsid, space, frame) in windows {
        reactor.add_test_window(wid, wsid, Some(space), frame);
        let workspace = if space == left_space {
            left_workspace
        } else {
            right_workspace
        };
        assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
    }

    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(right_space, target));

    assert_eq!(reactor.workspace_command_space(), Some(left_space));
    assert_eq!(reactor.command_context_space(), Some(left_space));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space),
        Some(right_workspace)
    );

    reactor.handle_test_layout_command(LayoutCommand::NextWorkspace(None));

    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(left_space),
        Some(next_left_workspace),
        "workspace commands should follow the active display space"
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space),
        Some(right_workspace),
        "workspace commands should not switch the focused window's display when it is not active"
    );
}

#[test]
fn workspace_switch_arrange_is_scoped_to_its_command_space() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));

    reactor.add_test_app(1);
    let window = WindowId::new(1, 1);
    reactor.add_test_window(window, WindowServerId::new(501), Some(left_space), left);
    reactor.assign_test_window_to_active_workspace(left_space, window);
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(left_space, window));
    let before = reactor.layout_calculations.len();
    reactor.handle_test_layout_command(LayoutCommand::NextWorkspace(None));
    assert_eq!(&reactor.layout_calculations[before..], &[left_space]);
}

#[test]
fn no_op_workspace_switch_does_not_request_arrangement() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let space = SpaceId::new(1);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

    let before = reactor.layout_calculations.len();
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(usize::MAX));
    assert_eq!(reactor.layout_calculations.len(), before);
}

#[test]
fn scrolling_focus_warps_to_revealed_window() {
    for (ratio, animated, enabled) in [
        (1.0, false, true),
        (1.0, true, true),
        (0.5, false, true),
        (0.5, true, true),
        (1.0, true, false),
    ] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let focused = WindowId::new(1, 2);
        let target = WindowId::new(1, 1);
        let mut config = reactor.config.clone();
        config.settings.layout.scrolling.column_width_ratio = ratio;
        config.settings.layout.scrolling.animate = Some(animated);
        config.settings.layout.scrolling.preserve_window_sizes = false;
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&config.settings.layout);
        reactor.config = config;
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode: LayoutMode::Scrolling,
        });
        make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(focused));
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, focused));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(
            reactor.window_center_on_known_screen(target).is_none(),
            ratio == 1.0
        );
        let (animation_tx, _animation_rx) = super::animation::AnimationSender::channel();
        reactor.animation_tx = Some(animation_tx);
        reactor.config.settings.mouse_follows_focus = enabled;
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.focus_plans = Some(raise_tx);
        let (input_tx, mut input_rx) = actor::channel();
        reactor.channels.input_tx = Some(input_tx);

        reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));

        let request = next_raise(&mut raise_rx);
        let (window, _) = request.focus_window.unwrap();
        assert_eq!(window, target);
        let center = CGPoint::new(if ratio == 1.0 { 450.0 } else { 250.0 }, 500.0);
        let mut warps = Vec::new();
        while let Ok((_, request)) = input_rx.try_recv() {
            if let crate::actor::input::Request::Warp(point, _) = request {
                warps.push(point);
            }
        }
        assert_eq!(
            warps,
            if enabled { vec![center] } else { vec![] },
            "ratio={ratio}, animated={animated}, enabled={enabled}"
        );
        assert!(raise_rx.try_recv().is_err());
    }
}

#[test]
fn ordinary_focus_keeps_warp_in_raise_request() {
    for mode in [
        LayoutMode::Traditional,
        LayoutMode::Bsp,
        LayoutMode::Stack,
        LayoutMode::MasterStack,
        LayoutMode::Floating,
    ] {
        for enabled in [true, false] {
            let (mut apps, mut reactor) = test_context();
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            let space = SpaceId::new(1);
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
            reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                workspace: None,
                mode,
            });
            make_active_app(
                &mut apps,
                &mut reactor,
                1,
                make_windows(2),
                Some(WindowId::new(1, 2)),
            );
            reactor.config.settings.mouse_follows_focus = enabled;
            let (raise_tx, mut raise_rx) = actor::channel();
            reactor.focus_plans = Some(raise_tx);
            let (input_tx, mut input_rx) = actor::channel();
            reactor.channels.input_tx = Some(input_tx);
            let centers: HashMap<_, _> = (1..=2)
                .filter_map(|idx| {
                    let window = WindowId::new(1, idx);
                    Some((window, reactor.window_center_on_known_screen(window)?))
                })
                .collect();
            reactor.handle_test_layout_command(LayoutCommand::NextWindow);
            let target = reactor.layout_manager.layout_engine.focused_window().unwrap();
            let center = centers[&target];

            let request = next_raise(&mut raise_rx);
            assert_eq!(
                request.focus_window,
                Some((target, enabled.then_some(center))),
                "{mode:?}"
            );
            assert!(
                !std::iter::from_fn(|| input_rx.try_recv().ok())
                    .any(|(_, request)| matches!(request, input::Request::WarpRelative { .. }))
            );
            assert!(raise_rx.try_recv().is_err());
        }
    }
}

#[test]
fn cross_display_workspace_focus_keeps_relative_warp() {
    for mode in [LayoutMode::Traditional, LayoutMode::Scrolling] {
        for enabled in [true, false] {
            let (mut apps, mut reactor, _left, right) = two_displays(shared_settings());
            reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                workspace: None,
                mode,
            });
            apps.simulate_until_quiet(&mut reactor);
            let mut source_window = make_window(1);
            source_window.frame.origin = CGPoint::new(1100., 100.);
            make_active_app(
                &mut apps,
                &mut reactor,
                2,
                vec![source_window],
                Some(WindowId::new(2, 1)),
            );
            let source_frame = reactor.windows.window(WindowId::new(2, 1)).unwrap().frame_monotonic;
            assert!(shared_right().contains(source_frame.mid()));
            let target = WindowId::new(1, 1);
            let frame = reactor.windows.window(target).unwrap().frame_monotonic;
            reactor.space_state.command_space = Some(right);
            reactor.config.settings.mouse_follows_focus = enabled;
            let (input_tx, mut input_rx) = actor::channel();
            reactor.channels.input_tx = Some(input_tx);
            let (raise_tx, mut raise_rx) = actor::channel();
            reactor.focus_plans = Some(raise_tx);
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));

            let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
                .filter_map(|(_, request)| match request {
                    input::Request::Warp(..) | input::Request::WarpRelative { .. } => Some(request),
                    _ => None,
                })
                .collect();
            assert!(
                matches!(warps.as_slice(), [input::Request::WarpRelative { from: Some(from), to, .. }]
                if *from == source_frame && *to == frame),
                "{mode:?}, enabled={enabled}: {warps:?}"
            );
            let request = next_raise(&mut raise_rx);
            assert_eq!(request.focus_window, Some((target, None)));
            assert!(raise_rx.try_recv().is_err());
        }
    }
}

#[test]
fn only_move_node_requests_post_arrange_mouse_warp() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let focused = WindowId::new(1, 2);

    reactor.config.settings.mouse_follows_focus = true;
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(focused));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.main_window(), Some(focused));

    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Left));
    assert!(
        std::iter::from_fn(|| input_rx.try_recv().ok())
            .any(|(_, req)| matches!(req, input::Request::Warp(..)))
    );
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));
    // MoveFocus at the edge has no destination and must not issue a post-arrange warp.
    assert!(
        !std::iter::from_fn(|| input_rx.try_recv().ok())
            .any(|(_, req)| matches!(req, input::Request::Warp(..)))
    );
}

#[test]
fn command_space_only_snapshot_does_not_trigger_full_space_reconcile() {
    let (mut apps, mut reactor) = test_context();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
    assert!(apps.requests().is_empty());

    let event =
        space_state_event_with(vec![left, right], vec![Some(space1), Some(space2)], |state| {
            state.menu_bar_space = Some(space2);
            state.command_space = Some(space2);
        });
    let Event::SpaceStateChanged(snapshot) = event else {
        panic!()
    };
    reactor.handle_event(Event::SpaceStateChanged(snapshot.clone()));
    let before = reactor.window_inventory_manager.in_flight.clone();
    let calculations = reactor.layout_calculations.len();
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    assert_eq!(reactor.layout_calculations.len(), calculations);
    assert_eq!(reactor.window_inventory_manager.in_flight, before);
    assert!(reactor.window_inventory_manager.pending.is_empty());

    assert_eq!(reactor.workspace_command_space(), Some(space2));
    assert!(
        apps.requests().is_empty(),
        "changing only command_space should not trigger visible-window refresh or space reconciliation"
    );
}

#[test]
fn active_display_update_only_changes_command_context() {
    let (mut apps, mut reactor) = test_context();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
    assert!(apps.requests().is_empty());

    reactor.handle_event(Event::ActiveDisplayChanged {
        menu_bar_space: Some(right_space),
        command_space: Some(right_space),
    });

    assert_eq!(reactor.workspace_command_space(), Some(right_space));
    assert_eq!(reactor.space_state.menu_bar_space, Some(right_space));
    assert!(
        apps.requests().is_empty(),
        "active-display updates must not trigger window discovery"
    );
}

fn display_focus_context() -> (Reactor, SpaceId, SpaceId) {
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| display.take());
    let mut reactor = test_reactor_with_workspace_count(3);
    let (left, right) = (SpaceId::new(1), SpaceId::new(2));
    let frames = [0., 1000.].map(|x| CGRect::new(CGPoint::new(x, 0.), CGSize::new(1000., 1000.)));
    reactor.handle_event(space_state_event(frames.to_vec(), vec![Some(left), Some(right)]));
    (reactor, left, right)
}

fn focus_display_command(selector: DisplaySelector) -> Event {
    Event::Command(Command::Reactor(ReactorCommand::FocusDisplay(selector)))
}

#[test]
fn focus_display_empty_target_routes_workspace_commands_and_return_direction() {
    let (mut reactor, left, right) = display_focus_context();
    let left_workspace = reactor.test_workspace(left, 0);
    let next_right_workspace = reactor.test_workspace(right, 1);
    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.focus_plans = Some(raise_tx);
    reactor.handle_event(focus_display_command(DisplaySelector::Direction(
        Direction::Right,
    )));
    assert_eq!(reactor.raw_command_space(), Some(right));
    assert_eq!(reactor.space_state.menu_bar_space, Some(right));
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| {
        assert_eq!(display.borrow().as_deref(), Some("test-display-1"));
    });
    assert!(std::iter::from_fn(|| input_rx.try_recv().ok()).any(
        |(_, req)| matches!(req, input::Request::Warp(point, _) if point == CGPoint::new(1500., 500.))
    ));
    assert!(raise_rx.try_recv().is_err());
    let engine = &reactor.layout_manager.layout_engine;
    assert!(
        engine
            .workspaces()
            .windows_in_active_workspace(&reactor.windows, right)
            .is_empty()
    );
    assert_eq!(engine.focused_window(), None);
    reactor.handle_test_layout_command(LayoutCommand::NextWorkspace(Some(false)));
    let engine = &reactor.layout_manager.layout_engine;
    assert_eq!(engine.workspaces().active_workspace(left), Some(left_workspace));
    assert_eq!(
        engine.workspaces().active_workspace(right),
        Some(next_right_workspace)
    );
    // Resolve the return direction without an intervening native notification.
    reactor.handle_event(focus_display_command(DisplaySelector::Direction(
        Direction::Left,
    )));
    assert_eq!(reactor.raw_command_space(), Some(left));
}

#[test]
fn focus_display_with_window_preserves_selection_raise_and_cursor() {
    for remember_focus in [false, true] {
        let (mut reactor, left, right) = display_focus_context();
        reactor.space_state.screens[1].frame.origin = CGPoint::new(0., 1000.);
        reactor.add_test_app(1);
        reactor.handle_event(Event::ApplicationGloballyActivated(1));
        let window = WindowId::new(1, 1);
        let frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(400., 300.));
        reactor.add_test_window(window, WindowServerId::new(101), Some(left), frame);
        let workspace = reactor.test_workspace(left, 0);
        assert!(reactor.assign_test_window_to_workspace(left, window, workspace));
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(left, window));
        reactor.layout_manager.layout_engine.commit_workspace_focus(
            &mut reactor.windows,
            left,
            remember_focus.then_some(window),
        );
        let center = reactor.windows.window(window).unwrap().frame_monotonic.mid();
        reactor.handle_event(focus_display_command(DisplaySelector::Direction(
            Direction::Down,
        )));
        let (input_tx, mut input_rx) = actor::channel();
        reactor.channels.input_tx = Some(input_tx);
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.focus_plans = Some(raise_tx);
        reactor.handle_event(focus_display_command(DisplaySelector::Direction(Direction::Up)));
        assert_eq!(reactor.raw_command_space(), Some(left));
        assert!(
            std::iter::from_fn(|| input_rx.try_recv().ok())
                .any(|(_, req)| matches!(req, input::Request::Warp(point, _) if point == center))
        );
        assert!(matches!(
            raise_rx.try_recv().unwrap().1,
            FocusPlan {
                focus_window: Some((wid, _)), focus_quiet: Quiet::Yes, ..
            } if wid == window
        ));
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(window)
        );
        reactor.handle_event(focus_display_command(DisplaySelector::Direction(
            Direction::Down,
        )));
        assert_eq!(reactor.raw_command_space(), Some(right));
        reactor.handle_event(Event::WindowServerFocusChanged(window, left, None));
        assert_eq!(reactor.raw_command_space(), Some(left));
        assert_eq!(reactor.main_window(), Some(window));
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(window)
        );
        reactor.space_state.command_space = Some(right);
        reactor.handle_loop_event(Event::MouseMoved(WindowServerId::new(101)));
        assert_eq!(reactor.raw_command_space(), Some(left));
    }
}

#[test]
fn focus_display_invalid_or_inactive_target_preserves_context() {
    let (mut reactor, left, right) = display_focus_context();
    reactor.handle_event(focus_display_command(DisplaySelector::Index(99)));
    assert_eq!(reactor.raw_command_space(), Some(left));
    reactor.space_state.active_spaces.remove(&right);
    reactor.active_spaces.remove(&right);
    reactor.handle_event(focus_display_command(DisplaySelector::Direction(
        Direction::Right,
    )));
    assert_eq!(reactor.raw_command_space(), Some(left));
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| assert!(display.borrow().is_none()));
}

struct DesktopFocusTestGuard;

impl DesktopFocusTestGuard {
    fn new(succeeds: bool) -> Self {
        window_server::TEST_DESKTOP_FOCUS_DISPLAYS.with(|displays| displays.borrow_mut().clear());
        window_server::TEST_DESKTOP_FOCUS_SUCCEEDS.with(|flag| flag.set(succeeds));
        Self
    }
}

impl Drop for DesktopFocusTestGuard {
    fn drop(&mut self) {
        window_server::TEST_DESKTOP_FOCUS_DISPLAYS.with(|displays| displays.borrow_mut().clear());
        window_server::TEST_DESKTOP_FOCUS_SUCCEEDS.with(|flag| flag.set(false));
    }
}

fn latest_menu_active_space(rx: &mut menu_bar::Receiver) -> Option<SpaceId> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|(_, event)| match event {
            menu_bar::Event::Update(update) => update
                .displays
                .into_iter()
                .find(|display| display.is_active_context)
                .map(|display| display.space),
            _ => None,
        })
        .last()
}

#[test]
fn switching_to_empty_active_workspace_on_other_display_focuses_desktop_and_refreshes_menu() {
    let _guard = DesktopFocusTestGuard::new(true);
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| display.take());
    let mut settings = shared_settings();
    settings.default_workspace_count = 2;
    let (mut apps, mut reactor, left, right) = two_displays(settings);
    let mut left_window = make_windows(1).pop().unwrap();
    left_window.frame.origin = CGPoint::new(100., 100.);
    make_active_app(
        &mut apps,
        &mut reactor,
        1,
        vec![left_window],
        Some(WindowId::new(1, 1)),
    );
    assert!(
        reactor
            .layout_manager
            .layout_engine
            .workspaces()
            .windows_in_active_workspace(&reactor.windows, right)
            .is_empty()
    );
    let right_ws = reactor
        .layout_manager
        .layout_engine
        .workspaces()
        .active_workspace(right)
        .unwrap();
    let right_index = reactor
        .layout_manager
        .layout_engine
        .workspaces()
        .catalog()
        .position(|id| id == right_ws)
        .unwrap();
    let (menu_tx, mut menu_rx) = actor::channel();
    reactor.menu_tx = Some(menu_tx);
    reactor.maybe_send_menu_update();
    assert_eq!(latest_menu_active_space(&mut menu_rx), Some(left));

    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);
    reactor.config.settings.mouse_follows_focus = true;
    reactor.space_state.command_space = Some(left);
    window_server::TEST_DESKTOP_FOCUS_DISPLAYS.with(|displays| displays.borrow_mut().clear());

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(right_index));

    assert_eq!(reactor.raw_command_space(), Some(right));
    assert_eq!(reactor.space_state.menu_bar_space, Some(right));
    assert_eq!(latest_menu_active_space(&mut menu_rx), Some(right));
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| {
        assert_eq!(display.borrow().as_deref(), Some("test-display-1"));
    });
    window_server::TEST_DESKTOP_FOCUS_DISPLAYS.with(|displays| {
        assert_eq!(displays.borrow().as_slice(), ["test-display-1"]);
    });
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), None);
    assert!(reactor.suppress_auto_workspace_switch_until_input);
    let warps: Vec<_> = std::iter::from_fn(|| input_rx.try_recv().ok())
        .filter_map(|(_, req)| match req {
            input::Request::Warp(..) | input::Request::WarpRelative { .. } => Some(req),
            _ => None,
        })
        .collect();
    assert!(
        matches!(warps.as_slice(), [input::Request::WarpRelative { .. }]),
        "expected a single relative display warp, got {warps:?}"
    );
}

#[test]
fn focus_display_and_move_mouse_to_empty_display_activate_context_and_focus_desktop() {
    for move_mouse in [false, true] {
        let _guard = DesktopFocusTestGuard::new(true);
        let (mut reactor, left, right) = display_focus_context();
        reactor.add_test_app(1);
        reactor.handle_event(Event::ApplicationGloballyActivated(1));
        let window = WindowId::new(1, 1);
        let frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(400., 300.));
        reactor.add_test_window(window, WindowServerId::new(101), Some(left), frame);
        let workspace = reactor.test_workspace(left, 0);
        assert!(reactor.assign_test_window_to_workspace(left, window, workspace));
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(left, window));
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(left, window));

        let (menu_tx, mut menu_rx) = actor::channel();
        reactor.menu_tx = Some(menu_tx);
        reactor.maybe_send_menu_update();
        assert_eq!(latest_menu_active_space(&mut menu_rx), Some(left));

        let command = if move_mouse {
            Event::Command(Command::Reactor(ReactorCommand::MoveMouseToDisplay(
                DisplaySelector::Direction(Direction::Right),
            )))
        } else {
            focus_display_command(DisplaySelector::Direction(Direction::Right))
        };
        window_server::TEST_DESKTOP_FOCUS_DISPLAYS.with(|displays| displays.borrow_mut().clear());
        reactor.handle_event(command);

        assert_eq!(
            reactor.raw_command_space(),
            Some(right),
            "move_mouse={move_mouse}"
        );
        assert_eq!(
            reactor.space_state.menu_bar_space,
            Some(right),
            "move_mouse={move_mouse}"
        );
        assert_eq!(
            latest_menu_active_space(&mut menu_rx),
            Some(right),
            "move_mouse={move_mouse}"
        );
        crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| {
            assert_eq!(display.borrow().as_deref(), Some("test-display-1"));
        });
        window_server::TEST_DESKTOP_FOCUS_DISPLAYS.with(|displays| {
            assert_eq!(displays.borrow().as_slice(), ["test-display-1"]);
        });
        assert_eq!(reactor.layout_manager.layout_engine.focused_window(), None);
    }
}

#[test]
fn active_display_changed_refreshes_menu_bar_for_empty_display() {
    let (mut reactor, left, right) = display_focus_context();
    let (menu_tx, mut menu_rx) = actor::channel();
    reactor.menu_tx = Some(menu_tx);
    reactor.maybe_send_menu_update();
    assert_eq!(latest_menu_active_space(&mut menu_rx), Some(left));

    reactor.handle_event(Event::ActiveDisplayChanged {
        menu_bar_space: Some(right),
        command_space: Some(right),
    });

    assert_eq!(reactor.workspace_command_space(), Some(right));
    assert_eq!(reactor.space_state.menu_bar_space, Some(right));
    assert_eq!(latest_menu_active_space(&mut menu_rx), Some(right));
}

#[test]
fn pointer_over_empty_display_activates_context_and_returning_resyncs_menu_bar_display() {
    let (mut reactor, left, right) = display_focus_context();
    reactor.add_test_app(1);
    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    let window = WindowId::new(1, 1);
    let wsid = WindowServerId::new(101);
    let frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(400., 300.));
    reactor.add_test_window(window, wsid, Some(left), frame);
    let workspace = reactor.test_workspace(left, 0);
    assert!(reactor.assign_test_window_to_workspace(left, window, workspace));
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(left, window));
    reactor.handle_event(Event::WindowServerFocusChanged(window, left, None));

    let (menu_tx, mut menu_rx) = actor::channel();
    reactor.menu_tx = Some(menu_tx);
    reactor.maybe_send_menu_update();
    assert_eq!(latest_menu_active_space(&mut menu_rx), Some(left));

    let (tx, mut broadcasts) = actor::channel();
    reactor.channels.event_broadcaster = tx;

    // Menu open blocks pointer-driven empty display activation.
    reactor.handle_event(Event::MenuOpened(1));
    reactor.handle_loop_event(Event::MouseMovedToEmptyDisplay(CGPoint::new(1500., 500.)));
    assert_eq!(reactor.raw_command_space(), Some(left));
    reactor.handle_event(Event::MenuClosed(1));

    // Moving onto the empty display activates it and updates the menu bar.
    reactor.handle_loop_event(Event::MouseMovedToEmptyDisplay(CGPoint::new(1500., 500.)));
    assert_eq!(reactor.raw_command_space(), Some(right));
    assert_eq!(reactor.space_state.menu_bar_space, Some(right));
    assert_eq!(latest_menu_active_space(&mut menu_rx), Some(right));
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| {
        assert_eq!(display.borrow().as_deref(), Some("test-display-1"));
    });

    // Hovering over a gap on the non-empty display does not switch away from the empty display.
    reactor.handle_loop_event(Event::MouseMovedToEmptyDisplay(CGPoint::new(10., 10.)));
    assert_eq!(reactor.raw_command_space(), Some(right));

    // Moving back onto the already-focused window on the left display resyncs both command and menu bar displays.
    reactor.handle_loop_event(Event::MouseMoved(wsid));
    assert_eq!(reactor.raw_command_space(), Some(left));
    assert_eq!(reactor.space_state.menu_bar_space, Some(left));
    assert_eq!(latest_menu_active_space(&mut menu_rx), Some(left));
    crate::sys::screen::TEST_ACTIVE_DISPLAY.with(|display| {
        assert_eq!(display.borrow().as_deref(), Some("test-display-0"));
    });
    let focused_spaces: Vec<_> = std::iter::from_fn(|| broadcasts.try_recv().ok())
        .filter_map(|(_, event)| match event {
            BroadcastEvent::WorkspaceChanged { space_id, .. } => Some(space_id),
            _ => None,
        })
        .collect();
    assert_eq!(focused_spaces, [right.get(), left.get()]);
}

#[test]
fn passive_command_space_change_does_not_override_clicked_window_focus() {
    let (mut apps, mut reactor) = test_context();
    let (focus_tx, mut focus_rx) = actor::channel();
    reactor.focus_plans = Some(focus_tx);

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space),
        Some(right_space),
    ]));

    let mut windows = make_windows(2);
    windows[1].frame.origin = CGPoint::new(1100., 100.);
    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    reactor.handle_events(apps.make_app_with_opts(
        1,
        windows,
        Some(WindowId::new(1, 1)),
        true,
        true,
    ));
    apps.simulate_until_quiet(&mut reactor);

    let old_focus = WindowId::new(1, 1);
    let destination_focus = WindowId::new(1, 2);
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(right_space, destination_focus));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(left_space, old_focus));
    while focus_rx.try_recv().is_ok() {}

    reactor.handle_event(space_state_event_with(
        vec![left, right],
        vec![Some(left_space), Some(right_space)],
        |state| {
            state.menu_bar_space = Some(right_space);
            state.command_space = Some(right_space);
        },
    ));

    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(old_focus),
        "a passive display snapshot must leave focus ownership to the AX click event"
    );
    assert!(
        focus_rx.try_recv().is_err(),
        "a passive active-display change must not raise the workspace's stale selection"
    );

    reactor.handle_event(Event::ApplicationMainWindowChanged(
        1,
        Some(destination_focus),
        Quiet::No,
    ));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(destination_focus),
        "the subsequent AX focus event should select the window that activated the display"
    );
}

#[test]
fn discovery_does_not_replay_another_apps_global_main_window() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));

    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    reactor.handle_events(apps.make_app_with_opts(
        1,
        make_windows(1),
        Some(WindowId::new(1, 1)),
        true,
        true,
    ));
    reactor.handle_events(apps.make_app_with_opts(2, make_windows(1), None, false, true));
    apps.simulate_until_quiet(&mut reactor);

    let app_two_window = WindowId::new(2, 1);
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, app_two_window));
    let info = reactor
        .windows
        .window(app_two_window)
        .expect("app two window should be tracked")
        .info
        .clone();

    reactor.discover_test_windows(2, vec![(app_two_window, info)], vec![app_two_window]);

    assert_eq!(reactor.main_window(), Some(WindowId::new(1, 1)));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(app_two_window),
        "app-scoped discovery must not replay another app's global main window"
    );
}

#[test]
fn discovery_with_new_window_does_not_replay_old_focus() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let old = WindowId::new(1, 1);
    let current = WindowId::new(2, 1);
    let new = WindowId::new(1, 2);
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.handle_events(apps.make_app(1, make_windows(1)));
    reactor.handle_events(apps.make_app(2, make_windows(1)));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, current));

    reactor.discover_test_windows(
        1,
        vec![(new, make_window_info(screen, None, "New window", None))],
        vec![old, new],
    );
    assert_ne!(reactor.layout_manager.layout_engine.focused_window(), Some(old));

    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, current));
    reactor.discover_test_windows(1, vec![], vec![old, new]);
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(old));

    let newest = WindowId::new(1, 3);
    let newest_wsid = WindowServerId::new(10_003);
    reactor.windows.track_window_server_info(WindowServerInfo {
        id: newest_wsid,
        pid: 1,
        layer: 0,
        frame: screen,
        min_frame: CGSize::ZERO,
        max_frame: CGSize::ZERO,
        attributes: Default::default(),
    });
    reactor.mark_test_window_visible_in_space(newest_wsid, space);
    reactor.handle_event(Event::ApplicationMainWindowChanged(1, Some(newest), Quiet::No));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, current));
    reactor.discover_test_windows(
        1,
        vec![(
            newest,
            make_window_info(screen, Some(newest_wsid), "Newest window", None),
        )],
        vec![old, new, newest],
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(newest)
    );
}

#[test]
fn forwarded_space_state_updates_fullscreen_spaces() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());

    reactor.handle_event(space_state_event_with(
        vec![screen],
        vec![Some(user_space)],
        |state| {
            state.fullscreen_spaces.insert(fullscreen_space);
        },
    ));

    assert!(reactor.space_state.fullscreen_spaces.contains(&fullscreen_space));
}

#[test]
fn queries_prefer_authoritative_active_space_over_stale_command_space() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space1)]));
    reactor.handle_test_workspace_command(space1, &LayoutCommand::SwitchToWorkspace(0));
    reactor.handle_test_workspace_command(space2, &LayoutCommand::SwitchToWorkspace(1));

    reactor.handle_event(space_state_event_with(
        vec![screen],
        vec![Some(space2)],
        |state| state.command_space = Some(space1),
    ));

    assert_eq!(
        reactor.query_active_workspace(None),
        reactor.layout_manager.layout_engine.workspaces().active_workspace(space2),
        "default queries must follow authoritative active space state, not stale command_space"
    );
}

#[test]
fn menu_bar_update_groups_visible_displays_and_keeps_command_topology_scoped() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    reactor.handle_event(space_state_event(vec![right, left, left], vec![
        Some(space2),
        Some(space1),
        None,
    ]));
    reactor.handle_test_workspace_command(space1, &LayoutCommand::SwitchToWorkspace(0));
    reactor.handle_test_workspace_command(space2, &LayoutCommand::SwitchToWorkspace(1));
    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_tx = Some(tx);

    for context in [space1, space2] {
        reactor.space_state.menu_bar_space = Some(context);
        reactor.maybe_send_menu_update();
        let (_, menu_bar::Event::Update(update)) = rx.try_recv().unwrap() else {
            panic!("expected menu update")
        };
        assert_eq!(
            update.displays.iter().map(|display| display.space).collect::<Vec<_>>(),
            [space1, space2]
        );
        assert_eq!(
            update.displays[0].workspaces.iter().position(|ws| ws.is_active),
            Some(0)
        );
        assert_eq!(
            update.displays[1].workspaces.iter().position(|ws| ws.is_active),
            Some(1)
        );
        let expected = reactor.query_workspaces(Some(context));
        assert_eq!(
            update
                .context_workspaces()
                .iter()
                .map(|ws| (&ws.id, ws.index))
                .collect::<Vec<_>>(),
            expected.iter().map(|ws| (&ws.id, ws.index)).collect::<Vec<_>>()
        );
    }
    reactor.space_state.screens.retain(|screen| screen.space == Some(space1));
    reactor.maybe_send_menu_update();
    let (_, menu_bar::Event::Update(update)) = rx.try_recv().unwrap() else {
        panic!("expected menu update")
    };
    assert_eq!(update.displays.len(), 1);
    assert!(update.displays[0].is_active_context);
    reactor.space_state.screens.clear();
    reactor.maybe_send_menu_update();
    let (_, menu_bar::Event::Update(update)) = rx.try_recv().unwrap() else {
        panic!("expected menu update")
    };
    assert!(update.displays.is_empty());
}

#[test]
fn menu_bar_space_prefers_active_menu_bar_display_space() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    assert_eq!(reactor.default_query_space(), Some(space1));
    assert_eq!(
        reactor.resolve_menu_bar_space_with_preferred(Some(space2)),
        Some(space2),
        "menubar updates should follow the display currently hosting the menu bar"
    );
}

#[test]
fn menu_bar_space_falls_back_when_preferred_space_is_not_visible() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let visible_space = SpaceId::new(1);
    let hidden_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(visible_space)]));

    assert_eq!(
        reactor.resolve_menu_bar_space_with_preferred(Some(hidden_space)),
        Some(visible_space),
        "menubar updates should fall back to the normal active context if the preferred menubar space is unavailable"
    );
}

#[test]
fn workspace_queries_are_isolated_per_macos_space() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    reactor.handle_test_workspace_command(space1, &LayoutCommand::SwitchToWorkspace(0));
    reactor.handle_test_workspace_command(space2, &LayoutCommand::SwitchToWorkspace(1));

    let space1_workspaces = reactor.query_workspaces(Some(space1));
    let space2_workspaces = reactor.query_workspaces(Some(space2));

    assert_eq!(space1_workspaces.iter().filter(|ws| ws.is_active).count(), 1);
    assert_eq!(space2_workspaces.iter().filter(|ws| ws.is_active).count(), 1);
    assert_ne!(
        space1_workspaces.iter().position(|ws| ws.is_active),
        space2_workspaces.iter().position(|ws| ws.is_active),
        "each macOS space must retain its own active virtual workspace state",
    );

    reactor.handle_event(space_state_event(vec![left], vec![Some(space2)]));

    let default_workspaces = reactor.query_workspaces(None);
    assert_eq!(
        default_workspaces.iter().position(|ws| ws.is_active),
        space2_workspaces.iter().position(|ws| ws.is_active),
        "default workspace queries must reflect the currently active macOS space",
    );
}

#[test]
fn best_space_prefers_authoritative_window_server_space_over_geometry() {
    let mut reactor = test_reactor();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(11);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space2)]));
    reactor.insert_test_window(wid, wsid, Some(space1), frame, true);

    // The synthetic ID can collide with a real desktop window in unsandboxed tests.
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space1.get()]));
    let resolved = reactor.best_space_for_window_id(wid);
    crate::sys::window_server::set_window_spaces_override(wsid, None);
    assert_eq!(resolved, Some(space1));
}

#[test]
fn user_space_window_server_events_preserve_hidden_window_state() {
    let mut reactor = test_reactor();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(21);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space1)]));
    reactor.insert_test_window(wid, wsid, Some(space1), frame, true);

    // Keep this synthetic ID independent of the desktop's real WindowServer ID 21.
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space1.get()]));
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(true));
    window_server_destroyed(&mut reactor, wsid, space1, SpaceEventKind::User);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);
    crate::sys::window_server::set_window_spaces_override(wsid, None);

    assert!(reactor.windows.contains_window(wid));
    assert_eq!(reactor.windows.window_server_space(wsid), Some(space1));
    assert!(!reactor.windows.is_window_visible(wsid));
}

#[test]
fn user_space_window_server_destroyed_removes_window_when_window_server_is_gone() {
    let mut reactor = test_reactor();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(22);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space1)]));
    reactor.insert_test_window(wid, wsid, Some(space1), frame, true);
    reactor.windows.mark_window_visible(wsid);

    // Supply the absent window's native observations explicitly: synthetic ID 22
    // can belong to a real desktop window with a different space or suitability.
    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_native_departure(
            changes,
            wsid,
            space1,
            SpaceEventKind::User,
            topology_workflow::WindowServerDestroyedObservations {
                resolved_space: None,

                ordered_in: Some(false),
                suitable: Some(false),
            },
        )
    });

    assert!(!reactor.windows.contains_window(wid));
    assert_eq!(reactor.windows.tracked_window_id(wsid), None);
    assert_eq!(reactor.assigned_space_for_window_id(wid), None);
}

/// Builds a reactor with `space1` active on a screen and a single tiled window
/// (`wid`/`wsid`) assigned to `space1`. `space2` exists with workspaces so it can
/// be a reassignment target. Returns the pieces the `appeared` tests need.
fn reactor_with_window_on_space1() -> (Reactor, WindowId, WindowServerId, SpaceId, SpaceId, CGRect)
{
    let mut reactor = test_reactor();
    let pid = 1;
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(101);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space1)]));

    reactor.add_test_app(pid);

    let space1_workspace = reactor.test_workspace(space1, 0);
    let _ = reactor.test_workspace_ids(space2);

    reactor.add_test_window(wid, wsid, Some(space1), frame);

    assert!(reactor.assign_test_window_to_workspace(space1, wid, space1_workspace));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));

    (reactor, wid, wsid, space1, space2, frame)
}

fn reactor_with_window_moved_to_space2()
-> (Reactor, WindowId, WindowServerId, SpaceId, SpaceId, CGRect) {
    let mut reactor = test_reactor();
    let pid = 1;
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let screen2 = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let moved_frame = CGRect::new(CGPoint::new(1600., 100.), CGSize::new(800., 600.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(111);

    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(space1),
        Some(space2),
    ]));

    reactor.add_test_app(pid);

    let space1_workspace = reactor.test_workspace(space1, 0);
    let space2_workspace = reactor.test_workspace(space2, 0);

    reactor.add_test_window(wid, wsid, Some(space2), moved_frame);

    assert!(reactor.assign_test_window_to_workspace(space1, wid, space1_workspace));
    assert!(reactor.assign_test_window_to_workspace(space2, wid, space2_workspace));
    let txid = reactor.window_tx_store.begin(wsid, None);
    reactor.window_tx_store.insert(wsid, txid, moved_frame);
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));

    (reactor, wid, wsid, space1, space2, moved_frame)
}

fn reactor_with_window_on_space1_two_displays() -> (
    Reactor,
    WindowId,
    WindowServerId,
    SpaceId,
    SpaceId,
    CGRect,
    CGRect,
) {
    let mut reactor = test_reactor();
    let pid = 1;
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let screen2 = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let initial_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(121);

    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(space1),
        Some(space2),
    ]));

    reactor.add_test_app(pid);

    let space1_workspace = reactor.test_workspace(space1, 0);
    let _ = reactor.test_workspace_ids(space2);

    reactor.add_test_window(wid, wsid, Some(space1), initial_frame);

    assert!(reactor.assign_test_window_to_workspace(space1, wid, space1_workspace));

    (reactor, wid, wsid, space1, space2, initial_frame, screen2)
}

#[test]
fn floating_options_center_and_resize_window_on_single_display() {
    let (mut reactor, wid, _, space, _, _) = reactor_with_window_on_space1();
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, wid));
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloatingWithOptions(
        rift_protocol::ToggleWindowFloatingOptions {
            center: true,
            size: Some(rift_protocol::FloatingWindowSize::Dimensions { w: 640., h: 480. }),
        },
    ));

    assert_eq!(
        reactor.windows.window(wid).unwrap().frame_monotonic,
        CGRect::new(CGPoint::new(400., 210.), CGSize::new(640., 480.)),
    );
}

fn reactor_with_floating_window() -> (Reactor, WindowId, SpaceId, CGRect, CGRect) {
    let (mut reactor, wid, _wsid, space1, _space2, screen) = reactor_with_window_on_space1();
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space1, wid));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space1, wid));
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    assert!(reactor.layout_manager.layout_engine.is_window_floating(wid));

    let workspace = reactor
        .layout_manager
        .layout_engine
        .workspaces()
        .active_workspace(space1)
        .expect("workspace");
    let floating_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(400., 300.));
    if let Some(w) = reactor.windows.window_mut(wid) {
        w.frame_monotonic = floating_frame;
    }
    reactor
        .layout_manager
        .layout_engine
        .store_floating_position(workspace, wid, floating_frame);

    (reactor, wid, space1, screen, floating_frame)
}

fn window_server_appeared(
    reactor: &mut Reactor,
    wsid: WindowServerId,
    space: SpaceId,
    kind: SpaceEventKind,
) {
    reactor.handle_event(Event::WindowServerAppeared(wsid, space, kind));
}

fn window_server_destroyed(
    reactor: &mut Reactor,
    wsid: WindowServerId,
    space: SpaceId,
    kind: SpaceEventKind,
) {
    reactor.handle_event(Event::WindowServerDestroyed(wsid, space, kind));
}

#[test]
fn appeared_waits_for_snapshot_before_reassigning_window_without_pending_rift_move() {
    let (mut reactor, wid, wsid, space1, space2, _frame) = reactor_with_window_on_space1();

    let (spaces_tx, mut spaces_rx) = actor::channel();
    let (wm_tx, _wm_rx) = actor::channel();
    reactor.handle_event(Event::RegisterSenders {
        wm: wm_tx,
        spaces: spaces_tx,
        topology_guard: Default::default(),
    });
    // Native presence requests a snapshot; only that snapshot commits ownership.
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));

    window_server_appeared(&mut reactor, wsid, space2, SpaceEventKind::User);
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    assert!(matches!(
        spaces_rx.try_recv().unwrap().1,
        crate::actor::spaces::Event::ReconcileWindowSpaces
    ));
    reactor.handle_event(space_state_event_with(
        vec![_frame],
        vec![Some(space2)],
        |snapshot| {
            snapshot.membership_complete = true;
            snapshot.active_window_spaces.insert(wsid, space2);
        },
    ));

    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "window without an in-flight Rift move must follow a genuine external space change"
    );
}

#[test]
fn geometry_cross_display_frame_change_waits_for_authoritative_membership() {
    let (mut reactor, wid, wsid, space1, space2, _initial_frame, screen2) =
        reactor_with_window_on_space1_two_displays();
    let moved_frame = CGRect::new(
        CGPoint::new(screen2.origin.x + 100., 100.),
        CGSize::new(800., 600.),
    );

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        moved_frame,
        None,
        Requested(false),
        Some(MouseState::Up),
    ));

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.insert(wsid, space2);
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "geometry-only cross-display move should update workspace ownership"
    );
    assert_eq!(
        reactor.windows.window_server_space(wsid),
        Some(space2),
        "geometry-only cross-display move should update authoritative server space"
    );
}

#[test]
fn failed_frame_write_retries_full_geometry_on_next_arrange() {
    use crate::actor::app::FrameMode;

    for animate in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let wid = WindowId::new(1, 1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, wid.pid, make_windows(1));
        let target = CGRect::new(CGPoint::new(20., 20.), CGSize::new(620., 500.));
        let layout = [(wid, target)];
        assert!({
            let bounds = super::animation::scrolling_bounds(&reactor, space);
            super::animation::AnimationManager::apply_layout(
                &mut reactor,
                space,
                &layout,
                Presentation::Instant,
                None,
                bounds,
            )
        });
        let wsid = reactor.test_window_server_id(wid);
        let txid = reactor.window_tx_store.get(&wsid).unwrap().txid;
        apps.requests();

        reactor.handle_event(Event::WindowFrameWriteFailed(wid, txid));
        assert!(
            apps.requests().is_empty(),
            "failure must not immediately schedule another AX write"
        );

        let arrange = |reactor: &mut Reactor| {
            if animate {
                {
                    let bounds = super::animation::scrolling_bounds(reactor, space);
                    super::animation::AnimationManager::apply_layout(
                        reactor,
                        space,
                        &layout,
                        Presentation::Animated,
                        None,
                        bounds,
                    )
                }
            } else {
                {
                    let bounds = super::animation::scrolling_bounds(reactor, space);
                    super::animation::AnimationManager::apply_layout(
                        reactor,
                        space,
                        &layout,
                        Presentation::WorkspaceSwitch,
                        None,
                        bounds,
                    )
                }
            }
        };
        assert!(arrange(&mut reactor));
        assert!(apps.requests().iter().any(|request| matches!(
            request,
            Request::SetWindowFrames(frames, retry, FrameMode::Full, ..)
                if frames == &layout && *retry != txid
        )));
        reactor.handle_event(Event::WindowFrameWriteFailed(wid, txid));
        assert!(
            !arrange(&mut reactor),
            "a stale failure must not invalidate the replacement"
        );
    }
}

#[test]
fn accepted_frame_settles_the_write_without_retrying_an_adjusted_size() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, wid.pid, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    let arrange = |reactor: &mut Reactor, target| {
        let bounds = super::animation::scrolling_bounds(reactor, space);
        super::animation::AnimationManager::apply_layout(
            reactor,
            space,
            &[(wid, target)],
            Presentation::Instant,
            None,
            bounds,
        )
    };
    let target = CGRect::new(CGPoint::new(20., 20.), CGSize::new(620., 500.));
    let accepted = CGRect::new(target.origin, CGSize::new(700., 500.));
    assert!(arrange(&mut reactor, target));
    let txid = reactor.window_tx_store.get(&wsid).unwrap().txid;
    apps.requests();

    let readback = |frame, txid| {
        Event::WindowFrameChanged(wid, frame, Some(txid), Requested(true), Some(MouseState::Up))
    };
    reactor.handle_event(readback(accepted, txid));
    assert_eq!(reactor.windows.window(wid).unwrap().frame_monotonic, accepted);
    assert_eq!(
        reactor.window_tx_store.get(&wsid).and_then(|record| record.target()),
        None
    );
    let mut new_target = target;
    new_target.origin.x += 100.;
    assert!(!arrange(&mut reactor, target));
    assert!(apps.requests().is_empty());
    assert!(arrange(&mut reactor, new_target));
    let newer = reactor.window_tx_store.get(&wsid).unwrap().txid;
    reactor.handle_event(readback(accepted, txid));
    assert_eq!(
        reactor.window_tx_store.get(&wsid).and_then(|record| record.target()),
        Some(new_target)
    );
    reactor.handle_event(readback(new_target, newer));
    assert_eq!(reactor.windows.window(wid).unwrap().frame_monotonic, new_target);
    assert_eq!(
        reactor.window_tx_store.get(&wsid).and_then(|record| record.target()),
        None
    );
}

#[test]
fn genuine_external_frame_changes_invalidate_layout() {
    let (mut reactor, wid, _wsid, _space1, _space2, frame) = reactor_with_window_on_space1();
    let moved_frame = CGRect::new(
        CGPoint::new(frame.origin.x + 40.0, frame.origin.y + 25.0),
        frame.size,
    );

    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        moved_frame,
        None,
        Requested(false),
        Some(MouseState::Up),
    ));
    assert_eq!(reactor.layout_calculations.len() - before, 1);
}

#[test]
fn native_transfer_precedes_ordinary_frames_in_either_display_order() {
    let frames = [
        CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.)),
        CGRect::new(CGPoint::new(1000., -800.), CGSize::new(1900., 800.)),
        CGRect::new(CGPoint::new(2900., 0.), CGSize::new(800., 900.)),
    ];
    let spaces = [1, 2, 3].map(SpaceId::new);
    let moved = WindowId::new(1, 1);
    // Keep the vertically offset destination from the direct-tile regression.
    let expected = [
        (moved, frames[1]),
        (WindowId::new(1, 2), frames[0]),
        (WindowId::new(1, 3), frames[2]),
    ];
    for (count, reverse, force) in [
        (2, false, false),
        (2, false, true),
        (2, true, true),
        (3, false, true),
        (3, true, true),
    ] {
        let (mut apps, mut reactor) = test_context();
        reactor.handle_event(space_state_event(
            frames[..count].to_vec(),
            spaces[..count].iter().copied().map(Some).collect(),
        ));
        let mut windows = make_windows(count);
        if let Some(third) = windows.get_mut(2) {
            third.frame.origin = frames[2].origin;
        }
        apps.make_app_and_settle(&mut reactor, 1, windows);
        if reverse {
            reactor.space_state.screens.reverse();
        }
        reactor.layout_calculations.clear();
        let event = Event::Command(Command::Reactor(ReactorCommand::MoveWindowToDisplay {
            selector: DisplaySelector::Index(1),
            window_id: Some(moved.idx.get()),
        }));
        if force {
            reactor.commit_test(|reactor, changes| {
                reactor.dispatch(event, changes).unwrap();
                for &space in &spaces[1..count] {
                    changes.arrange(Some(space), Presentation::Force);
                }
            });
        } else {
            reactor.handle_event(event);
        }

        reactor.layout_calculations.sort_unstable();
        assert_eq!(reactor.layout_calculations, spaces[..count]);
        let mut writes = frame_writes(&mut apps);
        assert_eq!(writes.first(), Some(&expected[0]));
        writes[1..].sort_unstable_by_key(|&(window, _)| window);
        assert_eq!(writes, expected[..count]);
    }
}

#[test]
fn scrolling_display_transfer_ignores_intermediate_native_width() {
    let (mut apps, mut reactor, a, b) = two_displays(Default::default());
    let window = WindowId::new(1, 1);
    let mut config = reactor.config.clone();
    config.settings.layout.scrolling.column_width_ratio = 0.5;
    config.settings.layout.scrolling.preserve_window_sizes = false;
    reactor
        .layout_manager
        .layout_engine
        .set_layout_settings(&config.settings.layout);
    reactor.config = config;
    for space in [b, a] {
        reactor.space_state.command_space = Some(space);
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode: LayoutMode::Scrolling,
        });
    }
    apps.simulate_until_quiet(&mut reactor);
    let original_width = apps.windows[&window].frame.size.width;

    for index in [1, 0] {
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWindowToDisplay {
                selector: DisplaySelector::Index(index),
                window_id: Some(1),
            },
        )));
        apps.simulate_until_quiet(&mut reactor);
        let expected = apps.windows[&window].frame;
        // A late AX frame can retain a source/clamped width after landing.
        let intermediate = CGRect::new(
            expected.origin,
            CGSize::new(expected.size.width * 0.8, expected.size.height),
        );
        apps.windows.get_mut(&window).unwrap().frame = intermediate;
        reactor.handle_event(Event::WindowFrameChanged(
            window,
            intermediate,
            None,
            Requested(false),
            Some(MouseState::Up),
        ));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(apps.windows[&window].frame.size.width, expected.size.width);
    }
    assert_eq!(apps.windows[&window].frame.size.width, original_width);
}

#[test]
fn native_frame_changes_only_resize_layout_during_user_drag() {
    for mouse in [MouseState::Up, MouseState::Down] {
        let (mut reactor, wid, _wsid, _space1, _space2, frame) = reactor_with_window_on_space1();
        let resized = CGRect::new(
            frame.origin,
            CGSize::new(frame.size.width + 80.0, frame.size.height + 40.0),
        );

        let before = reactor.layout_calculations.len();
        reactor.handle_event(Event::WindowFrameChanged(
            wid,
            resized,
            None,
            Requested(false),
            Some(mouse),
        ));
        assert_eq!(reactor.is_in_drag(), mouse == MouseState::Down);
        assert_eq!(
            reactor.layout_calculations.len() - before,
            usize::from(mouse == MouseState::Up)
        );
    }
}

fn begin_test_modifier_resize(
    reactor: &mut Reactor,
    window: WindowId,
    anchor: CGPoint,
    min: CGSize,
) {
    use crate::actor::drag::{DragSource, MouseButton};

    let frame = reactor.windows.window(window).unwrap().frame_monotonic;
    let space = reactor.assigned_space_for_window_id(window);
    reactor.take_drag_authority(window, frame);
    reactor.drag_manager.actor.begin_modifier(
        DragSource {
            window,
            origin_frame: frame,
            last_frame: frame,
            origin_space: space,
            current_space: space,
            tiled: !reactor.layout_manager.layout_engine.is_window_floating(window),
        },
        MouseButton::Right,
        anchor,
        ModifierDrag::Resize {
            min,
            max: CGSize::ZERO,
            screen_midpoint: None,
        },
    );
}

#[test]
fn modifier_resize_moves_the_grabbed_edges_and_commits_the_split_on_release() {
    use crate::actor::drag::{DragMotion, MouseButton};

    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let windows = [WindowId::new(1, 1), WindowId::new(1, 2)];
    let [left, right] =
        if apps.windows[&windows[0]].frame.origin.x < apps.windows[&windows[1]].frame.origin.x {
            windows
        } else {
            [windows[1], windows[0]]
        };
    let original_left = apps.windows[&left].frame;
    let original_right = apps.windows[&right].frame;
    let anchor = CGPoint::new(original_right.origin.x + 30., original_right.origin.y + 30.);
    begin_test_modifier_resize(
        &mut reactor,
        right,
        anchor,
        CGSize::new(original_right.size.width - 60., 0.),
    );
    reactor.handle_event(Event::DragMotion(DragMotion {
        point: CGPoint::new(anchor.x + 90., anchor.y + 40.),
    }));
    apps.simulate_events();
    assert_eq!(apps.windows[&left].frame, original_left);
    let live = apps.windows[&right].frame;
    assert_eq!(
        live,
        CGRect::new(
            CGPoint::new(original_right.origin.x + 60., original_right.origin.y + 40.),
            CGSize::new(original_right.size.width - 60., original_right.size.height - 40.),
        )
    );

    let (sender, receiver) = animation::AnimationSender::channel();
    reactor.animation_tx = Some(sender);
    reactor.config.settings.animate = true;
    reactor.config.settings.animation_duration = 2.;
    reactor.handle_event(Event::MouseUp(MouseButton::Left));
    assert!(reactor.is_in_drag());
    reactor.handle_event(Event::MouseUp(MouseButton::Right));
    let mut presenter = animation::AnimationManager::new();
    for command in receiver.commands.try_iter() {
        presenter.handle_message(command);
    }
    let now = Instant::now();
    for i in 1..=20 {
        presenter.tick_at(now + Duration::from_millis(i * 25));
    }
    apps.simulate_until_quiet(&mut reactor);
    let animating_y = apps.windows[&right].frame.origin.y;
    assert!(original_right.origin.y < animating_y && animating_y < live.origin.y);

    for i in 21..=120 {
        presenter.tick_at(now + Duration::from_millis(i * 25));
    }
    apps.simulate_until_quiet(&mut reactor);
    assert!(!reactor.is_in_drag());
    assert!(apps.windows[&left].frame.size.width > original_left.size.width);
    let tiled = apps.windows[&right].frame;
    assert!(tiled.size.width < original_right.size.width);
    assert_eq!(tiled.origin.y, original_right.origin.y);
    assert_eq!(tiled.size.height, original_right.size.height);
}

#[test]
fn modifier_resize_reconciles_a_tiled_frame_even_when_the_live_frame_matches() {
    use crate::actor::drag::{DragMotion, MouseButton};

    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let window = [WindowId::new(1, 1), WindowId::new(1, 2)]
        .into_iter()
        .max_by(|a, b| apps.windows[a].frame.origin.x.total_cmp(&apps.windows[b].frame.origin.x))
        .unwrap();
    let original = apps.windows[&window].frame;
    let anchor = CGPoint::new(original.origin.x + 30., original.origin.y + 30.);
    begin_test_modifier_resize(&mut reactor, window, anchor, CGSize::ZERO);
    reactor.handle_event(Event::DragMotion(DragMotion {
        point: CGPoint::new(anchor.x + 60., anchor.y),
    }));
    // Interactive writes change the window without an AX readback during the drag.
    apps.simulate_events();
    let live = apps.windows[&window].frame;
    assert_eq!(live.origin.x, original.origin.x + 60.);

    reactor.handle_event(Event::MouseUp(MouseButton::Right));
    assert_eq!(reactor.windows.window(window).unwrap().frame_monotonic, live);
    assert!(frame_writes(&mut apps).contains(&(window, live)));

    let before = reactor.layout_calculations.len();
    begin_test_modifier_resize(&mut reactor, window, live.mid(), CGSize::ZERO);
    reactor.handle_event(Event::MouseUp(MouseButton::Right));
    assert_eq!(reactor.layout_calculations.len(), before);
}

#[test]
fn modifier_resize_reconciles_fractional_floating_frames_once() {
    use crate::actor::drag::{DragMotion, MouseButton};

    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let window = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Floating,
    });
    apps.simulate_until_quiet(&mut reactor);
    let original = apps.windows[&window].frame;
    let anchor = CGPoint::new(original.max().x - 10., original.max().y - 10.);
    begin_test_modifier_resize(&mut reactor, window, anchor, CGSize::ZERO);
    reactor.handle_event(Event::DragMotion(DragMotion {
        point: CGPoint::new(anchor.x + 60.25, anchor.y + 40.75),
    }));
    apps.simulate_events();

    reactor.handle_event(Event::MouseUp(MouseButton::Right));
    let expected = CGRect::new(
        original.origin,
        CGSize::new(original.size.width + 60., original.size.height + 41.),
    );
    assert_eq!(frame_writes(&mut apps), [(window, expected)]);
}

#[test]
fn untracked_tiled_motion_reconciles_before_mouse_release() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let wid = WindowId::new(1, 1);
    let expected = apps.windows[&wid].frame;

    for mouse_state in [MouseState::Up, MouseState::Down] {
        for frame in [
            CGRect::new(
                CGPoint::new(expected.origin.x + 40., expected.origin.y),
                expected.size,
            ),
            CGRect::new(
                expected.origin,
                CGSize::new(expected.size.width + 40., expected.size.height),
            ),
        ] {
            apps.windows.get_mut(&wid).unwrap().frame = frame;
            let (tx, _rx) = actor::channel();
            reactor.channels.events_tx = Some(tx);
            window_server::set_cursor_location_override(Some(CGPoint::new(-1000., -1000.)));
            reactor.handle_event(Event::WindowFrameChanged(
                wid,
                frame,
                None,
                Requested(false),
                Some(mouse_state),
            ));
            window_server::set_cursor_location_override(None);
            reactor.channels.events_tx = None;
            assert!(!reactor.is_in_drag());
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(apps.windows[&wid].frame, expected);

            let before = reactor.layout_calculations.len();
            reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
            assert_eq!(reactor.layout_calculations.len(), before);
        }
    }
}

#[test]
fn crossing_native_spaces_reconciles_membership_with_one_arrange_pass() {
    let (mut reactor, wid, wsid, space1, space2, frame, screen2) =
        reactor_with_window_on_space1_two_displays();
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space1, wid));
    let moved = CGRect::new(
        CGPoint::new(screen2.origin.x + 100.0, frame.origin.y),
        frame.size,
    );

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        moved,
        None,
        Requested(false),
        Some(MouseState::Up),
    ));

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.insert(wsid, space2);
    let before = reactor.layout_calculations.len();
    window_server::set_window_spaces_override(wsid, Some(vec![space2.get()]));
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    window_server::set_window_spaces_override(wsid, None);
    assert_eq!(&reactor.layout_calculations[before..], &[space1, space2]);
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(reactor.windows.window_server_space(wsid), Some(space2));
}

#[test]
fn unmanageable_window_crossing_spaces_is_not_reinserted_into_layout() {
    let mut reactor = test_reactor();
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.));
    let screen2 = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 800.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(101);
    let initial_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(500., 400.));
    let moved_frame = CGRect::new(CGPoint::new(1100., 100.), CGSize::new(500., 400.));

    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(space1),
        Some(space2),
    ]));
    reactor.add_test_window_with_manageability(wid, wsid, Some(space1), initial_frame, false);

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        moved_frame,
        None,
        Requested(false),
        Some(crate::sys::event::MouseState::Up),
    ));

    assert_eq!(reactor.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), None);
    assert!(!has_window_in_layout(&mut reactor, space2, screen2, wid));
}

#[test]
fn restoring_minimized_window_retiles_survivor_without_focus_change() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let frame = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![frame], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(2));
    let restored = WindowId::new(2, 1);
    let survivor = WindowId::new(2, 2);
    let original = apps.windows[&survivor].frame;
    reactor.handle_event(Event::WindowMinimized(restored));
    // Apply only frame writes: the simulated app inventory has no minimized state.
    let requests = apps.requests();
    let writes = requests
        .into_iter()
        .filter(|request| matches!(request, Request::SetWindowFrames(..)))
        .collect();
    let events = apps.simulate_events_for_requests(writes);
    reactor.handle_events(events);
    let expanded = apps.windows[&survivor].frame;
    assert!(expanded.size.width > original.size.width);
    apps.requests();

    // The log shows inventory can reconcile restoration before the AX notification.
    let mut info = reactor.windows.window(restored).unwrap().info.clone();
    info.is_minimized = false;
    reactor.discover_test_windows(restored.pid, vec![(restored, info)], vec![restored, survivor]);
    let requests = apps.requests();
    assert!(requests.iter().any(|request| matches!(request,
        Request::SetWindowFrames(frames, ..)
            if frames.iter().any(|(wid, frame)| *wid == survivor && frame.size.width < expanded.size.width)
    )), "restoration must write the survivor's tiled frame without a focus event");
}

#[test]
fn opt_in_moves_restored_windows_to_the_active_workspace() {
    let settings = toml::from_str("restore_windows_to_active_workspace = true").unwrap();
    for (from_inventory, across_displays) in [(false, false), (true, false), (false, true)] {
        let mut reactor = test_reactor_with_workspace_settings(&settings);
        let mut apps = Apps::new();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let (target, target_frame) = if across_displays {
            let other = SpaceId::new(2);
            let right = CGRect::new(CGPoint::new(screen.size.width, 0.), screen.size);
            reactor.handle_event(space_state_event(vec![screen, right], vec![
                Some(space),
                Some(other),
            ]));
            (other, right)
        } else {
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
            (space, screen)
        };
        apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
        let wid = WindowId::new(1, 1);
        let original = reactor.windows.workspace_for_window(wid);
        let restored = reactor.windows.window(wid).unwrap().info.clone();
        reactor.handle_event(Event::WindowMinimized(wid));
        if across_displays {
            reactor.handle_event(Event::ActiveDisplayChanged {
                menu_bar_space: Some(target),
                command_space: Some(target),
            });
        } else {
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
        }
        let active = reactor.layout_manager.layout_engine.workspaces().active_workspace(target);
        assert_ne!(original, active);

        if from_inventory {
            reactor.discover_test_windows(wid.pid, vec![(wid, restored)], vec![wid]);
        } else {
            reactor.handle_event(Event::WindowDeminiaturized(wid));
        }
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(reactor.windows.workspace_for_window(wid), active);
        assert!(has_window_in_layout(&mut reactor, target, target_frame, wid));
        assert!(target_frame.contains(apps.windows[&wid].frame.mid()));

        if from_inventory {
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(2));
            reactor.handle_event(Event::WindowDeminiaturized(wid));
            assert_eq!(reactor.windows.workspace_for_window(wid), active);
        }
    }
}

#[test]
fn deminiaturize_refreshes_stale_snapshot_without_activation() {
    let (mut reactor, wid, _wsid, space, _other, frame) = reactor_with_window_on_space1();
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
    reactor.handle_event(Event::WindowMinimized(wid));
    let mut restored_info = reactor.windows.window(wid).unwrap().info.clone();
    restored_info.is_minimized = false;
    // Some apps expose a nonstandard AX snapshot while minimized.
    reactor.windows.window_mut(wid).unwrap().info.is_standard = false;

    reactor.handle_event(Event::WindowDeminiaturized(wid));
    reactor.commit_test(|reactor, changes| {
        reactor.on_windows_discovered_with_app_info(
            changes,
            wid.pid,
            vec![(wid, restored_info)],
            vec![wid],
            None,
        )
    });
    assert!(has_window_in_layout(&mut reactor, space, frame, wid));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space));
}

#[test]
fn events_that_change_no_managed_layout_do_not_arrange() {
    let (mut reactor, wid, wsid, _space1, _space2, frame) = reactor_with_window_on_space1();
    let at = |dx| {
        CGRect::new(
            CGPoint::new(frame.origin.x + dx, frame.origin.y + 25.0),
            frame.size,
        )
    };
    let moved = |wid, frame, txid, requested| {
        Event::WindowFrameChanged(wid, frame, txid, Requested(requested), Some(MouseState::Up))
    };
    let txid = reactor.window_tx_store.begin(wsid, None);
    reactor.window_tx_store.insert(wsid, txid, at(40.0));
    // Acknowledged, unchanged, and explicitly requested frames.
    for event in [
        moved(wid, at(40.0), Some(txid), true),
        moved(wid, at(40.0), None, false),
        moved(wid, at(50.0), None, true),
    ] {
        let before = reactor.layout_calculations.len();
        reactor.handle_event(event);
        assert_eq!(reactor.layout_calculations.len(), before);
    }

    // A stale transaction while a newer target is pending, duplicate minimize
    // edges, and events for unknown windows.
    reactor.window_tx_store.begin(wsid, Some(at(40.0)));
    let unknown = WindowId::new(wid.pid + 100, wid.idx.get());
    for (case, (event, checked)) in [
        (moved(wid, at(60.0), Some(txid), false), true),
        (Event::WindowMinimized(wid), false),
        (Event::WindowMinimized(wid), true),
        (Event::WindowDeminiaturized(wid), false),
        (Event::WindowDeminiaturized(wid), true),
        (Event::WindowMinimized(unknown), true),
        (Event::WindowDeminiaturized(unknown), true),
        (moved(unknown, CGRect::default(), None, false), true),
    ]
    .into_iter()
    .enumerate()
    {
        let before = reactor.layout_calculations.len();
        reactor.handle_event(event);
        assert!(
            !checked || reactor.layout_calculations.len() == before,
            "case {case}"
        );
    }

    // Windows rejected by admission keep lifecycle notifications only.
    let popup = WindowId::new(wid.pid, 2);
    let mut info = make_window(2);
    (info.is_standard, info.is_root) = (false, false);
    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::WindowCreated(popup, info, None, None));
    reactor.handle_event(Event::WindowDestroyed(popup));
    reactor.window_tx_store.clear_target(&wsid);
    reactor.space_state.active_spaces.clear();
    reactor.set_active_spaces_from_snapshot();
    reactor.handle_event(moved(wid, at(70.0), None, false));
    assert_eq!(reactor.layout_calculations.len(), before);
}

#[test]
fn layout_events_defer_arrangement_during_drag_except_removal() {
    for modifier in [false, true] {
        let (mut reactor, wid, _, space, _, frame) = reactor_with_window_on_space1();
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
        let source = crate::actor::drag::DragSource {
            window: wid,
            origin_frame: frame,
            last_frame: frame,
            origin_space: Some(space),
            current_space: Some(space),
            tiled: true,
        };
        if modifier {
            reactor.drag_manager.actor.begin_modifier(
                source,
                crate::actor::drag::MouseButton::Left,
                frame.mid(),
                ModifierDrag::Move(Default::default()),
            );
            reactor.drag_manager.actor.motion(crate::actor::drag::DragMotion {
                point: CGPoint::new(frame.mid().x + 30.0, frame.mid().y),
            });
        } else {
            reactor.drag_manager.actor.begin_native(source, Default::default());
        }
        assert!(reactor.is_in_drag());
        let added = WindowId::new(1, 2);
        reactor.insert_test_window_state(added, frame, None, true);
        let observe = || {
            LayoutEvent::TestWindowsObserved(
                space,
                vec![crate::layout_engine::WindowLayoutInfo {
                    window_id: added,
                    title: None,
                    ax_role: None,
                    ax_subrole: None,
                    is_resizable: true,
                    current_size: frame.size,
                    min_size: None,
                    max_size: None,
                }],
                None,
            )
        };
        let before = reactor.layout_calculations.len();
        reactor.handle_test_layout_event(observe());
        assert_eq!(reactor.layout_calculations.len(), before);
        assert!(reactor.test_active_workspace_windows(space).contains(&added));
        reactor.handle_test_layout_event(LayoutEvent::WindowRemoved(added));
        assert_eq!(reactor.layout_calculations.len(), before + 1);
        reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
        assert!(!reactor.is_in_drag());
        let before = reactor.layout_calculations.len();
        reactor.handle_test_layout_event(observe());
        assert_eq!(reactor.layout_calculations.len(), before + 1);
    }
}

#[test]
fn drag_time_removal_consumes_only_covered_deferred_work() {
    for (removed, force) in [(1, false), (2, false), (1, true)] {
        let (mut apps, mut reactor) = test_context();
        let spaces = [1, 2, 3].map(SpaceId::new);
        let frames =
            [0., 1000., 2000.].map(|x| CGRect::new(CGPoint::new(x, 0.), CGSize::new(1000., 800.)));
        reactor.handle_event(space_state_event(frames.to_vec(), spaces.map(Some).to_vec()));
        let windows = frames
            .into_iter()
            .enumerate()
            .map(|(i, frame)| {
                let mut window = make_window(i + 1);
                window.frame.origin = frame.origin;
                window
            })
            .collect();
        apps.make_app_and_settle(&mut reactor, 1, windows);
        let window = WindowId::new(1, 1);
        reactor.drag_manager.actor.begin_native(
            crate::actor::drag::DragSource {
                window,
                origin_frame: frames[0],
                last_frame: frames[0],
                origin_space: Some(spaces[0]),
                current_space: Some(spaces[0]),
                tiled: true,
            },
            Default::default(),
        );

        let before = reactor.layout_calculations.len();
        let mut window = make_window(4);
        window.frame.origin = frames[1].origin;
        reactor.handle_event(Event::WindowCreated(WindowId::new(1, 4), window, None, None));
        if force {
            let mut changes = Changes::default();
            changes.arrange(Some(spaces[1]), Presentation::Force);
            reactor.finish(changes, None, None);
        }
        assert_eq!(reactor.layout_calculations.len(), before);
        reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, removed as u32 + 1)));
        assert!(reactor.is_in_drag());
        assert_eq!(&reactor.layout_calculations[before..], &[spaces[removed]]);

        reactor.handle_event(Event::DragCancel);
        let expected = if removed == 1 && !force {
            &spaces[..1]
        } else {
            &spaces[..2]
        };
        assert_eq!(&reactor.layout_calculations[before + 1..], expected);
        assert!(!reactor.is_in_drag());
    }
}

#[test]
fn scrolling_boundary_discards_the_original_focus_decision_after_switching() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let incoming = WindowId::new(1, 2);
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        window_id: Some(2),
        workspace: WorkspaceSelector::Index(1),
        follow: false,
    });
    apps.simulate_until_quiet(&mut reactor);
    reactor.config.settings.layout.scrolling.gestures.propagate_to_workspace_swipe = true;
    reactor.config.settings.gestures.skip_empty = false;
    reactor.config.settings.gestures.haptics_enabled = false;
    let (tx, mut raises) = actor::channel();
    reactor.focus_plans = Some(tx);

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_layout_response(
            changes,
            layout::EventResponse {
                boundary_hit: Some(Direction::Right),
                focus_window: Some(incoming),
                ..Default::default()
            },
            None,
        );
    });

    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
    let request = next_raise(&mut raises);
    assert_eq!(request.focus_window.map(|(window, _)| window), Some(incoming));
    assert_eq!(request.focus_quiet, Quiet::Yes);
    assert!(raises.try_recv().is_err());
}

#[test]
fn resizing_across_a_display_boundary_keeps_the_window_on_its_workspace() {
    let (mut reactor, window, _, source, _, initial, target_screen) =
        reactor_with_window_on_space1_two_displays();
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(source, window));
    let mut resized = initial;
    resized.size.width = 2.0 * (target_screen.mid().x - initial.origin.x);
    reactor.handle_event(Event::WindowFrameChanged(
        window,
        resized,
        None,
        Requested(false),
        Some(MouseState::Down),
    ));
    assert_eq!(
        reactor.drag_manager.actor.kind(),
        Some(crate::actor::drag::DragKind::NativeResize)
    );
    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));

    assert_eq!(reactor.assigned_space_for_window_id(window), Some(source));
    assert!(reactor.windows.record(window).unwrap().pending_transfer().is_none());
}

#[test]
fn cross_display_drag_relocates_the_window_once_and_preserves_floating() {
    for (floating, last_frame_delayed) in [(false, false), (true, false), (false, true)] {
        let (mut reactor, wid, wsid, space1, space2, initial_frame, screen2) =
            reactor_with_window_on_space1_two_displays();
        let screen1 = reactor.space_state.screen_by_space(space1).unwrap().frame;
        let mut screen3 = screen2;
        screen3.origin.x += screen2.size.width;
        reactor.handle_event(space_state_event(vec![screen1, screen2, screen3], vec![
            Some(space1),
            Some(space2),
            Some(SpaceId::new(3)),
        ]));
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space1, wid));
        let source = reactor.windows.workspace_for_window(wid).unwrap();
        if floating {
            reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space1, wid));
            reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
            reactor.layout_manager.layout_engine.store_floating_position(
                source,
                wid,
                initial_frame,
            );
        }
        // Use the accepted frame after tiling. Changing its size on mouse-down
        // would send a resize rather than a native move.
        let initial_frame = reactor.windows.window(wid).unwrap().frame_monotonic;
        let released = CGRect::new(
            CGPoint::new(screen2.origin.x + 120.0, initial_frame.origin.y),
            initial_frame.size,
        );
        reactor.handle_event(Event::WindowFrameChanged(
            wid,
            if last_frame_delayed {
                let mut intermediate = reactor.windows.window(wid).unwrap().frame_monotonic;
                intermediate.origin.x += 25.;
                intermediate
            } else {
                released
            },
            None,
            Requested(false),
            Some(MouseState::Down),
        ));
        assert!(reactor.is_in_drag());
        let snapshot = |reactor: &Reactor, space| {
            let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
            snapshot.membership_complete = true;
            snapshot.active_window_spaces.insert(wsid, space);
            Event::SpaceStateChanged(snapshot)
        };
        reactor.handle_event(snapshot(&reactor, space2));
        assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
        if last_frame_delayed {
            window_server::set_window_spaces_override(wsid, Some(vec![space2.get()]));
        }
        reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
        window_server::set_window_spaces_override(wsid, None);
        assert!(!reactor.is_in_drag());
        assert_eq!(
            reactor.assigned_space_for_window_id(wid),
            Some(space2),
            "floating={floating}, last_frame_delayed={last_frame_delayed}"
        );

        reactor.handle_event(snapshot(&reactor, space1));
        assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
        reactor.handle_event(snapshot(&reactor, space2));
        let before = reactor.layout_calculations.len();
        reactor.handle_event(snapshot(&reactor, space2));
        assert_eq!(reactor.layout_calculations.len(), before);

        let engine = &reactor.layout_manager.layout_engine;
        let workspaces = engine.workspaces();
        let source_layout = workspaces.active_layout(space1, source).unwrap();
        let (target, target_layout) = workspaces.active_layout_for_space(space2).unwrap();
        assert!(!workspaces[source].layout_system.contains_window(source_layout, wid));
        assert_eq!(
            workspaces[target].layout_system.contains_window(target_layout, wid),
            !floating
        );
        assert_eq!(engine.is_window_floating(wid), floating);
        if floating {
            assert_eq!(engine.get_floating_position(source, wid), None);
            assert_eq!(engine.get_floating_position(target, wid), Some(released));
        }
    }
}

#[test]
fn new_window_under_a_held_pointer_waits_for_a_frame_change_before_dragging() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    apps.requests();
    let wid = WindowId::new(1, 2);
    let frame = CGRect::new(CGPoint::new(200., 200.), CGSize::new(500., 500.));
    window_server::set_cursor_location_override(Some(frame.mid()));
    reactor.handle_event(Event::WindowCreated(
        wid,
        make_window_info(frame, None, "Detached tab", None),
        None,
        Some(MouseState::Down),
    ));
    window_server::set_cursor_location_override(None);
    assert!(reactor.windows.is_admitted(wid));
    assert!(
        !reactor.is_in_drag(),
        "creation alone must not acquire drag ownership"
    );

    let original = reactor.windows.window(wid).unwrap().frame_monotonic;
    let frame_changed = |frame| {
        Event::WindowFrameChanged(wid, frame, None, Requested(false), Some(MouseState::Down))
    };
    reactor.handle_event(frame_changed(original));
    assert!(!reactor.is_in_drag());

    let mut moved = original;
    moved.origin.x += 25.;
    reactor.handle_event(frame_changed(moved));
    assert!(reactor.is_dragging_window(wid));
    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
    assert!(!reactor.is_in_drag());
}

#[test]
fn unrelated_native_resize_cannot_steal_a_drag_or_revive_its_transfer() {
    let (mut reactor, wid, wsid, space1, space2, frame, screen2) =
        reactor_with_window_on_space1_two_displays();
    let workspace = reactor.windows.workspace_for_window(wid).unwrap();
    let other = WindowId::new(wid.pid, 2);
    reactor.add_test_window(other, WindowServerId::new(102), Some(space1), frame);
    assert!(reactor.assign_test_window_to_workspace(space1, other, workspace));
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space1, other));
    let transfer_frame = CGRect::new(screen2.origin, frame.size);
    reactor.windows.request_transfer(wid, Some(transfer_frame), space1, false);
    let drag_frame = CGRect::new(CGPoint::new(screen2.origin.x + 80., 60.), frame.size);
    let moved = |window, frame| {
        Event::WindowFrameChanged(window, frame, None, Requested(false), Some(MouseState::Down))
    };
    reactor.handle_event(moved(wid, drag_frame));
    let mut resized = reactor.windows.window(other).unwrap().frame_monotonic;
    resized.size.width += 80.;
    reactor.handle_event(moved(other, resized));

    assert!(reactor.windows.record(wid).unwrap().pending_transfer().is_none());
    let mut restated = forwarded_space_state(reactor.space_state.screens.clone());
    restated.membership_complete = true;
    restated.active_window_spaces.insert(wsid, space2);
    reactor.handle_event(Event::SpaceStateChanged(restated));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(other), Some(space1));
}

#[test]
fn floating_drag_never_latches_a_drop_and_stores_the_release_frame() {
    let (mut reactor, floating_wid, space1, _screen, floating_frame) =
        reactor_with_floating_window();
    let workspace = reactor
        .layout_manager
        .layout_engine
        .workspaces()
        .active_workspace(space1)
        .expect("workspace");

    // A tiled neighbour under the floating window. Overlapping it fully makes the
    // drag-swap scorer latch a swap candidate on the first drag frame.
    let tiled_wid = WindowId::new(1, 2);
    reactor.add_test_window(tiled_wid, WindowServerId::new(102), Some(space1), floating_frame);
    assert!(reactor.assign_test_window_to_workspace(space1, tiled_wid, workspace));
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space1, tiled_wid));
    assert!(!reactor.layout_manager.layout_engine.is_window_floating(tiled_wid));

    let latched_frame = CGRect::new(
        CGPoint::new(floating_frame.origin.x + 10., floating_frame.origin.y + 10.),
        floating_frame.size,
    );
    reactor.handle_event(Event::WindowFrameChanged(
        floating_wid,
        latched_frame,
        None,
        Requested(false),
        Some(MouseState::Down),
    ));
    assert!(reactor.drag_manager.actor.is_active());
    assert!(reactor.drag_manager.actor.target().is_none());

    // Keep dragging with the swap still latched, then release.
    let released_frame = CGRect::new(
        CGPoint::new(floating_frame.origin.x + 40., floating_frame.origin.y + 60.),
        floating_frame.size,
    );
    reactor.handle_event(Event::WindowFrameChanged(
        floating_wid,
        released_frame,
        None,
        Requested(false),
        Some(MouseState::Down),
    ));
    assert!(reactor.drag_manager.actor.is_active());
    assert!(reactor.drag_manager.actor.target().is_none());
    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));

    assert!(!reactor.drag_manager.actor.is_active());
    assert!(reactor.layout_manager.layout_engine.is_window_floating(floating_wid));
    let stored = reactor
        .layout_manager
        .layout_engine
        .get_floating_position(workspace, floating_wid)
        .expect("floating position");
    assert!(
        stored.same_as(released_frame),
        "mouse-up must store where the window was released, not where the swap latched: {stored:?}"
    );
}

#[test]
fn cancelling_tiled_modifier_move_reconciles_layout() {
    let (mut reactor, wid, _wsid, space, _space2, frame, _) =
        reactor_with_window_on_space1_two_displays();
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
    let source = crate::actor::drag::DragSource {
        window: wid,
        origin_frame: frame,
        last_frame: frame,
        origin_space: Some(space),
        current_space: Some(space),
        tiled: true,
    };

    reactor.drag_manager.actor.begin_modifier(
        source,
        crate::actor::drag::MouseButton::Left,
        frame.mid(),
        ModifierDrag::Move(Default::default()),
    );
    reactor.drag_manager.actor.motion(crate::actor::drag::DragMotion {
        point: CGPoint::new(frame.mid().x + 30.0, frame.mid().y),
    });
    assert!(reactor.is_in_drag());
    let before = reactor.layout_calculations.len();
    reactor.handle_test_layout_command(LayoutCommand::Balance);
    assert_eq!(reactor.layout_calculations.len(), before);
    reactor.handle_event(Event::DragCancel);
    assert_eq!(reactor.layout_calculations.len() - before, 1);
    reactor.drag_manager.actor.begin_modifier(
        source,
        crate::actor::drag::MouseButton::Left,
        frame.mid(),
        ModifierDrag::Move(Default::default()),
    );
    reactor.drag_manager.actor.motion(crate::actor::drag::DragMotion {
        point: CGPoint::new(frame.mid().x + 30.0, frame.mid().y),
    });
    let mut config = reactor.config.clone();
    config.settings.drag_drop.enabled = false;
    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
    assert!(!reactor.drag_manager.actor.is_active());
    assert_eq!(&reactor.layout_calculations[before..], &[space, SpaceId::new(2)]);
}

#[test]
fn frame_echo_reading_mouse_up_does_not_end_a_modifier_drag() {
    let (mut reactor, wid, _wsid, space, _space2, frame, _) =
        reactor_with_window_on_space1_two_displays();
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
    reactor.drag_manager.actor.begin_modifier(
        crate::actor::drag::DragSource {
            window: wid,
            origin_frame: frame,
            last_frame: frame,
            origin_space: Some(space),
            current_space: Some(space),
            tiled: true,
        },
        crate::actor::drag::MouseButton::Left,
        frame.mid(),
        ModifierDrag::Move(Default::default()),
    );
    let moved = CGRect::new(CGPoint::new(frame.origin.x + 30.0, frame.origin.y), frame.size);
    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        moved,
        None,
        Requested(false),
        Some(MouseState::Up),
    ));
    assert!(reactor.drag_manager.actor.is_active());

    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
    assert!(!reactor.drag_manager.actor.is_active());
}

#[test]
fn stale_user_space_disappearance_does_not_restore_old_display_assignment() {
    let (mut reactor, wid, wsid, space1, space2, _) = reactor_with_window_moved_to_space2();

    window_server_destroyed(&mut reactor, wsid, space1, SpaceEventKind::User);

    assert_eq!(reactor.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert!(reactor.windows.is_window_visible(wsid));

    let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
    snapshot.active_window_spaces.insert(wsid, space2);
    snapshot.membership_complete = true;
    reactor.handle_event(Event::SpaceStateChanged(snapshot));

    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "late disappearance from the old display must not drag a moved window back"
    );
}

#[test]
fn stale_user_space_appearance_does_not_restore_old_display_assignment() {
    let (mut reactor, wid, wsid, space1, space2, _) = reactor_with_window_moved_to_space2();

    window_server_appeared(&mut reactor, wsid, space1, SpaceEventKind::User);

    assert_eq!(reactor.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));

    assert!(reactor.windows.is_window_visible(wsid));

    let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
    snapshot.active_window_spaces.insert(wsid, space2);
    snapshot.membership_complete = true;
    reactor.handle_event(Event::SpaceStateChanged(snapshot));

    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "late appearance on the old display must not overwrite the newer target assignment"
    );
}

#[test]
fn stale_user_space_appearance_is_ignored_when_server_state_already_matches_pending_target() {
    let (mut reactor, wid, wsid, space1, space2, _frame) = reactor_with_window_moved_to_space2();
    let space1_workspace = reactor.test_workspace(space1, 0);

    assert!(reactor.assign_test_window_to_workspace(space1, wid, space1_workspace));
    reactor.windows.set_window_server_space(wsid, Some(space1));
    let txid = reactor.window_tx_store.begin(wsid, None);
    let target_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));
    reactor.window_tx_store.insert(wsid, txid, target_frame);

    window_server_appeared(&mut reactor, wsid, space2, SpaceEventKind::User);

    assert_eq!(reactor.windows.window_server_space(wsid), Some(space1));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    assert_eq!(
        reactor.authoritative_space_for_window_id(wid),
        Some(space1),
        "late appearance from the old display should be ignored once Rift has already committed the new server-space target"
    );
}

#[test]
fn stale_user_space_appearance_is_ignored_when_authoritative_window_space_differs() {
    let (mut reactor, wid, wsid, space1, space2, _frame) = reactor_with_window_moved_to_space2();
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space2.get()]));

    window_server_appeared(&mut reactor, wsid, space1, SpaceEventKind::User);

    crate::sys::window_server::set_window_spaces_override(wsid, None);

    assert_eq!(reactor.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(reactor.authoritative_space_for_window_id(wid), Some(space2));
}

#[test]
fn hidden_window_can_move_to_another_native_space_without_staying_pinned_to_old_display() {
    let mut reactor = test_reactor_with_workspace_count(2);
    let pid = 1;
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1440., 900.));
    let frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(121);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));

    reactor.add_test_app(pid);

    let workspaces = reactor.test_workspace_ids(space1);
    let hidden_workspace = workspaces[0];
    let visible_workspace = workspaces[1];
    let _ = reactor.test_workspace_ids(space2);

    reactor.add_test_window(wid, wsid, Some(space1), frame);

    assert!(reactor.set_test_active_workspace(space1, visible_workspace));
    assert!(reactor.assign_test_window_to_workspace(space1, wid, hidden_workspace));
    assert_eq!(reactor.hidden_assigned_space_for_window_id(wid), Some(space1));

    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space2.get()]));
    window_server_appeared(&mut reactor, wsid, space2, SpaceEventKind::User);
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.insert(wsid, space2);
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    crate::sys::window_server::set_window_spaces_override(wsid, None);

    assert_eq!(reactor.windows.window_server_space(wsid), Some(space2));
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(reactor.authoritative_space_for_window_id(wid), Some(space2));
}

#[test]
fn discovery_prefers_authoritative_space_over_geometry_when_displays_overlap_workspaces() {
    let (mut reactor, wid, wsid, space1, space2, _moved_frame) =
        reactor_with_window_moved_to_space2();
    let conflicting_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));

    reactor.windows.window_mut(wid).expect("window should exist").frame_monotonic =
        conflicting_frame;
    reactor.track_test_window_server_info(wsid, wid.pid, conflicting_frame);

    assert_eq!(
        reactor
            .discovery_spaces_for_window(wid, reactor.current_reported_space_for_window_id(wid))
            .1,
        Some(space2),
        "discovery should stay in the authoritative native space instead of hopping to another display's geometry"
    );
    assert_ne!(
        reactor
            .discovery_spaces_for_window(wid, reactor.current_reported_space_for_window_id(wid))
            .1,
        Some(space1),
        "same-index workspaces on other displays must stay isolated"
    );
}

#[test]
fn inventory_reuses_one_native_resolution_for_existing_and_replacement_ax_identity() {
    for replacement in [false, true] {
        let (mut reactor, wid, wsid, space, _, _) = reactor_with_window_on_space1();
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
        let next = if replacement {
            WindowId::new(wid.pid, 99)
        } else {
            wid
        };
        let info = reactor.windows.window(wid).unwrap().info.clone();
        let before = crate::sys::window_server::window_space_query_count();
        reactor.commit_test(|reactor, changes| {
            reactor.on_windows_discovered_with_app_info(
                changes,
                wid.pid,
                vec![(next, info)],
                vec![next],
                None,
            )
        });
        assert_eq!(crate::sys::window_server::window_space_query_count() - before, 1);
        assert_eq!(reactor.windows.tracked_window_id(wsid), Some(next));
        assert_eq!(reactor.assigned_space_for_window_id(next), Some(space));
        reactor.windows.debug_assert_invariants();
    }
}

#[test]
fn recent_cross_display_move_ignores_conflicting_geometry_space_change() {
    let (mut reactor, wid, wsid, _space1, space2, _) = reactor_with_window_moved_to_space2();
    let conflicting_frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        conflicting_frame,
        None,
        Requested(false),
        Some(MouseState::Up),
    ));

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(reactor.windows.window_server_space(wsid), Some(space2));
}

#[test]
fn central_space_resolution_prefers_recent_move_target_over_stale_server_space() {
    let (mut reactor, wid, wsid, space1, space2, moved_frame) =
        reactor_with_window_moved_to_space2();

    reactor.windows.set_window_server_space(wsid, Some(space1));

    assert_eq!(reactor.authoritative_space_for_window_id(wid), Some(space2));
    assert_eq!(
        reactor.best_space_for_window(&moved_frame, Some(wsid)),
        Some(space2),
        "core space resolution should prefer the recent move target when geometry and assignment agree"
    );
}

#[test]
fn active_space_membership_refresh_does_not_overwrite_recent_move_target() {
    let (mut reactor, wid, wsid, space1, space2, _) = reactor_with_window_moved_to_space2();

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_authoritative_active_window_snapshot(
            changes,
            vec![(wsid, Some(space1))],
            true,
            &[],
        )
    });

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space2));
    assert_eq!(
        reactor.windows.window_server_space(wsid),
        Some(space2),
        "active-space reconciliation must not overwrite a recent cross-display move with stale membership"
    );
    assert!(reactor.windows.is_window_visible(wsid));
}

#[test]
fn known_fullscreen_window_appearance_removes_window_from_layout() {
    let (mut apps, mut reactor) = test_context();

    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let wid = WindowId::new(1, 1);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(user_space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(wid));

    assert!(has_window_in_layout(&mut reactor, user_space, frame, wid));
    let wsid = reactor.windows.window(wid).unwrap().info.sys_id.unwrap();

    let before = reactor.layout_calculations.len();
    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);
    assert_eq!(reactor.layout_calculations.len() - before, 1);
    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);
    assert_eq!(reactor.layout_calculations.len() - before, 1);
    assert!(reactor.windows.contains_window(wid));
    reactor.windows.debug_assert_invariants();

    assert!(
        !has_window_in_layout(&mut reactor, user_space, frame, wid),
        "managed window should be removed from layout when it enters native fullscreen"
    );
    assert!(
        reactor
            .windows
            .native_fullscreen_record_for_window_server_id(wsid)
            .is_some_and(|record| record.fullscreen_space == fullscreen_space),
        "fullscreen transition should record suspended window state"
    );
}

#[test]
fn known_window_server_appearance_restores_same_workspace_after_fullscreen() {
    let (mut apps, mut reactor) = test_context();

    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let wid = WindowId::new(1, 1);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(user_space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(wid));

    let wsid = reactor.windows.window(wid).unwrap().info.sys_id.unwrap();
    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);
    assert!(!has_window_in_layout(&mut reactor, user_space, frame, wid));

    window_server_appeared(&mut reactor, wsid, user_space, SpaceEventKind::User);

    assert!(
        has_window_in_layout(&mut reactor, user_space, frame, wid),
        "managed window should return to layout when native fullscreen exits back to the same space"
    );
}

#[test]
fn fullscreen_tracking_survives_until_ax_window_id_arrives() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let pid: pid_t = 61;
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 1);
    let frame = CGRect::new(CGPoint::new(50., 50.), CGSize::new(900., 700.));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(user_space)]));

    let (app_tx, mut app_rx) = crate::actor::channel();
    reactor.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.pending-fullscreen".to_string()),
            localized_name: Some("Pending Fullscreen".to_string()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });

    reactor.track_test_window_server_info(wsid, pid, frame);

    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);

    assert!(
        reactor
            .windows
            .pending_native_fullscreen_record_for_window_server_id(wsid)
            .is_some_and(|record| {
                record.pid == pid
                    && record.last_known_user_space == Some(user_space)
                    && record.fullscreen_space == fullscreen_space
            }),
        "fullscreen lifecycle should be retained by wsid until AX tracking binds the window"
    );
    assert!(
        matches!(app_rx.try_recv(), Ok((_, Request::RefreshWindowInventory(_)))),
        "fullscreen appearance without AX tracking should still request a visible-window refresh"
    );

    window_server_appeared(&mut reactor, wsid, user_space, SpaceEventKind::User);

    assert!(
        app_rx.try_recv().is_err(),
        "fullscreen exit should coalesce behind the in-flight inventory"
    );

    reactor.discover_test_windows(
        pid,
        vec![(
            wid,
            make_window_info(frame, Some(wsid), "Recovered Window", None),
        )],
        vec![wid],
    );
    assert!(
        matches!(app_rx.try_recv(), Ok((_, Request::RefreshWindowInventory(_)))),
        "completing the in-flight inventory should issue the queued refresh"
    );

    assert!(
        reactor
            .windows
            .pending_native_fullscreen_record_for_window_server_id(wsid)
            .is_none(),
        "binding the AX window id should consume the pending fullscreen record"
    );
    assert!(
        reactor.windows.native_fullscreen_record_for_window(wid).is_none(),
        "once the window is back on its user space, the fullscreen lifecycle should retire"
    );
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(user_space));
}

#[test]
fn fullscreen_does_not_suppress_other_same_pid_windows() {
    let (mut reactor, original_wid, original_wsid, user_space, _other_space, frame) =
        reactor_with_window_on_space1();
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let second_wid = WindowId::new(original_wid.pid, 1002);
    let second_wsid = WindowServerId::new(10002);

    window_server_appeared(
        &mut reactor,
        original_wsid,
        fullscreen_space,
        SpaceEventKind::Fullscreen,
    );

    reactor.handle_event(Event::WindowCreated(
        second_wid,
        make_window_info(frame, Some(second_wsid), "Second Window", None),
        Some(crate::sys::window_server::WindowServerInfo {
            id: second_wsid,
            pid: original_wid.pid,
            layer: 0,
            frame,
            min_frame: frame.size,
            max_frame: frame.size,
            attributes: Default::default(),
        }),
        None,
    ));

    assert_eq!(
        reactor.assigned_space_for_window_id(second_wid),
        Some(user_space)
    );
}

#[test]
fn fullscreen_exit_removes_non_queryable_duplicate_from_layout() {
    let (mut reactor, original_wid, original_wsid, user_space, other_space, frame) =
        reactor_with_window_on_space1();
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let duplicate_wid = WindowId::new(original_wid.pid, 27481);
    let duplicate_wsid = WindowServerId::new(27481);
    let active_workspace = reactor
        .layout_manager
        .layout_engine
        .workspaces()
        .active_workspace(user_space)
        .expect("active workspace");

    window_server_appeared(
        &mut reactor,
        original_wsid,
        fullscreen_space,
        SpaceEventKind::Fullscreen,
    );

    reactor.add_test_window_with_manageability(
        duplicate_wid,
        duplicate_wsid,
        Some(fullscreen_space),
        frame,
        false,
    );

    window_server_appeared(
        &mut reactor,
        duplicate_wsid,
        fullscreen_space,
        SpaceEventKind::Fullscreen,
    );

    assert!(reactor.assign_test_window_to_workspace(user_space, duplicate_wid, active_workspace));
    // Seed a stale persisted projection. WindowAdded itself must now reject
    // logically unavailable windows instead of manufacturing this ghost.
    let engine = &mut reactor.layout_manager.layout_engine;
    let layout = engine.workspaces().active_layout(user_space, active_workspace).unwrap();
    engine.workspaces_mut()[active_workspace]
        .layout_system
        .update(WindowChange::Add(layout, duplicate_wid, None));
    assert!(has_window_in_layout(
        &mut reactor,
        user_space,
        frame,
        duplicate_wid
    ));
    assert!(
        reactor.create_window_data(duplicate_wid).is_none(),
        "duplicate is absent from query windows because it is not manageable"
    );

    reactor.mark_test_window_visible_in_space(duplicate_wsid, user_space);
    window_server_appeared(&mut reactor, duplicate_wsid, user_space, SpaceEventKind::User);

    assert!(
        !has_window_in_layout(&mut reactor, user_space, frame, duplicate_wid),
        "fullscreen restore must evict non-queryable duplicate layout ghosts"
    );
    assert_eq!(
        reactor.windows.workspace_for_window(duplicate_wid),
        Some(active_workspace)
    );

    reactor.handle_event(space_state_event(vec![frame], vec![Some(other_space)]));
    assert_eq!(
        reactor.windows.workspace_for_window(duplicate_wid),
        Some(active_workspace)
    );
    reactor.handle_event(space_state_event(vec![frame], vec![Some(user_space)]));
    assert_eq!(
        reactor.windows.workspace_for_window(duplicate_wid),
        Some(active_workspace)
    );
    assert!(
        !has_window_in_layout(&mut reactor, user_space, frame, duplicate_wid),
        "ghost must not reappear when switching back to the original space"
    );
}

#[test]
fn fullscreen_restore_uses_live_rekeyed_window_id() {
    let (mut reactor, old_wid, wsid, user_space, _other_space, frame) =
        reactor_with_window_on_space1();
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let new_wid = WindowId::new(old_wid.pid, 1999);

    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);

    reactor.windows.set_window_server_space(wsid, Some(fullscreen_space));
    rekey_window(&mut reactor, old_wid, new_wid);

    assert!(
        reactor.windows.window(old_wid).is_none(),
        "rekey should retire the old AX window id before fullscreen restore"
    );

    assert!(reactor.windows.native_fullscreen_record_for_window(new_wid).is_some());
    window_server_appeared(&mut reactor, wsid, user_space, SpaceEventKind::User);

    assert!(has_window_in_layout(&mut reactor, user_space, frame, new_wid));
    assert!(!has_window_in_layout(&mut reactor, user_space, frame, old_wid));
}

#[test]
fn known_window_server_appearance_restores_layout_membership_without_reassignment() {
    let (mut reactor, wid, wsid, user_space, _other_space, frame) = reactor_with_window_on_space1();

    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(user_space, wid));
    assert!(has_window_in_layout(&mut reactor, user_space, frame, wid));

    reactor.handle_test_layout_event(LayoutEvent::WindowRemovedPreserveFloating(wid));

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(user_space));
    assert!(
        !has_window_in_layout(&mut reactor, user_space, frame, wid),
        "temporary removal should clear active layout membership before the appearance event"
    );

    window_server_appeared(&mut reactor, wsid, user_space, SpaceEventKind::User);

    assert!(
        has_window_in_layout(&mut reactor, user_space, frame, wid),
        "same-space appearance should heal active layout membership even when workspace assignment already matches"
    );
}

#[test]
fn discovery_preserves_hidden_windows_on_their_original_same_display_space() {
    let mut reactor = test_reactor();
    let pid = 1;
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space1)]));
    reactor.add_test_app(pid);

    let space1_workspace = reactor.test_workspace(space1, 0);
    let space2_workspace = reactor.test_workspace(space2, 0);

    let windows = [
        (WindowId::new(pid, 1), WindowServerId::new(101), space1),
        (WindowId::new(pid, 2), WindowServerId::new(102), space1),
        (WindowId::new(pid, 3), WindowServerId::new(103), space2),
    ];

    for (wid, wsid, space) in windows {
        reactor.insert_test_window(wid, wsid, Some(space), frame, true);
    }

    assert!(reactor.assign_test_window_to_workspace(
        space1,
        WindowId::new(pid, 1),
        space1_workspace
    ));
    assert!(reactor.assign_test_window_to_workspace(
        space1,
        WindowId::new(pid, 2),
        space1_workspace
    ));
    assert!(reactor.assign_test_window_to_workspace(
        space2,
        WindowId::new(pid, 3),
        space2_workspace
    ));

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space2)]));
    reactor.windows.clear_visible_windows();
    reactor.windows.mark_window_visible(WindowServerId::new(103));
    reactor.commit_test(|reactor, changes| {
        reactor.on_windows_discovered_with_app_info(
            changes,
            pid,
            vec![],
            vec![WindowId::new(pid, 3)],
            None,
        )
    });

    let space1_workspaces = reactor.query_workspaces(Some(space1));
    let space2_workspaces = reactor.query_workspaces(Some(space2));
    let space1_count: usize = space1_workspaces.iter().map(|ws| ws.window_count).sum();
    let space2_count: usize = space2_workspaces.iter().map(|ws| ws.window_count).sum();

    assert_eq!(
        space1_count, 2,
        "inactive native space windows must stay on space1"
    );
    assert_eq!(
        space2_count, 1,
        "only the visible window should belong to space2"
    );
    assert!(reactor.test_workspace_for_window(space1, WindowId::new(pid, 1)).is_some());
    assert!(reactor.test_workspace_for_window(space1, WindowId::new(pid, 2)).is_some());
    assert!(reactor.test_workspace_for_window(space2, WindowId::new(pid, 1)).is_none());
    assert!(reactor.test_workspace_for_window(space2, WindowId::new(pid, 2)).is_none());
}

#[test]
fn displays_changed_only_reports_net_changes_after_churn() {
    let mut reactor = test_reactor();
    let (tx, mut rx) = actor::channel();
    reactor.channels.event_broadcaster = tx;
    let mut notifications = || {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter(|(_, event)| matches!(event, BroadcastEvent::DisplaysChanged))
            .count()
    };
    let snapshot = |count| {
        let frames = (0..count)
            .map(|i| CGRect::new(CGPoint::new(i as f64 * 1000., 0.), CGSize::new(1000., 800.)))
            .collect();
        let spaces = (1..=count).map(|i| Some(SpaceId::new(i))).collect();
        space_state_event_with(frames, spaces, |state| {
            state.display_set_changed = true;
            state.membership_complete = true;
        })
    };

    reactor.handle_event(snapshot(1));
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    assert_eq!(notifications(), 0);
    reactor.handle_event(snapshot(2));
    reactor.handle_event(snapshot(2));
    assert_eq!(notifications(), 1);

    reactor.handle_event(Event::MissionControlNativeEntered);
    reactor.handle_event(snapshot(1));
    reactor.handle_event(snapshot(2));
    reactor.handle_event(Event::MissionControlNativeExited);
    assert_eq!(notifications(), 0);
    reactor.handle_event(snapshot(1));
    assert_eq!(notifications(), 1);
}

#[test]
fn forwarded_space_state_is_queued_during_mission_control_and_applied_on_exit() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let old_space = SpaceId::new(1);
    let new_space = SpaceId::new(2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(old_space)]));
    reactor.handle_event(Event::MissionControlNativeEntered);
    reactor.handle_event(space_state_event(vec![screen], vec![Some(new_space)]));

    assert_eq!(
        reactor.pending_space_change.as_ref().map(|pending| pending
            .screens
            .iter()
            .map(|screen| screen.space)
            .collect::<Vec<_>>()),
        Some(vec![Some(new_space)])
    );

    reactor.handle_event(Event::MissionControlNativeExited);

    assert_eq!(reactor.workspace_command_space(), Some(new_space));
    assert!(reactor.pending_space_change.is_none());
}

#[test]
fn mission_control_exit_does_not_restore_cached_space_without_authoritative_snapshot() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let stale_space = SpaceId::new(1);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(stale_space)]));
    reactor.handle_event(Event::MissionControlNativeEntered);
    reactor.handle_event(space_state_event(vec![screen], vec![None]));
    reactor.handle_event(Event::MissionControlNativeExited);

    assert_eq!(reactor.workspace_command_space(), None);
    assert_eq!(reactor.space_state.screens[0].space, None);
}

#[test]
fn mission_control_exit_refresh_drops_windows_missing_from_origin_space_snapshot() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid: pid_t = 42;
    let moved = WindowId::new(pid, 1);
    let retained = WindowId::new(pid, 2);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(2));

    assert!(has_window_in_layout(&mut reactor, space, screen, moved));
    assert!(has_window_in_layout(&mut reactor, space, screen, retained));

    apps.windows.remove(&moved);
    let retained_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 2);
    reactor.space_state.membership_complete = true;
    reactor.commit_test(|reactor, changes| {
        reactor.refresh_windows_after_mission_control_with_active_windows(changes, vec![(
            retained_wsid,
            Some(space),
        )])
    });
    apps.simulate_until_quiet(&mut reactor);

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, moved),
        "window moved to another native space during Mission Control should be removed from the origin layout immediately"
    );
    assert!(has_window_in_layout(&mut reactor, space, screen, retained));
}

#[test]
fn mission_control_refresh_known_visible_fallback_does_not_restore_window_moved_to_other_space() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid: pid_t = 45;
    let moved = WindowId::new(pid, 1);
    let retained = WindowId::new(pid, 2);
    let retained_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 2);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(2));

    reactor.handle_test_workspace_command(space, &LayoutCommand::CreateWorkspace);

    // Absence alone is ordering evidence. Supply the actual native move that
    // distinguishes this case from a still-valid ordered-out window.
    let moved_wsid = reactor.test_window_server_id(moved);
    let other_space = SpaceId::new(2);
    window_server::set_window_spaces_override(moved_wsid, Some(vec![other_space.get()]));
    reactor.space_state.membership_complete = true;
    reactor.commit_test(|reactor, changes| {
        reactor.refresh_windows_after_mission_control_with_active_windows(changes, vec![(
            retained_wsid,
            Some(space),
        )])
    });
    apps.simulate_until_quiet(&mut reactor);

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, moved),
        "known_visible fallback must not recreate a layout ghost for a window missing from the authoritative active-space snapshot"
    );

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, moved),
        "workspace switching must not re-project a window that Mission Control moved to another native space"
    );
    assert!(has_window_in_layout(&mut reactor, space, screen, retained));
    assert_eq!(reactor.assigned_space_for_window_id(moved), Some(other_space));
    window_server::set_window_spaces_override(moved_wsid, None);
}

#[test]
fn mission_control_enter_clears_active_drag_state() {
    let (mut reactor, wid, _, space, _, _) = reactor_with_window_on_space1();
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
    let mut frame = reactor.windows.window(wid).unwrap().frame_monotonic;
    frame.origin.x += 30.0;
    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        frame,
        None,
        Requested(false),
        Some(MouseState::Down),
    ));

    assert!(reactor.drag_manager.actor.is_active());
    assert!(
        reactor
            .drag_manager
            .native_motion_active
            .load(std::sync::atomic::Ordering::Acquire)
    );

    let (input_tx, _input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);
    reactor.handle_event(Event::MissionControlNativeEntered);

    assert!(!reactor.drag_manager.actor.is_active());
    assert!(
        !reactor
            .drag_manager
            .native_motion_active
            .load(std::sync::atomic::Ordering::Acquire)
    );

    reactor.handle_event(Event::MissionControlNativeExited);
}

#[test]
fn it_ignores_windows_on_disabled_spaces() {
    let (mut apps, mut reactor) = test_context();
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![None]));

    reactor.handle_events(apps.make_app(1, make_windows(1)));

    let state_before = apps.windows.clone();
    let _events = apps.simulate_events();
    assert_eq!(state_before, apps.windows, "Window should not have been moved",);

    // Make sure it doesn't choke on destroyed events for ignored windows.
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, 1)));
    reactor.handle_event(Event::WindowCreated(
        WindowId::new(1, 2),
        make_window(2),
        None,
        Some(MouseState::Up),
    ));
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, 2)));
}

#[test]
fn it_keeps_discovered_windows_on_their_initial_screen() {
    let (mut apps, mut reactor) = test_context();
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let screen2 = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(SpaceId::new(1)),
        Some(SpaceId::new(2)),
    ]));

    let mut windows = make_windows(2);
    windows[1].frame.origin = CGPoint::new(1100., 100.);
    reactor.handle_events(apps.make_app(1, windows));

    let _events = apps.simulate_events();
    assert_eq!(
        screen1,
        apps.windows.get(&WindowId::new(1, 1)).expect("Window was not resized").frame,
    );
    assert_eq!(
        screen2,
        apps.windows.get(&WindowId::new(1, 2)).expect("Window was not resized").frame,
    );
}

#[test]
fn it_ignores_windows_on_nonzero_layers() {
    let (mut apps, mut reactor) = test_context();
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(SpaceId::new(1))]));

    reactor.handle_events(apps.make_app_with_opts(1, make_windows(1), None, true, false));

    let state_before = apps.windows.clone();
    let _events = apps.simulate_events();
    assert_eq!(state_before, apps.windows, "Window should not have been moved",);

    // Make sure it doesn't choke on destroyed events for ignored windows.
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, 1)));
    reactor.handle_event(Event::WindowCreated(
        WindowId::new(1, 2),
        make_window(2),
        None,
        Some(MouseState::Up),
    ));
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, 2)));
}

#[test]
fn handle_layout_response_groups_windows_by_app_and_screen() {
    let (mut apps, mut reactor) = test_context();
    let (focus_tx, mut focus_rx) = actor::channel();
    reactor.focus_plans = Some(focus_tx);
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let screen2 = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen1, screen2], vec![
        Some(SpaceId::new(1)),
        Some(SpaceId::new(2)),
    ]));

    reactor.handle_events(apps.make_app(1, make_windows(2)));

    let mut windows = make_windows(2);
    windows[1].frame.origin = CGPoint::new(1100., 100.);
    reactor.handle_events(apps.make_app(2, windows));

    let _events = apps.simulate_events();
    while focus_rx.try_recv().is_ok() {}

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_layout_response(
            changes,
            layout::EventResponse {
                changed: true,
                raise_windows: vec![
                    WindowId::new(1, 1),
                    WindowId::new(1, 2),
                    WindowId::new(2, 1),
                    WindowId::new(2, 2),
                ],
                focus_window: None,
                boundary_hit: None,
                ..crate::layout_engine::EventResponse::default()
            },
            None,
        )
    });
    let msg = focus_rx.try_recv().expect("Should have sent an event").1;
    match msg {
        FocusPlan {
            raise_windows, focus_window, ..
        } => {
            let raise_windows: HashSet<Vec<WindowId>> = raise_windows.into_iter().collect();
            let expected = [
                vec![WindowId::new(1, 1), WindowId::new(1, 2)],
                vec![WindowId::new(2, 1)],
                vec![WindowId::new(2, 2)],
            ]
            .into_iter()
            .collect();
            assert_eq!(raise_windows, expected);
            assert!(focus_window.is_none());
        }
    }
}

#[test]
fn cycle_workspace_windows_wraps_in_app_order_including_floating() {
    use crate::actor::wm_controller::WmCommand;

    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(vec![shared_left()], vec![Some(space)]));
    for (pid, name) in [
        (3, None),
        (5, Some("Safari")),
        (6, Some("iTerm2")),
        (2, Some("Mail")),
        (4, Some("Mail")),
        (1, Some("mail")),
    ] {
        apps.make_app_and_settle(&mut reactor, pid, make_windows(1));
        reactor.apps.get_mut(&pid).unwrap().info.localized_name = name.map(str::to_owned);
    }
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Stack,
    });
    let floating = WindowId::new(6, 1);
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, floating));
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::WindowServerFocusChanged(WindowId::new(5, 1), space, None));

    let config = Config::parse(
        r#"
        [settings]
        [keys]
        "Meta + Backquote" = { cycle_workspace_windows = {} }
        "Meta + Shift + Backquote" = { cycle_workspace_windows = { backwards = true } }
        "#,
    )
    .unwrap();
    let [
        (_, WmCommand::ReactorCommand(next)),
        (_, WmCommand::ReactorCommand(prev)),
    ] = &config.keys[..]
    else {
        panic!("expected both cycle bindings");
    };

    // Order: None (3), "iTerm2" (6, floating), "Mail" (2), "Mail" (4), "mail" (1), "Safari" (5)
    for (command, pid) in [
        (next, 3),
        (next, 6),
        (prev, 3),
        (prev, 5),
        (prev, 1),
        (prev, 4),
        (prev, 2),
    ] {
        reactor.handle_event(Event::Command(command.clone()));
        let target = WindowId::new(pid, 1);
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(target)
        );
        assert!(matches!(apps.requests().as_slice(), [Request::Focus(id, ..)] if *id == target));
    }
}

#[test]
fn cycle_workspace_windows_filters_workspace_visibility_and_drag() {
    let mut f = two_displays_with_tiles(1);
    let reactor = &mut f.reactor;
    let first = WindowId::new(1, 1);
    let second = WindowId::new(1, 2);
    let cycle = |backwards| Command::Reactor(ReactorCommand::CycleWorkspaceWindows { backwards });

    // Focus on another display cycles onto the active workspace (including when only one window remains).
    let inactive = reactor.test_workspace(f.space_a, 1);
    assert!(reactor.assign_test_window_to_workspace(f.space_a, second, inactive));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(f.space_b, f.on_b[0]));
    f.apps.requests();
    reactor.handle_event(Event::Command(cycle(true)));
    f.apps.simulate_until_quiet(reactor);
    assert_eq!(reactor.main_window(), Some(first));
    reactor.handle_event(Event::Command(cycle(false)));
    assert!(f.apps.requests().is_empty());

    // Hidden, minimized, and dragged windows are skipped or ignored.
    let active = reactor.test_workspace(f.space_a, 0);
    assert!(reactor.assign_test_window_to_workspace(f.space_a, second, active));
    let second_wsid = reactor.test_window_server_id(second);
    reactor.windows.mark_window_hidden(second_wsid);
    f.apps.requests();
    reactor.handle_event(Event::Command(cycle(false)));
    assert!(f.apps.requests().is_empty());

    reactor.windows.mark_window_visible(second_wsid);
    reactor.handle_event(Event::WindowMinimized(second));
    f.apps.requests();
    reactor.handle_event(Event::Command(cycle(false)));
    assert!(f.apps.requests().is_empty());

    reactor.handle_event(Event::WindowDeminiaturized(second));
    let frame = reactor.windows.window(first).unwrap().frame_monotonic;
    reactor.drag_manager.actor.begin_native(
        crate::actor::drag::DragSource {
            window: first,
            origin_frame: frame,
            last_frame: frame,
            origin_space: Some(f.space_a),
            current_space: Some(f.space_a),
            tiled: true,
        },
        Default::default(),
    );
    f.apps.requests();
    reactor.handle_event(Event::Command(cycle(false)));
    assert!(f.apps.requests().is_empty());

    reactor.drag_manager.reset();
    reactor.handle_event(Event::Command(cycle(false)));
    assert!(matches!(f.apps.requests().as_slice(), [Request::Focus(id, ..)] if *id == second));
}

#[test]
fn cycle_workspace_windows_scrolling_warps_mouse() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let (first, second) = (WindowId::new(1, 1), WindowId::new(1, 2));
    reactor.config.settings.layout.scrolling.column_width_ratio = 1.0;
    reactor.config.settings.layout.scrolling.animate = Some(false);
    reactor.config.settings.layout.scrolling.preserve_window_sizes = false;
    reactor.config.settings.mouse_follows_focus = true;
    reactor
        .layout_manager
        .layout_engine
        .set_layout_settings(&reactor.config.settings.layout);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(second));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, second));
    apps.simulate_until_quiet(&mut reactor);

    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::CycleWorkspaceWindows { backwards: false },
    )));

    assert_eq!(
        reactor.layout_manager.layout_engine.selected_window(space),
        Some(first)
    );
    let mut warps = Vec::new();
    while let Ok((_, request)) = input_rx.try_recv() {
        if let crate::actor::input::Request::Warp(point, _) = request {
            warps.push(point);
        }
    }
    assert_eq!(warps, vec![CGPoint::new(450.0, 500.0)]);
}

#[test]
fn rapid_navigation_dispatches_latest_intent_without_activation_and_ignores_old_focus() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let a = WindowId::new(1, 1);
    let b = WindowId::new(2, 1);
    let c = WindowId::new(3, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, a.pid, make_windows(1));
    apps.make_app_and_settle(&mut reactor, b.pid, make_windows(1));
    apps.make_app_and_settle(&mut reactor, c.pid, make_windows(1));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Bsp,
    });
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::WindowServerFocusChanged(c, space, None));

    let mut previous: Option<focus::FocusAuthority> = None;
    let mut first = None;
    let mut visited = Vec::new();
    for _ in 0..4 {
        reactor.handle_test_layout_command(LayoutCommand::NextWindow);
        let selected = reactor.layout_manager.layout_engine.selected_window(space).unwrap();
        let requests = apps.requests();
        let Some((window, authority)) = requests.iter().find_map(|request| match request {
            Request::Focus(window, authority, _) => Some((*window, authority.clone())),
            _ => None,
        }) else {
            panic!("focus must dispatch without an activation acknowledgement: {requests:?}");
        };
        assert_eq!(window, selected);
        assert!(authority.is_current());
        if let Some(old) = previous.replace(authority.clone()) {
            assert!(!old.is_current());
            assert!(
                !old.try_issue(),
                "queued native work must skip a superseded intent"
            );
        }
        if visited.is_empty() {
            assert!(authority.try_issue());
            first = Some((window, authority.generation));
        }
        visited.push(window);
    }
    assert_eq!(visited[0], visited[3]);
    assert_ne!(visited[0], visited[1]);
    assert_ne!(visited[1], visited[2]);
    assert_ne!(visited[2], visited[0]);

    let (target, stale_generation) = first.unwrap();
    reactor.handle_event(Event::FocusExecuted(
        target,
        stale_generation,
        focus::FocusExecution::AlreadyFocused,
    ));
    let latest = previous.unwrap();
    assert!(
        latest.is_current(),
        "an old success for the same window must not retire the latest request"
    );

    // Issue an intermediate native mutation before superseding it with the final target.
    reactor.handle_test_layout_command(LayoutCommand::NextWindow);
    let requests = apps.requests();
    let stale = requests
        .iter()
        .find_map(|request| match request {
            Request::Focus(window, authority, _) => Some((*window, authority)),
            _ => None,
        })
        .unwrap();
    assert!(stale.1.try_issue());
    reactor.handle_test_layout_command(LayoutCommand::PrevWindow);
    let final_requests = apps.requests();
    let current = final_requests
        .iter()
        .find_map(|request| match request {
            Request::Focus(window, authority, _) if *window == target => Some(authority),
            _ => None,
        })
        .unwrap();

    reactor.handle_event(Event::WindowServerFocusChanged(stale.0, space, None));
    assert_eq!(
        reactor.layout_manager.layout_engine.selected_window(space),
        Some(target)
    );
    assert!(current.try_issue());
    reactor.handle_event(Event::WindowServerFocusChanged(target, space, None));
    assert!(
        current.is_current(),
        "native focus cannot interrupt its own operation"
    );
    reactor.handle_event(Event::WindowServerFocusChanged(stale.0, space, None));
    assert!(apps.requests().is_empty(), "repair must wait for execution");
    reactor.handle_event(Event::ApplicationGloballyActivated(target.pid));
    apps.requests();
    reactor.handle_event(Event::ApplicationActivated(target.pid, Quiet::No));
    reactor.handle_event(Event::FocusExecuted(
        target,
        current.generation,
        focus::FocusExecution::Issued,
    ));
    let repair = apps.requests();
    let [Request::Focus(window, repair_authority, _)] = repair.as_slice() else {
        panic!("expected one repair for the late native mutation: {repair:?}");
    };
    assert_eq!(*window, target);
    assert!(repair_authority.try_issue());
    reactor.handle_event(Event::WindowServerFocusChanged(stale.0, space, None));
    assert!(
        apps.requests().is_empty(),
        "a repair must stay bounded to one attempt"
    );

    reactor.handle_event(Event::FocusInput);
    reactor.handle_event(Event::WindowServerFocusChanged(stale.0, space, None));
    assert_eq!(
        reactor.layout_manager.layout_engine.selected_window(space),
        Some(stale.0)
    );
    assert!(!repair_authority.is_current());
}

#[test]
fn workspace_switch_waits_for_focus_verification_before_retrying() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let source = WindowId::new(1, 1);
    let target = WindowId::new(1, 2);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(target.idx.get()),
    });
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::ApplicationGloballyActivated(source.pid));
    reactor.handle_event(Event::WindowServerFocusChanged(source, space, None));
    apps.requests();

    let (verify_tx, mut verify_rx) = actor::channel();
    reactor.window_notify_tx = Some(verify_tx);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    let requests = apps.requests();
    let authority = requests
        .iter()
        .find_map(|request| match request {
            Request::Focus(window, authority, focus::FocusMode::NativeFirst)
                if *window == target =>
            {
                Some(authority)
            }
            _ => None,
        })
        .expect("the workspace switch must focus the destination window");
    assert!(authority.try_issue());

    let during_handoff = Instant::now();
    reactor.handle_event(Event::FocusExecuted(
        target,
        authority.generation,
        focus::FocusExecution::NativeOnly,
    ));
    let (_, VerifyFocus(destination, verification)) = verify_rx.try_recv().unwrap() else {
        panic!("expected a focus verification request");
    };
    // The resolver can still deliver a sample from before the focus operation
    // finished, while the destination verification is queued.
    reactor.handle_event(Event::WindowServerFocusChanged(
        source,
        space,
        Some(during_handoff),
    ));
    assert!(
        !apps.requests().iter().any(|request| matches!(request, Request::Focus(..))),
        "a pre-verification sample must not raise the destination again"
    );

    reactor.handle_event(Event::FocusVerified(
        verification.generation,
        destination,
        Some(target),
        Instant::now(),
    ));
    assert!(reactor.focus.pending().is_none());
    assert_eq!(reactor.main_window(), Some(target));
    assert!(!apps.requests().iter().any(|request| matches!(request, Request::Focus(..))));
}

#[test]
fn already_focused_target_uses_destination_sample_or_expires() {
    let (mut apps, mut reactor) = test_context();
    let (verify_tx, mut verify_rx) = actor::channel();
    reactor.window_notify_tx = Some(verify_tx);
    let space = SpaceId::new(1);
    let window = WindowId::new(1, 1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    reactor.handle_event(Event::ApplicationGloballyActivated(window.pid));
    reactor.handle_event(Event::WindowServerFocusChanged(window, space, None));
    apps.requests();

    for resolves in [true, false] {
        reactor.commit_test(|reactor, changes| reactor.stage_focus(changes, window));
        let requests = apps.requests();
        let authority = requests
            .iter()
            .find_map(|request| match request {
                Request::Focus(target, authority, focus::FocusMode::AlreadyFocused)
                    if *target == window =>
                {
                    Some(authority)
                }
                _ => None,
            })
            .expect("cached native focus should avoid issuing another raise");
        reactor.handle_event(Event::FocusExecuted(
            window,
            authority.generation,
            focus::FocusExecution::AlreadyFocused,
        ));
        let (_, VerifyFocus(destination, verification)) = verify_rx.try_recv().unwrap() else {
            panic!("execution without a native notification must request verification");
        };
        assert_eq!(destination, space);
        assert_eq!(verification.generation, authority.generation);
        assert!(reactor.focus.pending().is_some());

        if resolves {
            reactor.handle_event(Event::FocusVerified(
                verification.generation,
                destination,
                Some(window),
                Instant::now(),
            ));
        } else {
            reactor.expire_focus(reactor.focus.deadline().unwrap());
        }
        assert!(reactor.focus.pending().is_none());
        assert!(!authority.is_current());
        assert!(reactor.focus.deadline().is_none());
        assert!(apps.requests().is_empty());
    }
}

#[test]
fn missing_focus_target_refreshes_inventory_without_replaying_focus() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let frame = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    apps.make_app_and_settle_on_screen(&mut reactor, frame, space, 1, make_windows(2));
    let window = WindowId::new(1, 2);
    reactor.commit_test(|reactor, changes| reactor.stage_focus(changes, window));
    let requests = apps.requests();
    let generation = requests
        .iter()
        .find_map(|request| match request {
            Request::Focus(target, authority, _) if *target == window => Some(authority.generation),
            _ => None,
        })
        .unwrap();
    reactor.handle_event(Event::FocusExecuted(
        window,
        generation,
        focus::FocusExecution::Missing,
    ));
    let requests = apps.requests();
    assert!(
        requests
            .iter()
            .any(|request| matches!(request, Request::RefreshWindowInventory(_)))
    );
    for event in apps.simulate_events_for_requests(requests) {
        reactor.handle_event(event);
    }
    assert!(!apps.requests().iter().any(|request| matches!(request, Request::Focus(..))));
    reactor.handle_event(Event::ApplicationGloballyActivated(window.pid));
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        window.pid,
        Some(window),
        Quiet::No,
    ));
    reactor.handle_event(Event::ApplicationActivated(window.pid, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.selected_window(space),
        Some(window)
    );
}

#[test]
fn stacking_dispatches_before_final_focus() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    apps.requests();

    let back = WindowId::new(1, 1);
    let front = WindowId::new(1, 2);
    let selected = WindowId::new(2, 1);
    reactor.commit_test(|reactor, changes| {
        reactor.stage_raise(changes, vec![back, front], Some((selected, None)), Quiet::No);
    });
    let requests = apps.requests();
    let [Request::Stack(windows, authority)] = requests.as_slice() else {
        panic!("expected stacking before final focus: {requests:?}");
    };
    assert_eq!(windows, &[back, front]);
    reactor.handle_event(Event::StackFinished(authority.generation));
    assert!(
        matches!(apps.requests().as_slice(), [Request::Focus(window, _, _)] if *window == selected)
    );

    reactor.commit_test(|reactor, changes| {
        reactor.stage_raise(changes, vec![back, front], Some((selected, None)), Quiet::No);
    });
    let requests = apps.requests();
    let [Request::Stack(_, blocked)] = requests.as_slice() else {
        panic!("expected an outstanding stacking batch: {requests:?}");
    };
    assert!(blocked.try_issue());
    reactor.commit_test(|reactor, changes| reactor.stage_focus(changes, front));
    assert!(!blocked.is_current());
    assert!(
        matches!(apps.requests().as_slice(), [Request::Focus(window, _, _)] if *window == front)
    );
    reactor.handle_event(Event::StackFinished(blocked.generation));
    assert!(apps.requests().is_empty());

    // The focused window is raised last within its own batch.
    reactor.commit_test(|reactor, changes| {
        reactor.stage_raise(changes, vec![front, back], Some((front, None)), Quiet::No);
    });
    let requests = apps.requests();
    let [Request::Stack(windows, same_pid)] = requests.as_slice() else {
        panic!("expected same-PID stacking batch: {requests:?}");
    };
    assert_eq!(windows, &[back, front]);
    reactor.handle_event(Event::StackFinished(same_pid.generation));
    assert!(
        matches!(apps.requests().as_slice(), [Request::Focus(window, _, _)] if *window == front)
    );
}

#[test]
fn rapid_stack_bsp_round_trip_never_raises_the_hidden_sibling() {
    let (mut apps, mut reactor) = test_context();
    let (tx, _rx) = animation::AnimationSender::channel();
    reactor.animation_tx = Some(tx);
    reactor.config.settings.animate = true;
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1600., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    set_layout_mode(&mut reactor, LayoutMode::Bsp);
    apps.simulate_until_quiet(&mut reactor);

    let focused = reactor.layout_manager.layout_engine.selected_window(space).unwrap();
    reactor.handle_event(Event::ApplicationGloballyActivated(focused.pid));
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        focused.pid,
        Some(focused),
        Quiet::No,
    ));
    apps.requests();

    // The second command arrives before the first transition settles.
    for mode in [LayoutMode::Stack, LayoutMode::Bsp] {
        set_layout_mode(&mut reactor, mode);
        let requests = apps.requests();
        assert!(
            !requests.iter().any(|request| {
                matches!(request, Request::Stack(windows, _) if windows.iter().any(|w| *w != focused))
            }),
            "{mode:?} raised the hidden sibling: {requests:?}"
        );
    }
}

fn set_layout_mode(reactor: &mut Reactor, mode: LayoutMode) {
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout { workspace: None, mode });
}

#[test]
fn singleton_raise_is_skipped_only_when_nothing_can_be_above_the_window() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    let window = WindowId::new(1, 1);
    let sibling = WindowId::new(1, 2);
    let focus = |reactor: &mut Reactor, window: WindowId| {
        reactor.handle_event(Event::ApplicationGloballyActivated(window.pid));
        reactor.handle_event(Event::WindowServerFocusChanged(window, space, None));
    };
    let raises = |apps: &mut Apps, reactor: &mut Reactor| {
        apps.requests();
        reactor.commit_test(|reactor, changes| {
            reactor.stage_raise(changes, vec![window], None, Quiet::No);
        });
        apps.requests()
            .iter()
            .any(|request| matches!(request, Request::Stack(windows, _) if windows == &[window]))
    };

    focus(&mut reactor, window);
    assert!(!raises(&mut apps, &mut reactor));

    // Another app is frontmost.
    reactor.handle_event(Event::ApplicationGloballyActivated(2));
    assert!(raises(&mut apps, &mut reactor));

    // A floating window may sit above it.
    focus(&mut reactor, sibling);
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    focus(&mut reactor, window);
    reactor.focus_input();
    assert!(raises(&mut apps, &mut reactor));
}

#[test]
fn bsp_to_stack_then_fullscreen_before_settle_completes_deferred_sibling() {
    let (mut apps, mut reactor) = test_context();
    let (sender, receiver) = animation::AnimationSender::channel();
    reactor.animation_tx = Some(sender);
    reactor.config.settings.animate = true;
    reactor.config.settings.animation_easing = crate::common::config::AnimationEasing::Spring;
    reactor.config.settings.layout.stack.stack_offset = 12.0;
    reactor.config.settings.layout.stack.default_orientation =
        crate::common::config::StackDefaultOrientation::Horizontal;
    reactor.config.settings.ui.stack_line.enabled = false;
    reactor
        .layout_manager
        .layout_engine
        .set_layout_settings(&reactor.config.settings.layout);

    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1600., 1000.));
    let space = SpaceId::new(1);
    let mut presenter = animation::AnimationManager::new();
    let mut now = Instant::now();
    let mut run = |apps: &mut Apps, reactor: &mut Reactor, ticks: u32| {
        for _ in 0..ticks {
            for message in receiver.commands.try_iter() {
                presenter.handle_message(message);
            }
            now += Duration::from_millis(16);
            presenter.tick_at(now);
            apps.simulate_until_quiet(reactor);
        }
    };
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    set_layout_mode(&mut reactor, LayoutMode::Bsp);
    run(&mut apps, &mut reactor, 40);

    let mut windows = [WindowId::new(1, 1), WindowId::new(1, 2)];
    windows
        .sort_by(|a, b| apps.windows[a].frame.origin.x.total_cmp(&apps.windows[b].frame.origin.x));
    let [front, back] = windows;
    reactor.handle_event(Event::ApplicationGloballyActivated(front.pid));
    reactor.handle_event(Event::WindowServerFocusChanged(front, space, None));
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        front.pid,
        Some(front),
        Quiet::No,
    ));
    apps.requests();

    set_layout_mode(&mut reactor, LayoutMode::Stack);
    run(&mut apps, &mut reactor, 2);
    assert_eq!(apps.windows[&back].frame.origin.x, 800.0, "sibling should wait");
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    run(&mut apps, &mut reactor, 80);

    let stacked = CGRect::new(CGPoint::new(12.0, 0.0), CGSize::new(1588.0, 1000.0));
    for (window, frame) in [(front, screen), (back, stacked)] {
        assert_eq!(apps.windows[&window].frame, frame);
        assert_eq!(reactor.windows.window(window).unwrap().frame_monotonic, frame);
    }
}

#[test]
fn move_and_follow_retiles_the_source_before_parking_it() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Bsp,
    });
    apps.simulate_until_quiet(&mut reactor);
    let a = WindowId::new(1, 1);
    let b = WindowId::new(1, 2);
    // C already lives at the destination.
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(3),
    });
    apps.simulate_until_quiet(&mut reactor);
    let before = apps.windows[&a].frame;
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: true,
        window_id: Some(2),
    });
    apps.simulate_until_quiet(&mut reactor);
    let spaces = reactor.query_workspaces(Some(space));
    assert!(spaces[1].is_active);
    let parked = apps.windows[&a].frame;
    assert!(parked.intersection(&screen).size.width <= 1.);
    assert!(apps.windows[&b].frame.intersection(&screen).size.width > 1.);
    assert!(
        parked.size != before.size,
        "source window kept its old tile: {parked:?}"
    );
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    let requests = apps.requests();
    assert!(requests.iter().any(|request| {
        matches!(request, Request::SetWindowFrames(frames, _, crate::actor::app::FrameMode::Position, ..)
            if frames.iter().any(|(window, _)| *window == a))
    }));
    apps.simulate_events_for_requests(requests);
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(parked.size, apps.windows[&a].frame.size);
}

#[test]
fn inactive_workspaces_keep_floating_and_unchanged_tile_sizes() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(2));
    let floating = WindowId::new(2, 1);
    let tiled = WindowId::new(2, 2);
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, floating));
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    apps.simulate_until_quiet(&mut reactor);
    let floating_size = apps.windows[&floating].frame.size;

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    // Model an app reporting a different size after an AX write.
    let mut observed = apps.windows[&tiled].frame;
    observed.size.width -= 40.;
    apps.windows.get_mut(&tiled).unwrap().frame = observed;
    reactor.windows.window_mut(tiled).unwrap().frame_monotonic = observed;
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(apps.windows[&floating].frame.size, floating_size);
    assert_eq!(apps.windows[&tiled].frame.size, observed.size);

    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: Some(1),
        mode: LayoutMode::Floating,
    });
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(apps.windows[&floating].frame.size, floating_size);
    assert_eq!(apps.windows[&tiled].frame.size, observed.size);
}

#[test]
fn closing_a_parked_scrolling_row_retiles_the_remaining_row() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    let a = WindowId::new(1, 1);
    let b = WindowId::new(1, 2);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, a));
    reactor.handle_test_layout_command(LayoutCommand::JoinWindow(Direction::Right));
    apps.simulate_until_quiet(&mut reactor);

    let before = apps.windows[&a].frame;
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::WindowDestroyed(b));
    apps.simulate_until_quiet(&mut reactor);
    let parked = apps.windows[&a].frame;
    assert!(parked.intersection(&screen).size.width <= 1.);
    assert!(parked.size.height > before.size.height);
    assert_eq!(parked.size.width, before.size.width);

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(apps.windows[&a].frame.size, parked.size);
}

#[test]
fn workspace_switch_batches_all_window_positions_with_eui_enabled() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let _ = apps.requests();

    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(2),
    });
    apps.simulate_until_quiet(&mut reactor);
    let _ = apps.requests();

    let before = reactor.layout_calculations.len();
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    assert_eq!(reactor.layout_calculations.len() - before, 1);

    let requests = apps.requests();
    assert!(
        requests.iter().any(|req| {
            matches!(
                req,
                Request::SetWindowFrames(positions, _, crate::actor::app::FrameMode::Position, true, _)
                    if positions.iter().any(|(wid, _)| *wid == WindowId::new(1, 1))
            )
        }),
        "expected a position-only workspace-switch batch with eui enabled: {requests:?}"
    );
}

#[test]
fn non_workspace_instant_layout_keeps_full_frame_batch() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let _ = apps.requests();

    let target = CGRect::new(CGPoint::new(25., 30.), CGSize::new(700., 650.));
    assert!({
        let bounds = super::animation::scrolling_bounds(&reactor, space);
        super::animation::AnimationManager::apply_layout(
            &mut reactor,
            space,
            &[(wid, target)],
            Presentation::Instant,
            None,
            bounds,
        )
    });

    let requests = apps.requests();
    assert!(
        requests.iter().any(|request| matches!(
            request,
            Request::SetWindowFrames(frames, _, crate::actor::app::FrameMode::Full, true, _)
                if frames.as_slice() == [(wid, target)]
        )),
        "ordinary instant layouts must retain full-frame writes: {requests:?}"
    );
    assert!(
        requests.iter().all(|request| !matches!(
            request,
            Request::SetWindowFrames(_, _, crate::actor::app::FrameMode::Position, _, _)
        )),
        "the workspace-switch-only request escaped into an ordinary instant layout: {requests:?}"
    );
}

#[test]
fn workspace_switch_layout_falls_back_to_full_frames_for_size_changes() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let _ = apps.requests();

    let target = CGRect::new(CGPoint::new(25., 30.), CGSize::new(700., 650.));
    assert!({
        let bounds = super::animation::scrolling_bounds(&reactor, space);
        super::animation::AnimationManager::apply_layout(
            &mut reactor,
            space,
            &[(wid, target)],
            Presentation::WorkspaceSwitch,
            None,
            bounds,
        )
    });

    let requests = apps.requests();
    assert!(
        requests.iter().any(|request| matches!(
            request,
            Request::SetWindowFrames(frames, _, crate::actor::app::FrameMode::Full, true, _)
                if frames.as_slice() == [(wid, target)]
        )),
        "workspace layouts with size changes must retain full-frame writes: {requests:?}"
    );
    assert!(
        requests.iter().all(|request| !matches!(
            request,
            Request::SetWindowFrames(_, _, crate::actor::app::FrameMode::Position, _, _)
        )),
        "a size-changing workspace layout must not use position-only writes: {requests:?}"
    );
}

#[test]
fn app_rescue_after_clamped_hide_is_hidden_again() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    let workspaces = reactor.test_workspace_ids(space);
    assert!(reactor.set_test_active_workspace(space, workspaces[1]));
    assert!(reactor.assign_test_window_to_workspace(space, wid, workspaces[0]));
    let _ = apps.requests();
    assert!(reactor.arrange_test(true, None));
    let write = reactor.window_tx_store.get(&wsid).unwrap();
    let hidden_target = write.target().unwrap();
    let txid = write.txid;
    let _ = apps.requests();
    let clamped = CGRect::new(
        CGPoint::new(hidden_target.origin.x, hidden_target.origin.y - 41.),
        hidden_target.size,
    );
    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        clamped,
        Some(txid),
        Requested(true),
        Some(MouseState::Up),
    ));
    assert_eq!(
        reactor.layout_calculations.len(),
        before,
        "clamping must not cause a retry loop"
    );
    assert!(apps.requests().is_empty());

    let corrected = CGRect::new(
        CGPoint::new(clamped.origin.x - 0.5, clamped.origin.y - 30.),
        clamped.size,
    );
    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        corrected,
        Some(txid),
        Requested(false),
        Some(MouseState::Up),
    ));
    reactor.arrange_test(true, None);
    assert_eq!(reactor.windows.window(wid).unwrap().frame_monotonic, corrected);
    assert!(
        apps.requests().is_empty(),
        "a correction along the edge must stay parked"
    );

    reactor.handle_event(Event::WindowFrameChanged(
        wid,
        CGRect::new(CGPoint::new(10., 48.), hidden_target.size),
        Some(txid),
        Requested(false),
        Some(MouseState::Up),
    ));
    let requests = apps.requests();
    assert!(
        requests.iter().any(|req| matches!(req,
            Request::SetWindowFrames(frames, _, _, _, _)
                if frames.iter().any(|(id, frame)| *id == wid && frame.same_as(hidden_target))
        )),
        "an app moving its parked window back on screen must trigger another hide: {requests:?}"
    );
    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(workspaces[0])
    );
}

#[test]
fn topology_change_clears_stale_pending_hide_target_before_next_workspace_layout() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let _ = apps.requests();

    let wsid = reactor.test_window_server_id(wid);
    let workspaces = reactor.test_workspace_ids(space);
    let hidden_workspace = workspaces[0];
    let active_workspace = workspaces[1];

    assert!(reactor.set_test_active_workspace(space, active_workspace));
    assert!(reactor.assign_test_window_to_workspace(space, wid, hidden_workspace));

    if let Some(window) = reactor.windows.window_mut(wid) {
        window.frame_monotonic = CGRect::new(CGPoint::new(200.0, 200.0), CGSize::new(400.0, 400.0));
    }

    let gaps = reactor.config.settings.layout.gaps.clone();
    let hidden_target = reactor
        .layout_manager
        .layout_engine
        .calculate_layout_with_virtual_workspaces(
            &reactor.windows,
            space,
            screen,
            &gaps,
            Default::default(),
            |query_wid| reactor.windows.window(query_wid).map(|window| window.frame_monotonic),
            &[screen],
        )
        .into_iter()
        .find(|(layout_wid, _)| *layout_wid == wid)
        .map(|(_, frame)| frame)
        .expect("inactive-workspace window should still be laid out to a hidden position");

    let txid = reactor.window_tx_store.begin(wsid, None);
    reactor.window_tx_store.insert(wsid, txid, hidden_target);

    assert!(!reactor.arrange_test(true, None));
    assert!(
        apps.requests().is_empty(),
        "a stale pending target suppresses the hide write before topology invalidation"
    );

    reactor.handle_event(space_state_event_with(
        vec![screen],
        vec![Some(space)],
        |state| {
            state.display_set_changed = true;
            state.active_window_spaces.insert(wsid, space);
        },
    ));
    let requests = apps.requests();
    assert!(
        requests.iter().any(|req| {
            matches!(req,
                Request::SetWindowFrames(frames, _, crate::actor::app::FrameMode::Full, true, _)
                    if frames.iter().any(|(req_wid, frame)| *req_wid == wid && frame.same_as(hidden_target))
            )
        }),
        "topology invalidation must resend the hidden-window frame write instead of treating the stale target as still pending: {requests:?}"
    );
}

#[test]
fn refreshing_hidden_window_does_not_steal_focus_across_displays() {
    for mouse_focus in [true, false] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let left_space = SpaceId::new(1);
        let right_space = SpaceId::new(2);
        let left = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
        reactor.handle_event(space_state_event(vec![left, right], vec![
            Some(left_space),
            Some(right_space),
        ]));
        apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
        let mut right_windows = make_windows(1);
        right_windows[0].frame.origin = CGPoint::new(1100., 100.);
        apps.make_app_and_settle(&mut reactor, 2, right_windows);

        let hidden = WindowId::new(1, 2);
        let destination = WindowId::new(2, 1);
        let inactive_workspace = reactor.test_workspace(left_space, 1);
        assert!(reactor.assign_test_window_to_workspace(left_space, hidden, inactive_workspace));
        reactor.handle_event(Event::ApplicationGloballyActivated(1));
        reactor.handle_event(Event::WindowServerFocusChanged(
            WindowId::new(1, 1),
            left_space,
            None,
        ));
        reactor.config.settings.mouse_follows_focus = true;
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.focus_plans = Some(raise_tx);

        if mouse_focus {
            reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(destination)));
        } else {
            reactor.handle_event(focus_display_command(DisplaySelector::Direction(
                Direction::Right,
            )));
        }
        let request = next_raise(&mut raise_rx);
        assert_eq!(request.pointer, mouse_focus);
        assert_eq!(request.focus_window.map(|(wid, _)| wid), Some(destination));
        assert!(raise_rx.try_recv().is_err());
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(destination, right_space, None));

        // A complete native snapshot includes windows parked on inactive virtual
        // workspaces, and must not turn their membership refresh into a focus request.
        let mut snapshot = reactor.space_state.clone();
        snapshot.membership_complete = true;
        snapshot.active_window_spaces = [
            (reactor.test_window_server_id(WindowId::new(1, 1)), left_space),
            (reactor.test_window_server_id(hidden), left_space),
            (reactor.test_window_server_id(destination), right_space),
        ]
        .into_iter()
        .collect();
        reactor.handle_event(Event::SpaceStateChanged(snapshot));

        let requests: Vec<_> = std::iter::from_fn(|| raise_rx.try_recv().ok()).collect();
        assert!(
            requests.is_empty(),
            "refreshing an unfocused hidden window must not raise or warp back to its display: {requests:?}"
        );
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(destination)
        );

        // The same refresh must still repair focus when the hidden window itself
        // is native focus, rather than an unrelated inventory entry.
        reactor.handle_event(Event::FocusInput);
        reactor.handle_event(Event::ApplicationGloballyActivated(1));
        reactor.handle_event(Event::WindowServerFocusChanged(hidden, left_space, None));
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(left_space, hidden));
        let request = next_raise(&mut raise_rx);
        assert_eq!(
            request.focus_window.map(|(wid, _)| wid),
            Some(WindowId::new(1, 1))
        );
    }
}

#[test]
fn move_and_follow_focuses_the_survivor_on_the_native_destination() {
    let (mut apps, mut reactor, a, b) = two_displays(shared_settings());
    let moving = WindowId::new(1, 1);
    let visible = WindowId::new(2, 1);
    let mut destination_window = make_window(1);
    destination_window.frame.origin.x += shared_right().origin.x;
    apps.make_app_and_settle(&mut reactor, visible.pid, vec![destination_window]);
    let target_name = "Follow destination".to_owned();
    let target = reactor
        .layout_manager
        .layout_engine
        .workspaces_mut()
        .create_workspace(b, Some(target_name.clone()))
        .unwrap();
    let selector = WorkspaceSelector::Name(target_name);
    reactor.handle_test_workspace_command(b, &LayoutCommand::MoveWindowToWorkspace {
        workspace: selector.clone(),
        follow: false,
        window_id: Some(visible.idx.get()),
    });
    assert_eq!(reactor.windows.workspace_for_window(visible), Some(target));
    reactor.mark_test_window_visible_in_space(reactor.test_window_server_id(moving), a);
    reactor.mark_test_window_visible_in_space(reactor.test_window_server_id(visible), b);
    let (tx, mut raises) = actor::channel();
    reactor.focus_plans = Some(tx);

    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: selector,
        follow: true,
        window_id: Some(moving.idx.get()),
    });

    assert_eq!(reactor.windows.workspace_for_window(moving), Some(target));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(b),
        Some(target)
    );
    assert_eq!(
        reactor.best_space_for_window_id(moving),
        Some(a),
        "native move is still pending"
    );
    let request = next_raise(&mut raises);
    assert_eq!(request.focus_window.map(|(window, _)| window), Some(visible));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(visible)
    );
    assert!(raises.try_recv().is_err());
}

#[test]
fn explicit_workspace_focus_supersedes_removal_refocus_through_native_ack() {
    let (_apps, mut reactor, a, b) = two_displays(Default::default());
    let departing = WindowId::new(1, 1);
    let selected = WindowId::new(1, 3);
    for (window, space, frame) in [
        (WindowId::new(1, 2), a, shared_left()),
        (selected, b, shared_right()),
    ] {
        reactor.add_test_window(
            window,
            WindowServerId::new(10000 + window.idx.get()),
            Some(space),
            frame,
        );
        reactor.assign_test_window_to_active_workspace(space, window);
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, window));
    }
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(departing)
    );
    let (tx, mut raises) = actor::channel();
    reactor.focus_plans = Some(tx);

    reactor.commit_test(|reactor, changes| {
        reactor.dispatch(Event::WindowDestroyed(departing), changes).unwrap();
        reactor.dispatch_layout_command(
            changes,
            LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(1),
                follow: true,
                window_id: Some(selected.idx.get()),
            },
            Some(b),
            false,
        );
    });

    let request = next_raise(&mut raises);
    assert_eq!(request.focus_window.map(|(window, _)| window), Some(selected));
    assert!(raises.try_recv().is_err());

    reactor.handle_event(Event::WindowServerFocusChanged(selected, b, None));

    assert!(
        raises.try_recv().is_err(),
        "native acknowledgement replayed the removal fallback"
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(selected)
    );
}

#[test]
fn pending_removal_refocus_during_auto_switch_uses_workspace_selection() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000.0, 1000.0))],
        vec![Some(space)],
    ));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
    let window = WindowId::new(1, 1);
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, window));
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.focus_plans = Some(raise_tx);
    reactor.refocus_state = RefocusState::Pending(space);
    reactor
        .workspace_switch_manager
        .start_workspace_switch(space, WorkspaceSwitchOrigin::Auto);

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_layout_response(changes, layout::EventResponse::default(), None)
    });

    let request = next_raise(&mut raise_rx);
    assert_eq!(request.focus_window.map(|(wid, _)| wid), Some(window));
    assert!(raise_rx.try_recv().is_err());

    // A queued fallback can finish after a subsequent workspace switch. Its
    // activation belongs to Rift and must not take the user back again.
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_event(Event::ApplicationGloballyActivated(window.pid));
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        window.pid,
        Some(window),
        Quiet::Yes,
    ));
    reactor.handle_event(Event::ApplicationActivated(window.pid, request.focus_quiet));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
}

#[test]
fn empty_layout_response_during_auto_switch_does_not_refocus_cursor() {
    let mut reactor = test_reactor();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000.0, 1000.0))],
        vec![Some(space)],
    ));
    let (input_tx, mut input_rx) = actor::channel();
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);
    reactor.focus_plans = Some(raise_tx);
    reactor.config.settings.mouse_follows_focus = true;
    reactor
        .workspace_switch_manager
        .start_workspace_switch(space, WorkspaceSwitchOrigin::Auto);

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_layout_response(changes, layout::EventResponse::default(), None)
    });

    assert!(
        input_rx.try_recv().is_err(),
        "an observational response must not warp the cursor"
    );
    assert!(
        raise_rx.try_recv().is_err(),
        "an observational response must not steal focus"
    );
}

#[test]
fn auto_workspace_switch_follows_activated_window_when_same_app_is_visible_elsewhere() {
    let (mut apps, mut reactor) = test_context();
    let (focus_tx, mut focus_rx) = actor::channel();
    reactor.focus_plans = Some(focus_tx);

    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let stale_focus = WindowId::new(1, 1);
    let activated = WindowId::new(2, 1);
    let same_app_visible = WindowId::new(2, 2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.handle_events(apps.make_app(1, make_windows(1)));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(2));

    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, stale_focus));
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: None,
    });
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, activated));
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: None,
    });
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, stale_focus));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    while focus_rx.try_recv().is_ok() {}

    assert!(
        reactor.layout_manager.layout_engine.workspaces().is_window_in_active_workspace(
            &reactor.windows,
            space,
            same_app_visible
        ),
        "another window from the activated app should remain visible on the current workspace"
    );
    // Native ordering is independent of AX minimization and workspace ownership.
    let wsid = reactor.test_window_server_id(activated);
    let assignment = reactor.windows.workspace_for_window(activated);
    for event in [
        Event::WindowServerUnhidden(wsid),
        Event::WindowServerHidden(wsid),
        Event::WindowServerHidden(wsid),
        Event::WindowServerUnhidden(wsid),
        Event::WindowServerHidden(wsid),
    ] {
        reactor.handle_event(event);
        assert!(!reactor.windows.is_temporarily_unavailable(activated));
        assert_eq!(reactor.windows.workspace_for_window(activated), assignment);
    }
    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_native_departure(
            changes,
            wsid,
            space,
            SpaceEventKind::User,
            topology_workflow::WindowServerDestroyedObservations {
                resolved_space: Some(space),

                ordered_in: Some(false),
                suitable: Some(true),
            },
        )
    });
    assert!(!reactor.windows.is_temporarily_unavailable(activated));
    let retired = reactor.windows.inventory_retirements(
        activated.pid,
        [same_app_visible],
        |_| false,
        |_, info| crate::model::window_store::InventoryWindowObservation {
            info,
            suitable: Some(true),
            ordered_in: Some(false),
        },
    );
    assert!(retired.is_empty());
    assert!(!reactor.windows.is_temporarily_unavailable(activated));
    // Drain the coalesced inventory request before testing activation itself.
    apps.requests();
    reactor.handle_event(Event::FocusInput);
    reactor.handle_event(Event::ApplicationGloballyDeactivated(activated.pid));
    reactor.handle_event(Event::ApplicationGloballyActivated(activated.pid));
    reactor.handle_event(Event::WindowServerFocusChanged(same_app_visible, space, None));
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        activated.pid,
        Some(activated),
        Quiet::No,
    ));
    assert_eq!(reactor.main_window(), Some(same_app_visible));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(0),
        "Carbon activation must wait for the app thread to resolve its AX focus"
    );
    let activation_requests = apps.requests();
    assert!(
        activation_requests
            .iter()
            .all(|request| !matches!(request, Request::RefreshWindowInventory(_))),
        "Carbon activation should not enumerate every AX window: {activation_requests:?}"
    );
    assert!(
        activation_requests.iter().any(
            |request| matches!(request, Request::ApplicationGloballyActivated(pid) if *pid == activated.pid)
        ),
        "Carbon activation should be reconciled on the app thread: {activation_requests:?}"
    );
    assert!(focus_rx.try_recv().is_err());

    // This is the resolved event emitted by the app thread after it refreshes
    // the current main window and applies quiet-activation bookkeeping.
    reactor.handle_event(Event::ApplicationActivated(activated.pid, Quiet::No));

    let requests = apps.requests();
    assert!(
        requests.iter().any(|request| match request {
            Request::SetWindowFrames(frames, _, _, _, _) =>
                frames.iter().any(|(wid, _)| *wid == activated),
            _ => false,
        }),
        "auto workspace switch should arrange the activated window immediately: {requests:?}"
    );

    let msg = focus_rx.try_recv().expect("Should have sent an event").1;
    match msg {
        FocusPlan { focus_window, focus_quiet, .. } => {
            assert_eq!(focus_window.map(|(wid, _)| wid), Some(activated));
            assert_eq!(focus_quiet, Quiet::Yes);
        }
    }
}

#[test]
fn same_app_native_focus_follows_window_to_workspace() {
    for mode in [LayoutMode::Traditional, LayoutMode::Scrolling] {
        for ax_first in [false, true] {
            let (mut apps, mut reactor) = test_context_with_workspace_count(2);
            let space = SpaceId::new(1);
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            let first = WindowId::new(2, 1);
            let second = WindowId::new(2, 2);
            apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 2, make_windows(2));
            reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                workspace: None,
                mode,
            });
            reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(1),
                follow: true,
                window_id: Some(second.idx.get()),
            });
            apps.simulate_until_quiet(&mut reactor);
            reactor.handle_event(Event::ApplicationMainWindowChanged(2, Some(second), Quiet::No));
            reactor.handle_event(Event::ApplicationGloballyActivated(second.pid));
            reactor.handle_event(Event::WindowServerFocusChanged(second, space, None));
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
                Some(1)
            );

            // Cmd+` changes native focus and AX main window without activating
            // the already-frontmost application again. Either event can arrive first.
            for window in [first, second] {
                let ax_event = Event::ApplicationMainWindowChanged(2, Some(window), Quiet::No);
                if ax_first {
                    reactor.handle_event(ax_event);
                    reactor.handle_event(Event::WindowServerFocusChanged(window, space, None));
                } else {
                    reactor.handle_event(Event::WindowServerFocusChanged(window, space, None));
                    reactor.handle_event(ax_event);
                }
                apps.simulate_until_quiet(&mut reactor);
                assert_eq!(
                    reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
                    Some(if window == first { 0 } else { 1 }),
                    "native focus must reveal {window:?} ({mode:?}, ax_first={ax_first})"
                );
                assert_eq!(
                    reactor.layout_manager.layout_engine.focused_window(),
                    Some(window)
                );
                assert!(screen.contains_rect(apps.windows[&window].frame));

                let updates = reactor.layout_calculations.len();
                reactor.handle_event(Event::WindowServerFocusChanged(window, space, None));
                assert_eq!(
                    reactor.layout_calculations.len(),
                    updates,
                    "duplicate focus must not arrange"
                );
                assert!(apps.requests().is_empty());
            }
        }
    }
}

#[test]
fn same_app_native_focus_respects_auto_switch_guards() {
    for guard in [
        "blacklist",
        "setting_off",
        "wake",
        "manual",
        "auto",
        "pending",
        "unmanaged",
        "disabled",
        "duplicate",
    ] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let visible = WindowId::new(2, 1);
        let hidden = if guard == "duplicate" {
            visible
        } else {
            WindowId::new(2, 2)
        };
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 2, make_windows(2));
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(visible, space, None));
        apps.simulate_until_quiet(&mut reactor);
        let workspace = reactor.test_workspace(space, 1);
        assert!(reactor.assign_test_window_to_workspace(space, hidden, workspace));
        match guard {
            "blacklist" => reactor.config.settings.auto_focus_blacklist.push("com.testapp2".into()),
            "setting_off" => reactor.config.settings.auto_switch_workspace_on_activation = false,
            "wake" => reactor.handle_event(Event::SystemWoke),
            "manual" | "auto" => {
                reactor.workspace_switch_manager.start_workspace_switch(
                    space,
                    if guard == "manual" {
                        WorkspaceSwitchOrigin::Manual
                    } else {
                        WorkspaceSwitchOrigin::Auto
                    },
                );
                if guard == "manual" {
                    // The manual guard also covers the interval after the
                    // native switch completes but before its focus settles.
                    reactor.workspace_switch_manager.active_workspace_switch = None;
                }
            }
            "pending" => {
                let wsid = WindowServerId::new(20_003);
                reactor.handle_event(Event::WindowServerAppeared(
                    wsid,
                    space,
                    SpaceEventKind::User,
                ));
                reactor.commit_test(|reactor, changes| {
                    reactor.update_partial_window_server_info(changes, vec![WindowServerInfo {
                        id: wsid,
                        pid: 2,
                        layer: 0,
                        frame: screen,
                        min_frame: CGSize::ZERO,
                        max_frame: CGSize::ZERO,
                        attributes: Default::default(),
                    }])
                });
                assert!(reactor.windows.has_pending_window_for_pid(2));
            }
            "unmanaged" => {
                let window = reactor.windows.window_mut(hidden).unwrap();
                window.is_manageable = false;
                window.manage_override = Some(false);
            }
            "disabled" => reactor.active_spaces.clear(),
            "duplicate" => {}
            _ => unreachable!(),
        }
        apps.requests();
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.focus_plans = Some(raise_tx);

        reactor.handle_event(Event::WindowServerFocusChanged(hidden, space, None));

        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(0),
            "native focus must respect {guard}"
        );
        assert!(
            raise_rx.try_recv().is_err(),
            "{guard} must not raise a hidden window"
        );
        assert!(
            apps.requests().is_empty(),
            "{guard} must not arrange hidden windows"
        );
    }
}

#[derive(Debug, PartialEq)]
struct ActivationOutcome {
    active_workspace: Option<u64>,
    focused: Option<WindowId>,
}

/// Window 1-1 is focused on the visible workspace and window 2-1, app 2's
/// only window, is on the hidden one. After user input delivered to `input`,
/// macOS activates app 2, as it does for the browser when a URL is opened.
fn activate_app_on_hidden_workspace(
    auto_switch: bool,
    input: impl IntoIterator<Item = InputTarget>,
) -> ActivationOutcome {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let visible = WindowId::new(1, 1);
    let hidden = WindowId::new(2, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 2, make_windows(1));
    let workspace = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, hidden, workspace));
    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    reactor.handle_event(Event::WindowServerFocusChanged(visible, space, None));
    reactor.handle_event(Event::ApplicationActivated(1, Quiet::No));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(visible)
    );
    reactor.config.settings.auto_switch_workspace_on_activation = auto_switch;
    let (focus_tx, mut focus_rx) = actor::channel();
    reactor.focus_plans = Some(focus_tx);

    for target in input {
        reactor.handle_event(Event::InputDelivered(target));
    }
    reactor.handle_event(Event::ApplicationGloballyActivated(2));
    reactor.handle_event(Event::WindowServerFocusChanged(hidden, space, None));
    reactor.handle_event(Event::ApplicationMainWindowChanged(2, Some(hidden), Quiet::No));
    reactor.handle_event(Event::ApplicationActivated(2, Quiet::No));

    ActivationOutcome {
        active_workspace: reactor
            .layout_manager
            .layout_engine
            .workspaces()
            .active_workspace_idx(space),
        focused: next_raise(&mut focus_rx).focus_window.map(|(wid, _)| wid),
    }
}

/// The hidden workspace became active and its window took focus.
fn followed() -> ActivationOutcome {
    ActivationOutcome {
        active_workspace: Some(1),
        focused: Some(WindowId::new(2, 1)),
    }
}

/// The visible workspace stayed active and its window got focus back.
fn stayed() -> ActivationOutcome {
    ActivationOutcome {
        active_workspace: Some(0),
        focused: Some(WindowId::new(1, 1)),
    }
}

/// App 1 owns the focused window; the Dock, a launcher or a notification is
/// any process without one.
const FOCUSED_APP: InputTarget = InputTarget::Process(1);
const SYSTEM_UI: InputTarget = InputTarget::Process(99);

#[test]
fn activation_follows_the_window_when_auto_switch_is_on() {
    assert_eq!(activate_app_on_hidden_workspace(true, [FOCUSED_APP]), followed());
}

#[test]
fn activation_without_input_returns_focus_to_the_visible_workspace() {
    assert_eq!(activate_app_on_hidden_workspace(false, []), stayed());
}

#[test]
fn activation_after_input_into_the_focused_app_returns_focus() {
    // A click on a link or Enter in a terminal opens the URL in a browser.
    assert_eq!(activate_app_on_hidden_workspace(false, [FOCUSED_APP]), stayed());
}

#[test]
fn cmd_tab_activation_follows_the_window() {
    assert_eq!(
        activate_app_on_hidden_workspace(false, [InputTarget::AppSwitcher]),
        followed()
    );
}

#[test]
fn activation_from_the_dock_or_a_launcher_follows_the_window() {
    assert_eq!(activate_app_on_hidden_workspace(false, [SYSTEM_UI]), followed());
}

#[test]
fn abandoned_cmd_tab_does_not_make_the_next_activation_a_switch() {
    // Escape closes the switcher and goes to the focused app.
    assert_eq!(
        activate_app_on_hidden_workspace(false, [InputTarget::AppSwitcher, FOCUSED_APP]),
        stayed()
    );
}

#[test]
fn successor_of_a_gone_window_does_not_switch_workspace() {
    for invalidated in [true, false] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let closed = WindowId::new(2, 1);
        let elsewhere = WindowId::new(2, 2);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 2, make_windows(2));
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(closed, space, None));
        apps.simulate_until_quiet(&mut reactor);
        let workspace = reactor.test_workspace(space, 1);
        assert!(reactor.assign_test_window_to_workspace(space, elsewhere, workspace));

        reactor.handle_event(if invalidated {
            Event::WindowInvalidated(closed, WindowInvalidationSource::StaleAxElement)
        } else {
            Event::WindowDestroyed(closed)
        });
        reactor.handle_event(Event::WindowServerFocusChanged(elsewhere, space, None));

        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(0),
            "invalidated: {invalidated}"
        );
    }
}

#[test]
fn auto_switch_rollback_lifecycle_on_activation_before_close() {
    #[derive(Clone, Copy, Debug)]
    enum Departure {
        NativeClose,
        AxDestroy,
        AxInvalidated,
        AppTerminated,
        Minimized,
        SameAppNativeFocus,
    }

    let _guard = DesktopFocusTestGuard::new(true);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    let focus_on = |apps: &mut Apps, reactor: &mut Reactor, wid: WindowId| {
        reactor.handle_event(Event::ApplicationGloballyActivated(wid.pid));
        apps.simulate_until_quiet(reactor);
        reactor.handle_event(Event::WindowServerFocusChanged(wid, space, None));
        apps.simulate_until_quiet(reactor);
    };

    // 1. All departure paths roll back, preserve history, focus desktop, suppress follow-ups,
    //    and still allow intentional switches after user input.
    for departure in [
        Departure::NativeClose,
        Departure::AxDestroy,
        Departure::AxInvalidated,
        Departure::AppTerminated,
        Departure::Minimized,
        Departure::SameAppNativeFocus,
    ] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(3);
        let [ws0, ws1, ws2] = [0, 1, 2].map(|i| reactor.test_workspace(space, i));
        let same_app = matches!(departure, Departure::SameAppNativeFocus);
        if same_app {
            apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 2, make_windows(2));
            apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 3, make_windows(1));
        } else {
            for pid in [1, 2, 3] {
                apps.make_app_and_settle_on_screen(
                    &mut reactor,
                    screen,
                    space,
                    pid,
                    make_windows(1),
                );
            }
        }
        let fallback = WindowId::new(if same_app { 2 } else { 1 }, 1);
        let closing = WindowId::new(2, if same_app { 2 } else { 1 });
        let safari = WindowId::new(3, 1);

        assert!(reactor.assign_test_window_to_workspace(space, fallback, ws0));
        assert!(reactor.assign_test_window_to_workspace(space, closing, ws1));
        assert!(reactor.assign_test_window_to_workspace(space, safari, ws2));

        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(2));
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
        apps.simulate_until_quiet(&mut reactor);
        focus_on(&mut apps, &mut reactor, closing);

        // User initiates close (Cmd+W/Cmd+Q); macOS activates fallback before closing disappears.
        reactor.handle_event(Event::KeyboardInput);
        if same_app {
            reactor.handle_event(Event::WindowServerFocusChanged(fallback, space, None));
        } else {
            reactor.handle_event(Event::ApplicationGloballyActivated(fallback.pid));
            apps.simulate_until_quiet(&mut reactor);
        }
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace(space),
            Some(ws0),
            "{departure:?}"
        );

        let closing_wsid = reactor.test_window_server_id(closing);
        window_server::TEST_DESKTOP_FOCUS_DISPLAYS.with(|d| d.borrow_mut().clear());
        reactor.handle_event(Event::WindowServerHidden(closing_wsid));
        match departure {
            Departure::NativeClose | Departure::SameAppNativeFocus => {
                reactor.handle_event(Event::WindowClosed(closing_wsid));
            }
            Departure::AxDestroy => reactor.handle_event(Event::WindowDestroyed(closing)),
            Departure::AxInvalidated => reactor.handle_event(Event::WindowInvalidated(
                closing,
                WindowInvalidationSource::AxDestroyedNotification,
            )),
            Departure::AppTerminated => {
                reactor.handle_event(Event::ApplicationThreadTerminated(closing.pid));
            }
            Departure::Minimized => reactor.handle_event(Event::WindowMinimized(closing)),
        }

        let ws = reactor.layout_manager.layout_engine.workspaces();
        assert_eq!(ws.active_workspace(space), Some(ws1), "{departure:?}");
        assert_eq!(ws.last_workspace(space), Some(ws2), "{departure:?}");
        window_server::TEST_DESKTOP_FOCUS_DISPLAYS.with(|d| assert_eq!(d.borrow().len(), 1));
        assert!(reactor.suppress_auto_workspace_switch_until_input);

        // Follow-up activation without input stays suppressed; explicit input switches cleanly.
        reactor.handle_event(Event::ApplicationGloballyActivated(safari.pid));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace(space),
            Some(ws1),
            "{departure:?}"
        );

        reactor.handle_event(Event::FocusInput);
        reactor.handle_event(Event::ApplicationGloballyActivated(fallback.pid));
        apps.simulate_until_quiet(&mut reactor);
        if same_app {
            reactor.handle_event(Event::WindowServerFocusChanged(fallback, space, None));
        }
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace(space),
            Some(ws0),
            "{departure:?}"
        );
    }

    // 2. Non-empty workspace rolls back and focuses survivor; post-switch input, unrelated
    //    background closes, and expired windows do not falsely roll back.
    for case in [
        "survivor",
        "background_close",
        "typed_after_switch",
        "expired",
    ] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let [ws0, ws1] = [0, 1].map(|i| reactor.test_workspace(space, i));
        for pid in [1, 2, 3] {
            apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(1));
        }
        let (kitty, find_my, other) =
            (WindowId::new(1, 1), WindowId::new(2, 1), WindowId::new(3, 1));
        assert!(reactor.assign_test_window_to_workspace(space, kitty, ws0));
        assert!(reactor.assign_test_window_to_workspace(space, find_my, ws1));
        assert!(reactor.assign_test_window_to_workspace(space, other, ws1));
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
        apps.simulate_until_quiet(&mut reactor);
        focus_on(&mut apps, &mut reactor, find_my);

        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.focus_plans = Some(raise_tx);
        reactor.handle_event(Event::ApplicationGloballyActivated(kitty.pid));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace(space),
            Some(ws0),
            "{case}"
        );
        while raise_rx.try_recv().is_ok() {}

        match case {
            "typed_after_switch" => reactor.handle_event(Event::KeyboardInput),
            "expired" => reactor.workspace_switch_manager.expire_auto_rollback(),
            _ => {}
        }

        let closing = if case == "background_close" {
            other
        } else {
            find_my
        };
        let wsid = reactor.test_window_server_id(closing);
        reactor.handle_event(Event::WindowClosed(wsid));

        let expected = if case == "survivor" { ws1 } else { ws0 };
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace(space),
            Some(expected),
            "{case}"
        );
        if case == "survivor" {
            assert_eq!(
                next_raise(&mut raise_rx).focus_window.map(|(w, _)| w),
                Some(other)
            );
        }
    }
}

#[test]
fn auto_switch_rollback_honors_switch_back_when_empty_and_cross_display() {
    let _guard = DesktopFocusTestGuard::new(true);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    // 1. switch_back_when_empty = true: jump to true previous workspace (ws2) rather than empty
    //    ws1 or spurious ws0, or stay on ws0 when ws0 was already the true previous workspace.
    for (prev_idx, expected_idx) in [(2usize, 2usize), (0usize, 0usize)] {
        let settings: crate::common::config::VirtualWorkspaceSettings =
            toml::from_str("switch_back_when_empty = true\ndefault_workspace_count = 3").unwrap();
        let mut reactor = test_reactor_with_workspace_settings(&settings);
        let mut apps = Apps::new();
        for pid in [1, 2, 3] {
            apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(1));
        }
        let [ws0, ws1, ws2] = [0, 1, 2].map(|i| reactor.test_workspace(space, i));
        let (kitty, find_my, safari) =
            (WindowId::new(1, 1), WindowId::new(2, 1), WindowId::new(3, 1));
        assert!(reactor.assign_test_window_to_workspace(space, kitty, ws0));
        assert!(reactor.assign_test_window_to_workspace(space, find_my, ws1));
        assert!(reactor.assign_test_window_to_workspace(space, safari, ws2));

        for idx in [prev_idx, 1] {
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(idx));
            apps.simulate_until_quiet(&mut reactor);
        }
        reactor.handle_event(Event::ApplicationGloballyActivated(find_my.pid));
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_event(Event::WindowServerFocusChanged(find_my, space, None));
        apps.simulate_until_quiet(&mut reactor);

        reactor.handle_event(Event::ApplicationGloballyActivated(kitty.pid));
        apps.simulate_until_quiet(&mut reactor);
        let find_my_wsid = reactor.test_window_server_id(find_my);
        reactor.handle_event(Event::WindowClosed(find_my_wsid));

        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(expected_idx as u64),
            "prev_idx={prev_idx}"
        );
    }

    // 2. Cross-display race: closing a window on left display after macOS activates a parked
    //    window on right display rolls back right display AND focuses left display's survivor.
    let mut settings = crate::common::config::VirtualWorkspaceSettings::default();
    settings.mode = crate::common::config::WorkspaceMode::PerDisplay;
    settings.default_workspace_count = 2;
    let (mut apps, mut reactor, left, right) = two_displays(settings);

    for (pid, x) in [(2, 500.), (3, 1100.), (4, 1500.)] {
        let mut info = make_windows(1).pop().unwrap();
        info.frame = CGRect::new(CGPoint::new(x, 100.), CGSize::new(500., 500.));
        apps.make_app_and_settle(&mut reactor, pid, vec![info]);
    }
    let (left_ws0, right_ws0, right_ws1) = (
        reactor.test_workspace(left, 0),
        reactor.test_workspace(right, 0),
        reactor.test_workspace(right, 1),
    );
    let (left_closing, left_survivor, right_visible, right_parked) = (
        WindowId::new(1, 1),
        WindowId::new(2, 1),
        WindowId::new(3, 1),
        WindowId::new(4, 1),
    );
    assert!(reactor.assign_test_window_to_workspace(left, left_closing, left_ws0));
    assert!(reactor.assign_test_window_to_workspace(left, left_survivor, left_ws0));
    assert!(reactor.assign_test_window_to_workspace(right, right_visible, right_ws0));
    assert!(reactor.assign_test_window_to_workspace(right, right_parked, right_ws1));
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_event(Event::ApplicationGloballyActivated(left_closing.pid));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::WindowServerFocusChanged(left_closing, left, None));
    apps.simulate_until_quiet(&mut reactor);

    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.focus_plans = Some(raise_tx);
    reactor.handle_event(Event::KeyboardInput);
    reactor.handle_event(Event::ApplicationGloballyActivated(right_parked.pid));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right),
        Some(right_ws1)
    );
    while raise_rx.try_recv().is_ok() {}

    let left_closing_wsid = reactor.test_window_server_id(left_closing);
    reactor.handle_event(Event::WindowClosed(left_closing_wsid));

    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right),
        Some(right_ws0)
    );
    assert_eq!(reactor.raw_command_space(), Some(left));
    assert_eq!(
        next_raise(&mut raise_rx).focus_window.map(|(w, _)| w),
        Some(left_survivor)
    );
}

#[test]
fn native_focus_race_waits_for_new_window_activation() {
    let (mut apps, mut reactor) = test_context();
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.focus_plans = Some(raise_tx);
    let space = SpaceId::new(1);
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let pid = 2;
    let old = WindowId::new(pid, 1);
    let new = WindowId::new(pid, 2);
    let new_wsid = WindowServerId::new(20_002);
    let new_info = WindowServerInfo {
        id: new_wsid,
        pid,
        layer: 0,
        frame,
        min_frame: CGSize::ZERO,
        max_frame: CGSize::ZERO,
        attributes: Default::default(),
    };

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    while raise_rx.try_recv().is_ok() {}

    reactor.handle_event(Event::WindowServerAppeared(
        new_wsid,
        space,
        SpaceEventKind::User,
    ));
    reactor.commit_test(|reactor, changes| {
        reactor.update_partial_window_server_info(changes, vec![new_info])
    });
    assert!(reactor.windows.has_pending_window_for_pid(pid));
    // A native membership snapshot confirms presence, not AX registration.
    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_authoritative_active_window_snapshot(
            changes,
            vec![
                (reactor.test_window_server_id(old), Some(space)),
                (new_wsid, Some(space)),
            ],
            true,
            &[],
        )
    });
    assert!(reactor.windows.has_pending_window_for_pid(pid));
    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    reactor.handle_event(Event::WindowServerFocusChanged(old, space, None));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
    assert_ne!(reactor.layout_manager.layout_engine.focused_window(), Some(old));
    assert!(raise_rx.try_recv().is_err());

    // AX has not registered the native window yet, so its old main window is ambiguous.
    reactor.handle_event(Event::ApplicationActivated(pid, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
    assert_ne!(reactor.layout_manager.layout_engine.focused_window(), Some(old));
    assert!(raise_rx.try_recv().is_err());

    reactor.handle_event(Event::WindowCreated(
        new,
        make_window_info(frame, Some(new_wsid), "New window", None),
        Some(new_info),
        None,
    ));
    assert!(!reactor.windows.has_pending_window_for_pid(pid));
    reactor.handle_event(Event::ApplicationMainWindowChanged(pid, Some(new), Quiet::No));
    reactor.handle_event(Event::ApplicationActivated(pid, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(new));
    assert!(raise_rx.try_recv().is_err());
}

fn pending_activation_context() -> (Apps, Reactor, SpaceId, WindowId, WindowServerInfo) {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let frame = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let main = WindowId::new(2, 1);
    reactor.handle_event(space_state_event(vec![frame], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, main.pid, make_windows(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::ApplicationGloballyActivated(main.pid));
    reactor.handle_event(Event::WindowServerFocusChanged(main, space, None));
    let info = WindowServerInfo {
        id: WindowServerId::new(20_002),
        pid: main.pid,
        layer: 0,
        frame,
        min_frame: CGSize::ZERO,
        max_frame: CGSize::ZERO,
        attributes: Default::default(),
    };
    (apps, reactor, space, main, info)
}

fn assert_repeated_activation_follows_main(
    apps: &mut Apps,
    reactor: &mut Reactor,
    space: SpaceId,
    main: WindowId,
) {
    for _ in 0..2 {
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
        apps.simulate_until_quiet(reactor);
        reactor.handle_event(Event::ApplicationMainWindowChanged(
            main.pid,
            Some(main),
            Quiet::No,
        ));
        reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::No));
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(0)
        );
        assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(main));
        apps.simulate_until_quiet(reactor);
    }
}

#[test]
fn late_activation_cannot_switch_after_another_app_became_frontmost() {
    let (_, mut reactor, space, main, _) = pending_activation_context();
    reactor.handle_event(Event::ApplicationGloballyActivated(99));
    reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(1)
    );
}

#[test]
fn activation_follows_sole_admitted_window_without_ax_main_window() {
    let (mut apps, mut reactor, space, main, _) = pending_activation_context();
    reactor.handle_event(Event::ApplicationMainWindowChanged(main.pid, None, Quiet::No));
    assert_eq!(
        reactor
            .windows
            .window_ids_for_pid(main.pid)
            .filter(|wid| reactor.windows.is_admitted(*wid))
            .count(),
        1
    );
    assert!(!reactor.windows.has_pending_window_for_pid(main.pid));

    reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(0),
        "a sole admitted window must drive activation when AXMainWindow is missing"
    );
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(main));
    apps.simulate_until_quiet(&mut reactor);
}

#[test]
fn activation_follows_sole_admitted_window_when_ax_reports_an_overlay() {
    let (mut apps, mut reactor, space, main, _) = pending_activation_context();
    let overlay = WindowId::new(main.pid, 2);
    let mut info = make_window(2);
    (info.is_standard, info.is_root) = (false, false);
    reactor.handle_event(Event::WindowCreated(overlay, info, None, None));
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        main.pid,
        Some(overlay),
        Quiet::No,
    ));

    reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::No));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(0)
    );
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(main));
    apps.simulate_until_quiet(&mut reactor);
}

#[test]
fn activation_follows_ax_restored_window_on_inactive_workspace() {
    for stale_metadata in [false, true] {
        let (mut apps, mut reactor, space, main, _) = pending_activation_context();
        let info = reactor.windows.window(main).unwrap().info.clone();
        let owner = reactor.windows.workspace_for_window(main);
        // ApplicationHidden/ApplicationShown use these same AX lifecycle events.
        reactor.handle_event(Event::WindowMinimized(main));
        if stale_metadata {
            reactor.windows.window_mut(main).unwrap().info.is_standard = false;
        }
        reactor.handle_event(Event::WindowDeminiaturized(main));
        if stale_metadata {
            reactor.handle_event(Event::WindowServerHidden(reactor.test_window_server_id(main)));
            reactor.discover_test_windows(main.pid, vec![(main, info)], vec![main]);
        }
        assert_eq!(reactor.windows.workspace_for_window(main), owner);
        reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::Yes));
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(1),
            "restoration and quiet activation must not select the window's workspace"
        );
        assert_repeated_activation_follows_main(&mut apps, &mut reactor, space, main);
    }
}

#[test]
fn unmapped_native_disappearance_restores_repeated_activation() {
    for disappearance in 0..3 {
        let (mut apps, mut reactor, space, main, info) = pending_activation_context();
        reactor.handle_event(Event::WindowServerAppeared(info.id, space, SpaceEventKind::User));
        reactor.commit_test(|reactor, changes| {
            reactor.update_partial_window_server_info(changes, vec![info])
        });
        assert!(reactor.windows.has_pending_window_for_pid(main.pid));

        reactor.handle_event(match disappearance {
            0 => Event::WindowServerDestroyed(info.id, space, SpaceEventKind::User),
            1 => Event::WindowServerHidden(info.id),
            _ => Event::WindowClosed(info.id),
        });
        assert!(!reactor.windows.is_window_server_observed(info.id));
        assert!(!reactor.windows.has_pending_window_for_pid(main.pid));
        assert_repeated_activation_follows_main(&mut apps, &mut reactor, space, main);
    }
}

#[test]
fn tiny_window_discovery_respects_native_eligibility_and_size_rules() {
    for (layer, eligible, threshold, discovered) in [
        (1, true, "", false),
        (0, true, "", false),
        (1, true, "<50", false),
        (0, false, "<50", false),
        (0, true, "<40", false),
        (0, true, "<50", true),
    ] {
        let (mut apps, mut reactor, space, main, mut info) = pending_activation_context();
        if !threshold.is_empty() {
            let mut config = reactor.config.clone();
            config.virtual_workspaces.app_rules = vec![
                toml::from_str(&format!("size = {{ w = '{threshold}' }}\nfloating = true"))
                    .unwrap(),
            ];
            reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
        }
        info.frame.size = CGSize::new(40.0, 40.0);
        info.layer = layer;
        reactor.commit_test(|reactor, changes| {
            reactor.reconcile_native_appearance(
                changes,
                info.id,
                space,
                SpaceEventKind::User,
                topology_workflow::WindowServerAppearedObservations {
                    resolved_space: Some(space),
                    last_known_user_space: Some(space),
                    window_server_info: Some(info),
                    tiny_eligible: eligible,
                },
            )
        });
        assert_eq!(reactor.windows.is_window_server_observed(info.id), discovered);
        if discovered {
            let wid = WindowId::new(info.pid, 99);
            let ax = make_window_info(info.frame, Some(info.id), "Tiny window", None);
            reactor.discover_test_windows(info.pid, vec![(wid, ax)], vec![wid]);
            assert!(reactor.layout_manager.layout_engine.is_window_floating(wid));
            continue;
        }
        // Later metadata snapshots must not turn an ignored window into a barrier.
        reactor.commit_test(|reactor, changes| {
            reactor.update_partial_window_server_info(changes, vec![info])
        });
        assert!(!reactor.windows.is_window_server_observed(info.id));
        assert!(!reactor.windows.has_pending_window_for_pid(main.pid));
        assert_repeated_activation_follows_main(&mut apps, &mut reactor, space, main);
    }
}

#[test]
fn wake_restored_activation_does_not_switch_workspace_before_user_input() {
    for woke in [true, false] {
        for input in [
            Event::MouseUp(crate::actor::drag::MouseButton::Left),
            Event::KeyboardInput,
        ] {
            let (mut apps, mut reactor) = test_context();
            let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
            let space = SpaceId::new(1);
            let activated = WindowId::new(2, 1);

            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
            apps.make_app_and_settle(&mut reactor, 2, make_windows(2));
            reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, activated));
            reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(1),
                follow: false,
                window_id: None,
            });
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
            apps.simulate_until_quiet(&mut reactor);

            reactor.handle_event(if woke {
                Event::SystemWoke
            } else {
                Event::SessionDidBecomeActive
            });
            reactor.handle_event(Event::ApplicationGloballyActivated(activated.pid));
            reactor.handle_event(Event::ApplicationMainWindowChanged(
                activated.pid,
                Some(activated),
                Quiet::No,
            ));
            reactor.handle_event(Event::ApplicationActivated(activated.pid, Quiet::No));

            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
                Some(0),
                "loginwindow's restored activation must not change virtual workspaces"
            );

            // A real input event ends lifecycle suppression, so normal click/Dock/keyboard
            // activation semantics continue to work after recovery.
            reactor.handle_event(input);
            reactor.handle_event(Event::ApplicationActivated(activated.pid, Quiet::No));
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
                Some(1),
                "auto workspace switching should resume after explicit user input"
            );
        }
    }
}

#[test]
fn activation_respects_auto_switch_setting() {
    for (enabled, expected_workspace) in [(false, 1), (true, 0)] {
        let (_apps, mut reactor, space, main, _) = pending_activation_context();
        reactor.config.settings.auto_switch_workspace_on_activation = enabled;

        reactor.handle_event(Event::FocusInput);
        reactor.handle_event(Event::ApplicationMainWindowChanged(
            main.pid,
            Some(main),
            Quiet::No,
        ));
        reactor.handle_event(Event::ApplicationActivated(main.pid, Quiet::No));

        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(expected_workspace),
            "activation with automatic switching enabled = {enabled}"
        );
    }
}

#[test]
fn dock_activation_does_not_reposition_visible_scrolling_window() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(600., 600.));
    let space = SpaceId::new(1);
    let pid = 2;
    let activated = WindowId::new(pid, 3);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(3));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, WindowId::new(pid, 1)));
    apps.simulate_until_quiet(&mut reactor);
    let _ = apps.requests();

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    let _ = apps.requests();
    reactor.handle_event(Event::ApplicationMainWindowChanged(
        pid,
        Some(activated),
        Quiet::No,
    ));

    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::ApplicationActivated(pid, Quiet::No));
    assert_eq!(reactor.layout_calculations.len(), before);
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(activated)
    );
    assert!(
        apps.requests().is_empty(),
        "activating a visible scrolling window should not reposition the strip"
    );
}

#[test]
fn carbon_activation_is_replayed_when_it_arrives_before_app_registration() {
    let (mut apps, mut reactor) = test_context();
    let pid = 7;

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    assert!(apps.requests().is_empty());

    reactor.handle_events(apps.make_app_with_opts(
        pid,
        make_windows(1),
        Some(WindowId::new(pid, 1)),
        true,
        true,
    ));

    let requests = apps.requests();
    assert!(
        requests.iter().any(
            |request| matches!(request, Request::ApplicationGloballyActivated(request_pid) if *request_pid == pid)
        ),
        "launching the current Carbon-frontmost app must replay activation on its app thread: {requests:?}"
    );
}

#[test]
fn duplicate_carbon_activation_is_forwarded_to_app_thread_once() {
    let (mut apps, mut reactor) = test_context();
    let pid = 7;

    reactor.handle_events(apps.make_app(pid, make_windows(1)));
    let _ = apps.requests();

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    reactor.handle_event(Event::ApplicationGloballyActivated(pid));

    let activation_count = apps
        .requests()
        .iter()
        .filter(|request| matches!(request, Request::ApplicationGloballyActivated(request_pid) if *request_pid == pid))
        .count();
    assert_eq!(activation_count, 1);
}

#[test]
fn native_focus_refreshes_stale_window_admission() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(7, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, wid.pid, make_windows(1));
    let fresh = reactor.windows.window(wid).unwrap().info.clone();
    reactor.handle_event(Event::WindowMinimized(wid));
    let stale = reactor.windows.window_mut(wid).unwrap();
    stale.info.is_minimized = false;
    stale.is_manageable = false;
    let _ = apps.requests();
    assert!(reactor.query_window_info(wid).is_none());

    reactor.handle_event(Event::WindowServerFocusChanged(wid, space, None));
    let token = apps
        .requests()
        .into_iter()
        .find_map(|request| match request {
            Request::RefreshWindowInventory(token) => Some(token),
            _ => None,
        })
        .expect("native focus must refresh a known window with stale admission metadata");
    reactor.handle_event(Event::WindowsDiscovered {
        pid: wid.pid,
        token,
        successful: true,
        new: vec![(wid, fresh)],
        known_visible: vec![wid],
    });

    assert!(reactor.query_window_info(wid).is_some());
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn carbon_activation_refreshes_inventory_once_when_no_windows_are_admitted() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, SpaceId::new(1), 7, make_windows(1));
    reactor.windows.window_mut(WindowId::new(7, 1)).unwrap().is_manageable = false;
    let _ = apps.requests();
    reactor.handle_event(Event::ApplicationGloballyActivated(7));
    reactor.handle_event(Event::ApplicationGloballyActivated(7));
    assert_eq!(
        apps.requests()
            .into_iter()
            .filter(|request| matches!(request, Request::RefreshWindowInventory(_)))
            .count(),
        1,
        "activation must recover missed window creation/show notifications"
    );
}

#[test]
fn focus_and_activation_do_not_rescan_intentionally_excluded_windows() {
    for case in [
        "healthy",
        "unmanaged",
        "minimized",
        "nonstandard",
        "child",
        "role",
        "layer",
    ] {
        for native_focus in [false, true] {
            let (mut apps, mut reactor) = test_context();
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
            let space = SpaceId::new(1);
            let wid = WindowId::new(7, 1);
            apps.make_app_and_settle_on_screen(
                &mut reactor,
                screen,
                space,
                wid.pid,
                make_windows(1),
            );
            let window = reactor.windows.window_mut(wid).unwrap();
            if case != "healthy" {
                window.is_manageable = false;
            }
            match case {
                "unmanaged" => window.manage_override = Some(false),
                "minimized" => window.info.is_minimized = true,
                "nonstandard" => window.info.is_standard = false,
                "child" => window.info.is_root = false,
                "role" => window.info.ax_role = Some("AXTextField".into()),
                "layer" => {
                    let wsid = WindowServerId(u32::MAX - 7);
                    window.info.sys_id = Some(wsid);
                    reactor.track_test_window_server_info(wsid, wid.pid, screen);
                    let mut info = reactor.windows.get_window_server_info(wsid).unwrap();
                    info.layer = 1;
                    reactor.windows.track_window_server_info(info);
                }
                _ => {}
            }
            let _ = apps.requests();
            reactor.handle_event(if native_focus {
                Event::WindowServerFocusChanged(wid, space, None)
            } else {
                Event::ApplicationGloballyActivated(wid.pid)
            });
            assert!(
                !apps
                    .requests()
                    .iter()
                    .any(|request| matches!(request, Request::RefreshWindowInventory(_))),
                "must not rescan {case} windows on native_focus={native_focus}"
            );
        }
    }
}

#[test]
fn carbon_activation_refreshes_inventory_when_windows_are_missing() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    apps.make_app_and_settle_on_screen(&mut reactor, screen, SpaceId::new(1), 7, make_windows(1));
    reactor.handle_event(Event::WindowDestroyed(WindowId::new(7, 1)));
    let _ = apps.requests();
    reactor.handle_event(Event::ApplicationGloballyActivated(7));
    assert!(
        apps.requests()
            .iter()
            .any(|request| matches!(request, Request::RefreshWindowInventory(_)))
    );
}

#[test]
fn carbon_activation_is_forwarded_during_refresh_quarantine() {
    let (mut apps, mut reactor) = test_context();
    let pid = 7;

    reactor.handle_events(apps.make_app(pid, make_windows(1)));
    let _ = apps.requests();
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    assert!(apps.requests().iter().any(
        |request| matches!(request, Request::ApplicationGloballyActivated(request_pid) if *request_pid == pid)
    ));
}

#[test]
fn mouse_hit_missing_from_inventory_refreshes_its_owner_once() {
    let mut reactor = test_reactor();
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.))],
        vec![Some(SpaceId::new(1))],
    ));
    let pid = 91;
    let wsid = WindowServerId::new(910);
    let (app_tx, mut app_rx) = actor::channel();
    reactor.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.mouse-discovery".into()),
            localized_name: Some("Mouse Discovery".into()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });
    reactor.windows.track_window_server_info(WindowServerInfo {
        id: wsid,
        pid,
        layer: 0,
        frame: CGRect::new(CGPoint::ZERO, CGSize::new(800.0, 600.0)),
        min_frame: CGSize::ZERO,
        max_frame: CGSize::ZERO,
        attributes: Default::default(),
    });
    reactor.handle_event(Event::MouseMoved(wsid));
    let (_, Request::RefreshWindowInventory(token)) = app_rx.try_recv().unwrap() else {
        panic!("expected inventory refresh");
    };
    reactor.handle_event(Event::MouseMoved(wsid));
    assert!(app_rx.try_recv().is_err());
    assert!(!reactor.window_inventory_manager.pending.contains(&pid));
    reactor.handle_event(Event::WindowsDiscovered {
        pid,
        token,
        successful: true,
        new: vec![],
        known_visible: vec![],
    });
    // A modal surface absent from AXWindows must not trigger a new scan on
    // every mouse event after the previous inventory request has completed.
    while app_rx.try_recv().is_ok() {}
    reactor.handle_event(Event::MouseMoved(wsid));
    assert!(app_rx.try_recv().is_err());
    reactor.handle_event(Event::MouseMoved(WindowServerId::new(911)));
    reactor.handle_event(Event::MouseMoved(wsid));
    assert!(matches!(
        app_rx.try_recv(),
        Ok((_, Request::RefreshWindowInventory(_)))
    ));
}

#[test]
fn mouse_over_current_focus_skips_space_queries() {
    let (mut reactor, window, wsid, space, _, _) = reactor_with_window_on_space1();
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, window));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, window));
    let _ = reactor
        .main_window_tracker
        .handle_event(&Event::ApplicationGloballyActivated(window.pid));
    let _ = reactor
        .main_window_tracker
        .handle_event(&Event::WindowServerFocusChanged(window, space, None));
    assert_eq!(reactor.main_window(), Some(window));
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(window)
    );
    let before = window_server::window_space_query_count();
    for _ in 0..100 {
        reactor.handle_loop_event(Event::MouseMoved(wsid));
    }
    assert_eq!(window_server::window_space_query_count(), before);

    // Actual focus can change without the pointer changing windows.
    let _ = reactor.main_window_tracker.handle_event(&Event::WindowServerFocusChanged(
        WindowId::new(window.pid, 999),
        space,
        None,
    ));
    window_server::set_window_spaces_override(wsid, Some(vec![space.get()]));
    reactor.handle_loop_event(Event::MouseMoved(wsid));
    window_server::set_window_spaces_override(wsid, None);
    assert_eq!(window_server::window_space_query_count(), before + 1);
}

#[test]
fn mouse_raise_queries_order_only_when_it_could_cover_a_floating_window() {
    let (mut reactor, window, wsid, space, _, frame) = reactor_with_window_on_space1();
    let before = window_server::window_order_query_count();
    assert!(reactor.should_raise_on_mouse_over(window, Some(space)));
    assert_eq!(window_server::window_order_query_count(), before);

    let floating = WindowId::new(window.pid, 2);
    let floating_wsid = WindowServerId::new(102);
    let smaller = CGRect::new(CGPoint::new(100.0, 100.0), CGSize::new(300.0, 300.0));
    reactor.add_test_window(floating, floating_wsid, Some(space), smaller);
    reactor.assign_test_window_to_active_workspace(space, floating);
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, floating));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, floating));
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    assert!(reactor.layout_manager.layout_engine.is_window_floating(floating));
    reactor.windows.window_mut(floating).unwrap().frame_monotonic = smaller;
    window_server::set_space_window_list_for_connection_override(Some(vec![wsid.as_u32()]));
    assert!(reactor.should_raise_on_mouse_over(window, Some(space)));
    window_server::set_space_window_list_for_connection_override(None);
    assert_eq!(window_server::window_order_query_count(), before + 1);

    reactor.windows.window_mut(floating).unwrap().frame_monotonic =
        CGRect::new(CGPoint::new(frame.max().x + 100.0, 100.0), smaller.size);
    let before = window_server::window_order_query_count();
    assert!(reactor.should_raise_on_mouse_over(window, Some(space)));
    assert_eq!(window_server::window_order_query_count(), before);
}

#[test]
fn focus_follows_mouse_raise_is_quiet_so_stale_main_window_cannot_switch_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let window = WindowId::new(1, 1);
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.focus_plans = Some(raise_tx);
    reactor.config.settings.focus_follows_mouse = true;
    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(window)));
    let request = next_raise(&mut raise_rx);
    assert!(request.pointer);
    assert_eq!(request.focus_window, Some((window, None)));
    assert_eq!(request.focus_quiet, Quiet::Yes);
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(window)
    );
    assert_eq!(reactor.layout_calculations.len(), before);
}

#[test]
fn resolved_activation_without_main_window_does_not_choose_arbitrary_app_window() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 2;

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(2));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, WindowId::new(pid, 1)));
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: None,
    });
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    reactor.handle_event(Event::ApplicationMainWindowChanged(pid, None, Quiet::No));
    reactor.handle_event(Event::ApplicationActivated(pid, Quiet::No));

    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
        Some(0)
    );
}

#[test]
fn windows_discovered_does_not_reintroduce_inactive_workspace_window() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));

    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(2),
    });
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);

    reactor.discover_test_windows(1, vec![], vec![WindowId::new(1, 1), WindowId::new(1, 2)]);

    assert_eq!(reactor.test_active_workspace_windows(space), vec![
        WindowId::new(1, 2)
    ]);
}

#[test]
fn workspace_query_uses_authoritative_assignment_after_move() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    reactor.handle_test_layout_command(LayoutCommand::CreateWorkspace);
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(wid.idx.get()),
    });
    apps.simulate_until_quiet(&mut reactor);

    let workspaces = reactor.test_workspace_ids(space);
    let ws1 = workspaces[0];
    let ws2 = workspaces[1];

    assert_eq!(reactor.test_workspace_for_window(space, wid), Some(ws2));

    let queried = reactor.query_workspaces(Some(space));
    assert_eq!(queried[0].window_count, 0);
    assert_eq!(queried[1].window_count, 1);
    assert_eq!(queried[1].windows[0].id, wid);
    assert_eq!(
        reactor.test_workspace_windows(space, ws1),
        Vec::<WindowId>::new()
    );
    assert_eq!(reactor.test_workspace_windows(space, ws2), vec![wid]);
}

#[test]
fn switch_back_when_empty_follows_workspace_history_only_after_a_final_close() {
    for (case, expected) in [
        ("AX close", 0),
        ("native close", 0),
        ("disabled", 1),
        ("empty history", 1),
        ("inactive", 1),
        ("nonfinal", 1),
        ("minimize", 1),
        ("move", 1),
        ("manual empty", 2),
    ] {
        let settings = toml::from_str(if case == "disabled" {
            ""
        } else {
            "switch_back_when_empty = true"
        })
        .unwrap();
        let mut reactor = test_reactor_with_workspace_settings(&settings);
        let mut apps = Apps::new();
        let space = SpaceId::new(1);
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let windows = if matches!(case, "inactive" | "nonfinal") {
            3
        } else {
            2
        };
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(windows));

        let move_to = |reactor: &mut Reactor, index, idx, follow| {
            reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(index),
                follow,
                window_id: Some(idx),
            });
        };
        move_to(&mut reactor, 1, 2, true);
        match case {
            "inactive" => move_to(&mut reactor, 2, 3, false),
            "nonfinal" => move_to(&mut reactor, 1, 3, false),
            "empty history" => move_to(&mut reactor, 2, 1, false),
            _ => {}
        }
        apps.simulate_until_quiet(&mut reactor);

        let (tx, mut broadcasts) = actor::channel();
        reactor.channels.event_broadcaster = tx;
        let (tx, mut raises) = actor::channel();
        reactor.focus_plans = Some(tx);
        let closing = WindowId::new(1, 2);
        let ax = Event::WindowDestroyed(closing);
        let native = Event::WindowClosed(reactor.test_window_server_id(closing));
        match case {
            "AX close" => reactor.handle_events(vec![ax, native]),
            "native close" => reactor.handle_events(vec![native, ax]),
            "inactive" => reactor.handle_event(Event::WindowDestroyed(WindowId::new(1, 3))),
            "minimize" => reactor.handle_event(Event::WindowMinimized(closing)),
            "move" => move_to(&mut reactor, 0, 2, false),
            "manual empty" => {
                reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(2))
            }
            _ => reactor.handle_event(ax),
        }
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace_idx(space),
            Some(expected),
            "{case}"
        );
        if expected == 0 {
            assert_eq!(
                next_raise(&mut raises).focus_window.map(|(window, _)| window),
                Some(WindowId::new(1, 1))
            );
            assert!(raises.try_recv().is_err());
            assert_eq!(
                std::iter::from_fn(|| broadcasts.try_recv().ok())
                    .filter(|(_, event)| matches!(event, BroadcastEvent::WorkspaceChanged { .. }))
                    .count(),
                1
            );
        }
    }
}

#[test]
fn workspace_query_exposes_scrolling_order_for_inactive_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let w1 = WindowId::new(1, 1);
    let w2 = WindowId::new(1, 2);
    let w3 = WindowId::new(1, 3);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    apps.simulate_until_quiet(&mut reactor);

    // Join the first window to its right neighbor without changing membership order.
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, w1));
    reactor.handle_test_layout_command(LayoutCommand::JoinWindow(Direction::Right));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, w2));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);

    let queried = reactor.query_workspaces(Some(space));
    let inactive = &queried[0];
    assert!(!inactive.is_active);
    assert_eq!(
        inactive.focused_window,
        Some(w2),
        "inactive workspace lost remembered focus"
    );
    assert_eq!(
        inactive.windows.iter().map(|window| window.id).collect::<Vec<_>>(),
        vec![w3, w1, w2]
    );
    assert_eq!(
        inactive
            .windows
            .iter()
            .map(|window| window.layout_position.map(|position| (position.column, position.row)))
            .collect::<Vec<_>>(),
        vec![Some((0, 0)), Some((0, 1)), Some((1, 0))]
    );
}

#[test]
fn windows_query_exposes_scrolling_order() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let w1 = WindowId::new(1, 1);
    let w2 = WindowId::new(1, 2);
    let w3 = WindowId::new(1, 3);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    apps.simulate_until_quiet(&mut reactor);

    // Moving the selected window left changes scroll order without changing the
    // membership order the window store reports.
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Left));
    apps.simulate_until_quiet(&mut reactor);

    let queried = reactor.query_windows(Some(space));
    assert_eq!(queried.iter().map(|window| window.id).collect::<Vec<_>>(), vec![
        w1, w3, w2
    ]);
    assert_eq!(
        queried
            .iter()
            .map(|window| window.layout_position.map(|position| (position.column, position.row)))
            .collect::<Vec<_>>(),
        vec![Some((0, 0)), Some((1, 0)), Some((2, 0))]
    );
}

#[test]
fn per_display_workspace_to_display_moves_contents_to_corresponding_ordinal() {
    let (mut apps, mut reactor, a, b) = two_displays(Default::default());
    let window = WindowId::new(1, 1);
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    let source = reactor.test_workspace_ids(a)[0];
    let target = reactor.test_workspace_ids(b)[0];
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWorkspaceToDisplay {
            selector: DisplaySelector::Index(1),
            wrap_around: false,
        },
    )));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(b));
    assert_eq!(reactor.windows.workspace_for_window(window), Some(target));
    let ws = reactor.layout_manager.layout_engine.workspaces();
    assert_eq!(ws.active_workspace(a), Some(source));
    assert_eq!(ws.active_workspace(b), Some(target));
    assert!(reactor.layout_manager.layout_engine.is_window_floating(window));
}

#[test]
fn moving_workspace_direction_wrap_is_opt_in() {
    let horizontal = [
        CGRect::new(CGPoint::new(2000., 0.), CGSize::new(1000., 1000.)),
        CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.)),
        CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.)),
    ];
    let vertical = [
        CGRect::new(CGPoint::new(-212., -1049.), CGSize::new(1920., 1049.)),
        CGRect::new(CGPoint::new(0., 34.), CGSize::new(1512., 948.)),
    ];
    for (frames, direction) in [
        (horizontal.as_slice(), Direction::Right),
        (vertical.as_slice(), Direction::Left),
        (vertical.as_slice(), Direction::Right),
    ] {
        let (mut apps, mut reactor) = test_context();
        let spaces: Vec<_> = (1..=frames.len()).map(|id| SpaceId::new(id as _)).collect();
        reactor.handle_event(space_state_event(
            frames.to_vec(),
            spaces.iter().copied().map(Some).collect(),
        ));

        let mut window = make_window(1);
        window.frame = CGRect::new(
            CGPoint::new(frames[0].origin.x + 100., frames[0].origin.y + 100.),
            CGSize::new(400., 400.),
        );
        apps.make_app_and_settle(&mut reactor, 1, vec![window]);
        let moved = WindowId::new(1, 1);

        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWorkspaceToDisplay {
                selector: DisplaySelector::Direction(direction),
                wrap_around: false,
            },
        )));
        assert_eq!(reactor.assigned_space_for_window_id(moved), Some(spaces[0]));

        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWorkspaceToDisplay {
                selector: DisplaySelector::Direction(direction),
                wrap_around: true,
            },
        )));
        assert_eq!(reactor.assigned_space_for_window_id(moved), Some(spaces[1]));
        assert_eq!(frame_writes(&mut apps), [(moved, frames[1])]);
    }
}

#[test]
fn reloading_management_rules_rejects_and_readmits_an_existing_window() {
    for claimed in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let screen = shared_left();
        let window = WindowId::new(1, 1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

        let config = reactor.config.clone();
        let mut excluded = config.clone();
        let width = apps.windows[&window].frame.size.width;
        assert!(width > 50.0);
        let mut snapshot = reactor.windows.window(window).unwrap().info.clone();
        snapshot.frame = apps.windows[&window].frame;
        reactor.discover_test_windows(window.pid, vec![(window, snapshot)], vec![window]);
        excluded
            .virtual_workspaces
            .app_rules
            .push(toml::from_str("size = { w = '=50' }\nmanage = false").unwrap());
        let owner = crate::model::window_store::ClaimOwner(1);
        if claimed {
            reactor
                .claim_window(window, owner, rift_protocol::WindowClaimFlags::empty())
                .unwrap();
        }
        reactor.handle_event(Event::ConfigUpdated(Box::new(excluded)));
        if claimed {
            reactor.release_window(window, owner).unwrap();
        }
        assert!(reactor.windows.workspace_for_window(window).is_none());
        assert!(!has_window_in_layout(&mut reactor, space, screen, window));

        reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
        assert!(has_window_in_layout(&mut reactor, space, screen, window));
    }
}

#[test]
fn title_change_reapply_does_not_rebalance_unchanged_layout() {
    let (mut apps, mut reactor) = test_context();
    reactor.config.virtual_workspaces.reapply_app_rules_on_title_change = true;

    let space = SpaceId::new(1);
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(space)]));

    make_active_app_with_count(&mut apps, &mut reactor, 1, 3, Some(WindowId::new(1, 1)));

    assert!(reactor.layout_manager.layout_engine.selected_window(space).is_some());
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Up));
    apps.simulate_until_quiet(&mut reactor);

    let modified = test_layout(&mut reactor, space, full_screen);

    reactor.handle_event(Event::WindowTitleChanged(
        WindowId::new(1, 1),
        "Renamed window".to_string(),
    ));

    assert_eq!(test_layout(&mut reactor, space, full_screen), modified);
}

#[test]
fn title_change_reapply_does_not_rebalance_when_window_stays_floating() {
    let (mut apps, mut reactor) = test_context();
    reactor.config.virtual_workspaces.reapply_app_rules_on_title_change = true;

    let space = SpaceId::new(1);
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(space)]));

    make_active_app_with_count(&mut apps, &mut reactor, 1, 3, Some(WindowId::new(1, 1)));

    assert!(reactor.layout_manager.layout_engine.selected_window(space).is_some());
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Up));
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    apps.simulate_until_quiet(&mut reactor);
    assert!(reactor.layout_manager.layout_engine.is_window_floating(WindowId::new(1, 1)));

    let modified = test_layout(&mut reactor, space, full_screen);

    reactor.handle_event(Event::WindowTitleChanged(
        WindowId::new(1, 1),
        "Renamed floating window".to_string(),
    ));

    assert!(reactor.layout_manager.layout_engine.is_window_floating(WindowId::new(1, 1)));
    assert_eq!(test_layout(&mut reactor, space, full_screen), modified);
}

#[test]
fn title_change_rule_moves_window_to_matching_workspace() {
    let settings = crate::common::config::VirtualWorkspaceSettings {
        default_workspace_count: 2,
        reapply_app_rules_on_title_change: true,
        app_rules: vec![crate::common::config::AppWorkspaceRule {
            app_id: Some("com.testapp1".into()),
            workspace: Some(WorkspaceSelector::Index(1)),
            title_substring: Some("matched title".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    let (mut apps, mut reactor) = (Apps::new(), test_reactor_with_workspace_settings(&settings));
    reactor.config.virtual_workspaces = settings;
    let space = SpaceId::new(1);
    let window = WindowId::new(1, 1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(window));

    let initial = reactor.test_workspace_for_window(space, window).unwrap();
    reactor.handle_event(Event::WindowTitleChanged(window, "matched title".into()));

    assert_ne!(reactor.test_workspace_for_window(space, window), Some(initial));
    assert_eq!(
        reactor.test_workspace_for_window(space, window),
        Some(reactor.test_workspace(space, 1))
    );
}

#[test]
fn title_change_non_title_fallback_preserves_manually_moved_workspace() {
    let settings = crate::common::config::VirtualWorkspaceSettings {
        default_workspace_count: 3,
        reapply_app_rules_on_title_change: true,
        app_rules: vec![
            crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp1".into()),
                workspace: Some(WorkspaceSelector::Index(1)),
                ..Default::default()
            },
            crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp1".into()),
                workspace: Some(WorkspaceSelector::Index(1)),
                title_substring: Some("btop".into()),
                size: Some(toml::from_str("w = 80").unwrap()),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let (mut apps, mut reactor) = (Apps::new(), test_reactor_with_workspace_settings(&settings));
    reactor.config.virtual_workspaces = settings;
    let space = SpaceId::new(1);
    let window = WindowId::new(1, 1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(window));

    let manually_selected = reactor.test_workspace(space, 2);
    assert!(
        reactor
            .layout_manager
            .layout_engine
            .workspaces_mut()
            .assign_window_to_workspace(&mut reactor.windows, space, window, manually_selected,)
    );

    reactor.handle_event(Event::WindowTitleChanged(window, "ordinary shell".into()));

    assert_eq!(
        reactor.test_workspace_for_window(space, window),
        Some(manually_selected)
    );
}

#[test]
fn rediscovering_an_unchanged_inventory_does_not_raise_or_refocus() {
    let settings = crate::common::config::VirtualWorkspaceSettings {
        app_rules: vec![crate::common::config::AppWorkspaceRule {
            app_id: Some("com.testapp1".into()),
            workspace: Some(WorkspaceSelector::Index(0)),
            focus: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let (mut apps, mut reactor) = (Apps::new(), test_reactor_with_workspace_settings(&settings));
    reactor.config.virtual_workspaces = settings;
    let (focus_tx, mut focus_rx) = actor::channel();
    reactor.focus_plans = Some(focus_tx);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let focused = WindowId::new(1, 2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(2), Some(focused));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Stack,
    });
    apps.simulate_until_quiet(&mut reactor);
    while focus_rx.try_recv().is_ok() {}
    let _ = apps.requests();
    let focused_before = reactor.layout_manager.layout_engine.focused_window();
    let windows_before = reactor.test_active_workspace_windows(space);

    reactor.handle_event(Event::WindowInvalidated(
        WindowId::new(1, 99),
        super::WindowInvalidationSource::AxDestroyedNotification,
    ));
    let token = apps
        .requests()
        .into_iter()
        .find_map(|request| match request {
            Request::RefreshWindowInventory(token) => Some(token),
            _ => None,
        })
        .expect("an invalidated element requests an inventory refresh");

    reactor.handle_event(Event::WindowsDiscovered {
        pid: 1,
        token,
        successful: true,
        new: vec![
            (WindowId::new(1, 1), make_window(1)),
            (WindowId::new(1, 2), make_window(2)),
        ],
        known_visible: vec![WindowId::new(1, 1), WindowId::new(1, 2)],
    });
    apps.simulate_until_quiet(&mut reactor);

    let mut raises = vec![];
    while let Ok(event) = focus_rx.try_recv() {
        raises.push(event);
    }
    assert!(
        raises.is_empty(),
        "an inventory that changed nothing must not raise or refocus: {raises:?}"
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        focused_before
    );
    assert_eq!(reactor.test_active_workspace_windows(space), windows_before);
}
#[test]
fn menu_open_state_is_cleared_when_owner_deactivates() {
    let mut reactor = test_reactor();
    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);

    reactor.handle_event(Event::MenuOpened(1));
    let disable = input_rx.try_recv().expect("menu-open should update event tap").1;
    assert!(matches!(
        disable,
        crate::actor::input::Request::SetFocusFollowsMouseEnabled(false)
    ));
    assert_eq!(reactor.menu_state, MenuState::Open(1));

    reactor.handle_event(Event::ApplicationDeactivated(1));
    let enable = input_rx
        .try_recv()
        .expect("app deactivation should re-enable focus-follows-mouse")
        .1;
    assert!(matches!(
        enable,
        crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
    ));
    assert_eq!(reactor.menu_state, MenuState::Closed);
}

#[test]
fn stale_menu_open_state_is_cleared_when_other_app_activates() {
    let mut reactor = test_reactor();
    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);

    reactor.handle_event(Event::MenuOpened(1));
    let _ = input_rx.try_recv().expect("menu-open should update event tap");
    assert_eq!(reactor.menu_state, MenuState::Open(1));

    reactor.handle_event(Event::ApplicationGloballyActivated(2));
    let enable = input_rx
        .try_recv()
        .expect("activation of another app should clear stale menu state")
        .1;
    assert!(matches!(
        enable,
        crate::actor::input::Request::SetFocusFollowsMouseEnabled(true)
    ));
    assert_eq!(reactor.menu_state, MenuState::Closed);
}

#[test]
fn same_app_focus_change_hides_mouse_and_window_server_confirmation_reasserts_it() {
    let (mut apps, mut reactor) = test_context();
    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);

    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let first = WindowId::new(1, 1);
    let second = WindowId::new(1, 2);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, first));
    while input_rx.try_recv().is_ok() {}

    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, second));

    let request = input_rx.try_recv().expect("same-app focus change should hide mouse").1;
    assert!(matches!(request, crate::actor::input::Request::HideOnFocus));

    reactor.handle_event(Event::WindowServerFocusChanged(second, space, None));

    let request = input_rx
        .try_recv()
        .expect("WindowServer focus confirmation should reassert hidden mouse")
        .1;
    assert!(matches!(request, crate::actor::input::Request::EnforceHidden));
}

#[test]
fn it_retains_windows_without_server_ids_after_login_visibility_failure() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(space)]));

    let window = WindowInfo {
        has_native_tabs: false,
        is_standard: true,
        is_root: true,
        is_minimized: false,
        is_resizable: true,
        min_size: None,
        max_size: None,
        title: "NoServerId".to_string(),
        frame: CGRect::new(CGPoint::new(50., 50.), CGSize::new(400., 400.)),
        sys_id: None,
        bundle_id: None,
        path: None,
        ax_role: None,
        ax_subrole: None,
        ignores_mouse_events: false,
    };

    reactor.handle_events(apps.make_app_with_opts(
        1,
        vec![window],
        Some(WindowId::new(1, 1)),
        true,
        false,
    ));
    apps.simulate_until_quiet(&mut reactor);

    reactor.handle_event(space_state_event(vec![full_screen], vec![None]));

    // Simulate a native fullscreen transition: space temporarily becomes a fullscreen
    // space id (reactor suppresses it to None), then returns to the original space.
    let fullscreen_space = SpaceId::new(0x400000000 + space.get());
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(
        fullscreen_space,
    )]));

    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(space)]));

    loop {
        let requests = apps.requests();
        if requests.is_empty() {
            break;
        }

        let mut other_requests = Vec::new();
        for request in requests {
            match request {
                Request::RefreshWindowInventory(_) => {
                    reactor.discover_test_windows(1, vec![], vec![]);
                }
                other => other_requests.push(other),
            }
        }

        if !other_requests.is_empty() {
            let events = apps.simulate_events_for_requests(other_requests);
            for event in events {
                reactor.handle_event(event);
            }
        }
    }
}

#[test]
fn changed_layout_retargets_window_already_at_new_position_during_animation() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1512., 982.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    apps.requests();
    let (tx, rx) = super::animation::AnimationSender::channel();
    reactor.animation_tx = Some(tx);
    reactor.config.settings.animate = true;
    let mut manager = super::animation::AnimationManager::new();
    let left = WindowId::new(1, 1);
    let right = WindowId::new(1, 2);
    let frame = |x| CGRect::new(CGPoint::new(x, 38.), CGSize::new(1284., 944.));

    assert!({
        let bounds = super::animation::scrolling_bounds(&reactor, space);
        super::animation::AnimationManager::apply_layout(
            &mut reactor,
            space,
            &[(left, frame(228.)), (right, frame(1284.))],
            Presentation::Animated,
            None,
            bounds,
        )
    });
    manager.handle_message(rx.commands.try_recv().unwrap());
    // Starting a transition publishes immediately. Consume its queue wake so the
    // simulated app can receive the replacement's final frame.
    apps.simulate_until_quiet(&mut reactor);
    let wsid = reactor.windows.window(right).unwrap().info.sys_id.unwrap();
    let txid = reactor.window_tx_store.get(&wsid).unwrap().txid;
    // An intermediate AX frame can coincide with the next layout's target.
    reactor.handle_event(Event::WindowFrameChanged(
        right,
        frame(228.),
        Some(txid),
        Requested(true),
        Some(MouseState::Up),
    ));
    assert!(reactor.windows.window(right).unwrap().frame_monotonic.same_as(frame(228.)));
    assert!({
        let bounds = super::animation::scrolling_bounds(&reactor, space);
        super::animation::AnimationManager::apply_layout(
            &mut reactor,
            space,
            &[(left, frame(-1056.)), (right, frame(228.))],
            Presentation::Animated,
            None,
            bounds,
        )
    });
    manager.handle_message(rx.commands.try_recv().unwrap());
    apps.simulate_until_quiet(&mut reactor);
    let start = Instant::now();
    for i in 1..=40 {
        manager.tick_at(start + Duration::from_millis(i * 25));
    }
    let final_frame = apps
        .requests()
        .into_iter()
        .filter_map(|request| match request {
            Request::InteractiveFramesPending(queue) => {
                let mut target = None;
                queue.drain_with(|wid, frame, _, _, _, _, _| {
                    if wid == right {
                        target = Some(frame);
                    }
                });
                target
            }
            _ => None,
        })
        .last()
        .expect("right window animation must finish");
    assert!(
        final_frame.same_as(frame(228.)),
        "stale animation left a gap: {final_frame:?}"
    );
}

#[test]
fn animated_layout_handles_windows_without_server_ids() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));

    let mut window = make_window(1);
    window.sys_id = None;
    window.frame = CGRect::new(CGPoint::new(50., 50.), CGSize::new(400., 400.));

    reactor.handle_events(apps.make_app_with_opts(
        1,
        vec![window],
        Some(WindowId::new(1, 1)),
        true,
        false,
    ));
    apps.requests();

    let target = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    assert!({
        let bounds = super::animation::scrolling_bounds(&reactor, space);
        super::animation::AnimationManager::apply_layout(
            &mut reactor,
            space,
            &[(WindowId::new(1, 1), target)],
            Presentation::Resize,
            None,
            bounds,
        )
    });

    let requests = apps.requests();
    assert!(
        requests.iter().any(|request| matches!(request, Request::SetWindowFrames(..))),
        "expected layout to still request a frame update without a server id: {requests:?}"
    );
}

#[test]
fn display_index_selector_uses_physical_left_to_right_order() {
    let mut reactor = test_reactor();
    let right = CGRect::new(CGPoint::new(200000., 0.), CGSize::new(1000., 1000.));
    let left = CGRect::new(CGPoint::new(100000., 0.), CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![right, left], vec![
        Some(SpaceId::new(1)),
        Some(SpaceId::new(2)),
    ]));

    let selected = reactor
        .screen_for_selector(&DisplaySelector::Index(0), None)
        .expect("expected display index 0 to resolve");

    assert_eq!(selected.frame, left);
}

#[test]
fn authoritative_active_window_snapshot_reassigns_window_across_active_displays() {
    let (mut reactor, wid, wsid, space1, space2, _initial_frame, _screen2) =
        reactor_with_window_on_space1_two_displays();

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space1));
    assert_eq!(reactor.windows.window_server_space(wsid), Some(space1));

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_authoritative_active_window_snapshot(
            changes,
            vec![(wsid, Some(space2))],
            false,
            &[],
        )
    });

    assert_eq!(
        reactor.windows.window_server_space(wsid),
        Some(space2),
        "authoritative active-space membership should update the tracked native space"
    );
    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "authoritative active-space membership should reassign the window to the new display"
    );
}

#[test]
fn native_snapshot_omission_preserves_live_ax_window_layout() {
    let (mut apps, mut reactor) = test_context();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid: pid_t = 42;
    let moved = WindowId::new(pid, 1);
    let retained = WindowId::new(pid, 2);
    let moved_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 1);
    let retained_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 2);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(2));

    assert!(has_window_in_layout(&mut reactor, space, frame, moved));
    assert!(has_window_in_layout(&mut reactor, space, frame, retained));
    reactor.mark_test_window_visible_in_space(moved_wsid, space);
    reactor.mark_test_window_visible_in_space(retained_wsid, space);
    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_authoritative_active_window_snapshot(
            changes,
            vec![(retained_wsid, Some(space))],
            false,
            &[],
        )
    });

    assert!(
        has_window_in_layout(&mut reactor, space, frame, moved),
        "native ordering absence alone must not remove a valid AX window from layout"
    );
    assert!(
        !reactor.windows.is_window_visible(moved_wsid),
        "authoritative snapshot reconcile should clear visible state for missing windows"
    );
    assert!(has_window_in_layout(&mut reactor, space, frame, retained));
}

#[test]
fn authoritative_active_window_snapshot_reassigns_missing_window_to_inactive_space() {
    let (mut apps, mut reactor) = test_context();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let active_space = SpaceId::new(1);
    let inactive_space = SpaceId::new(2);
    let pid: pid_t = 43;
    let moved = WindowId::new(pid, 1);
    let retained = WindowId::new(pid, 2);
    let moved_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 1);
    let retained_wsid = WindowServerId::new((pid as u32).saturating_mul(10_000) + 2);

    reactor.handle_event(space_state_event(vec![frame], vec![Some(active_space)]));
    apps.make_app_and_settle(&mut reactor, pid, make_windows(2));

    reactor.mark_test_window_visible_in_space(moved_wsid, active_space);
    reactor.mark_test_window_visible_in_space(retained_wsid, active_space);
    crate::sys::window_server::set_window_spaces_override(
        moved_wsid,
        Some(vec![inactive_space.get()]),
    );

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_authoritative_active_window_snapshot(
            changes,
            vec![(retained_wsid, Some(active_space))],
            false,
            &[],
        )
    });

    crate::sys::window_server::set_window_spaces_override(moved_wsid, None);

    assert_eq!(
        reactor.assigned_space_for_window_id(moved),
        Some(inactive_space),
        "missing active-space windows should migrate to their actual inactive native space"
    );
    assert!(
        reactor.test_workspace_for_window(active_space, moved).is_none(),
        "window should no longer belong to the old active native space"
    );
    assert!(
        reactor.test_workspace_for_window(inactive_space, moved).is_some(),
        "window should now belong to the inactive native space that WindowServer reports"
    );
    assert!(
        !has_window_in_layout(&mut reactor, active_space, frame, moved),
        "window moved onto an inactive native space must be removed from the active layout"
    );
    assert!(has_window_in_layout(&mut reactor, active_space, frame, retained));
    assert_eq!(
        reactor.assigned_space_for_window_id(retained),
        Some(active_space),
        "other visible windows on the active space must remain untouched"
    );
}

#[test]
fn membership_change_is_not_ignored_by_command_space_only_short_circuit() {
    let (mut reactor, wid, wsid, space1, space2, _initial_frame, screen2) =
        reactor_with_window_on_space1_two_displays();
    let screen1 = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));

    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![space2.get()]));
    crate::sys::window_server::set_space_window_list_for_space_override(space1.get(), Some(vec![]));
    crate::sys::window_server::set_space_window_list_for_space_override(
        space2.get(),
        Some(vec![wsid.as_u32()]),
    );

    reactor.handle_event(space_state_event_with(
        vec![screen1, screen2],
        vec![Some(space1), Some(space2)],
        |state| {
            state.active_window_spaces.insert(wsid, space2);
            state.membership_complete = true;
        },
    ));

    crate::sys::window_server::set_window_spaces_override(wsid, None);
    crate::sys::window_server::set_space_window_list_for_space_override(space1.get(), None);
    crate::sys::window_server::set_space_window_list_for_space_override(space2.get(), None);

    assert_eq!(
        reactor.assigned_space_for_window_id(wid),
        Some(space2),
        "membership change should still be processed even when the forwarded screens snapshot is unchanged"
    );
    assert_eq!(reactor.windows.window_server_space(wsid), Some(space2));
}

#[test]
fn forwarded_space_state_does_not_clear_existing_fullscreen_tracks_when_snapshot_has_none() {
    let mut reactor = test_reactor();
    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let tracked_user_space = SpaceId::new(1);
    let current_space = SpaceId::new(2);
    let fullscreen_space = SpaceId::new(0x400000001);
    let window_id = WindowId::new(42, 1);

    let tracked_workspace = reactor.test_workspace(tracked_user_space, 0);
    assert!(reactor.assign_test_window_to_workspace(
        tracked_user_space,
        window_id,
        tracked_workspace
    ));
    let _ = reactor.windows.suspend_window_to_native_fullscreen(
        window_id,
        Some(WindowServerId::new(1)),
        Some(tracked_user_space),
        fullscreen_space,
        NativeFullscreenTransition::Suspended,
    );

    reactor.handle_event(space_state_event(vec![frame], vec![Some(current_space)]));

    assert!(
        reactor
            .windows
            .native_fullscreen_record_for_window(window_id)
            .is_some_and(|record| record.fullscreen_space == fullscreen_space),
        "empty forwarded fullscreen state must not clear existing fullscreen exit tracking"
    );
}

#[test]
fn non_active_workspace_windows_remain_hidden_even_if_frame_no_longer_matches_corner_geometry() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    let wsid = reactor.test_window_server_id(wid);
    let workspaces = reactor.test_workspace_ids(space);
    let inactive_workspace = workspaces[0];
    let active_workspace = workspaces[1];

    assert!(reactor.set_test_active_workspace(space, active_workspace));
    assert!(reactor.assign_test_window_to_workspace(space, wid, inactive_workspace));

    if let Some(window) = reactor.windows.window_mut(wid) {
        window.frame_monotonic = CGRect::new(CGPoint::new(200.0, 200.0), CGSize::new(400.0, 400.0));
    }

    assert_eq!(
        reactor.hidden_assigned_space_for_window_id(wid),
        Some(space),
        "workspace-hidden status should follow Rift's workspace assignment, not stale corner geometry"
    );
    assert_eq!(
        reactor.geometry_space_for_window(
            &CGRect::new(CGPoint::new(200.0, 200.0), CGSize::new(400.0, 400.0)),
            Some(wsid),
        ),
        Some(space),
        "topology changes can leave hidden windows at stale coordinates; they must still resolve to their assigned space"
    );
}

#[test]
fn normal_macos_space_switch_does_not_arm_topology_relayout() {
    let mut reactor = test_reactor();

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1280., 800.));
    let right = CGRect::new(CGPoint::new(1280., 0.), CGSize::new(1280., 800.));

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(SpaceId::new(11)),
        Some(SpaceId::new(22)),
    ]));
    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(SpaceId::new(111)),
        Some(SpaceId::new(222)),
    ]));
    assert_eq!(
        reactor
            .space_state
            .screens
            .iter()
            .map(|screen| screen.space)
            .collect::<Vec<_>>(),
        vec![Some(SpaceId::new(111)), Some(SpaceId::new(222))],
        "Screen state should still advance to the newly active macOS spaces"
    );
    assert!(reactor.is_space_active(SpaceId::new(111)));
    assert!(reactor.is_space_active(SpaceId::new(222)));
}

#[test]
fn fullscreen_space_in_screen_params_does_not_trigger_topology_relayout() {
    let mut reactor = test_reactor();

    let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1280., 800.));
    let user_space = SpaceId::new(11);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let display_uuid = "11111111-1111-1111-1111-111111111111".to_string();
    let screens_for = |space: SpaceId| -> Vec<ScreenInfo> {
        vec![ScreenInfo {
            is_builtin: false,
            backing_scale: 1.0,
            id: crate::sys::screen::ScreenId::new(0),
            frame,
            space: Some(space),
            display_uuid: display_uuid.clone(),
            name: None,
        }]
    };

    reactor.handle_event(space_state_event_from_screens(screens_for(user_space)));
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display_uuid),
        Some(user_space)
    );

    reactor.space_state.fullscreen_spaces.insert(fullscreen_space);
    reactor.handle_event(space_state_event_from_screens(
        screens_for(user_space)
            .into_iter()
            .map(|mut screen| {
                screen.space = None;
                screen
            })
            .collect(),
    ));
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display_uuid),
        Some(user_space),
        "fullscreen spaces should not replace display->user-space history"
    );

    reactor.handle_event(space_state_event_from_screens(screens_for(user_space)));
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display_uuid),
        Some(user_space)
    );
}

#[test]
fn fullscreen_transition_preserves_other_display_space() {
    let mut reactor = test_reactor();

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space_2 = SpaceId::new(12);
    let right_space_1 = SpaceId::new(21);
    let right_fullscreen = SpaceId::new(0x400000000 + right_space_1.get());

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_2),
        Some(right_space_1),
    ]));
    reactor.space_state.fullscreen_spaces.insert(right_fullscreen);

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_2),
        None,
    ]));

    assert_eq!(
        reactor
            .space_state
            .screens
            .iter()
            .map(|screen| screen.space)
            .collect::<Vec<_>>(),
        vec![Some(left_space_2), None],
        "fullscreen transitions on one display must not accept a transient user-space change on another display"
    );
}

#[test]
fn user_space_switch_is_allowed_while_other_display_already_fullscreen() {
    let mut reactor = test_reactor();

    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let left_space_2 = SpaceId::new(12);
    let left_space_1 = SpaceId::new(11);
    let right_space_1 = SpaceId::new(21);
    let right_fullscreen = SpaceId::new(0x400000000 + right_space_1.get());

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_2),
        Some(right_space_1),
    ]));
    reactor.space_state.fullscreen_spaces.insert(right_fullscreen);
    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_2),
        None,
    ]));

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(left_space_1),
        None,
    ]));

    assert_eq!(
        reactor
            .space_state
            .screens
            .iter()
            .map(|screen| screen.space)
            .collect::<Vec<_>>(),
        vec![Some(left_space_1), None],
        "Once another display is already fullscreen, user space switches on this display should still be accepted"
    );
}

#[test]
fn fullscreen_screen_params_preserves_window_layout() {
    // Regression test for #308: waking from sleep while a fullscreen video is
    // active should not wipe workspace assignments.
    let (mut apps, mut reactor) = test_context();

    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));

    // Set up a display with a user space and some windows.
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(user_space)]));
    make_active_app_with_count(&mut apps, &mut reactor, 1, 3, Some(WindowId::new(1, 1)));

    // Rearrange layout so we can detect if it gets reset.
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Up));
    apps.simulate_until_quiet(&mut reactor);
    let layout_before = test_layout(&mut reactor, user_space, full_screen);

    // Simulate sleep/wake while fullscreen: ScreenParametersChanged arrives
    // with the fullscreen space id.
    reactor.space_state.fullscreen_spaces.insert(fullscreen_space);
    reactor.handle_event(space_state_event_from_screens(vec![ScreenInfo {
        is_builtin: false,
        backing_scale: 1.0,
        id: crate::sys::screen::ScreenId::new(0),
        frame: full_screen,
        space: None,
        display_uuid: "test-display-0".to_string(),
        name: None,
    }]));
    apps.simulate_until_quiet(&mut reactor);

    // The fullscreen space must not become the active space for the screen.
    assert_eq!(
        reactor.space_state.screens[0].space, None,
        "fullscreen space should be nulled out, not stored as screen space"
    );

    // Return to user space (simulates exiting fullscreen).
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(user_space)]));
    apps.simulate_until_quiet(&mut reactor);

    let layout_after = test_layout(&mut reactor, user_space, full_screen);
    assert_eq!(
        layout_before, layout_after,
        "Window layout on user space must be preserved across fullscreen ScreenParametersChanged"
    );
}

fn fullscreen_startup_fixture(
    with_app_rule: bool,
    preserve_workspace: bool,
) -> (
    Reactor,
    WindowId,
    SpaceId,
    crate::model::virtual_workspace::VirtualWorkspaceId,
    crate::model::virtual_workspace::VirtualWorkspaceId,
) {
    let mut workspace_cfg = crate::common::config::VirtualWorkspaceSettings {
        default_workspace_count: 2,
        ..crate::common::config::VirtualWorkspaceSettings::default()
    };
    if with_app_rule {
        workspace_cfg.app_rules = vec![crate::common::config::AppWorkspaceRule {
            app_id: Some("com.testapp1".to_string()),
            workspace: Some(crate::common::config::WorkspaceSelector::Index(1)),
            manage: Some(true),
            ..Default::default()
        }];
    }

    let mut reactor = test_reactor_with_workspace_settings(&workspace_cfg);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let pid = 1;
    let wid = WindowId::new(pid, 1);
    let wsid = WindowServerId::new(10_001);
    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());

    reactor.handle_event(fullscreen_startup_space_state(
        screen,
        "test-display-0".to_string(),
        user_space,
        fullscreen_space,
    ));
    reactor.add_test_app_with_info(pid, "com.testapp1", "TestApp1");

    let workspaces = reactor.test_workspace_ids(user_space);
    let default_workspace = workspaces[0];
    let secondary_workspace = workspaces[1];
    if preserve_workspace {
        assert!(reactor.assign_test_window_to_workspace(user_space, wid, secondary_workspace));
    }

    reactor.track_test_window_server_info(wsid, pid, screen);
    reactor.windows.set_window_server_space(wsid, Some(user_space));
    reactor.discover_test_windows(
        pid,
        vec![(
            wid,
            make_window_info(screen, Some(wsid), "Window", Some("com.testapp1")),
        )],
        vec![wid],
    );

    (reactor, wid, user_space, default_workspace, secondary_workspace)
}

fn rekey_window(reactor: &mut Reactor, old_wid: WindowId, new_wid: WindowId) {
    let old_info = reactor
        .windows
        .window(old_wid)
        .expect("old window should exist before rekey")
        .info
        .clone();
    reactor.discover_test_windows(
        old_wid.pid,
        vec![(new_wid, WindowInfo {
            sys_id: old_info.sys_id,
            ..old_info
        })],
        vec![new_wid],
    );
}

#[test]
fn fullscreen_startup_applies_app_rules_to_hidden_user_space_windows() {
    let (reactor, wid, user_space, _default_workspace, target_workspace) =
        fullscreen_startup_fixture(true, false);

    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(user_space));
    assert_eq!(
        reactor.test_workspace_for_window(user_space, wid),
        Some(target_workspace),
        "fullscreen startup should still apply app rules to the hidden user-space window"
    );
}

#[test]
fn fullscreen_startup_discovery_preserves_existing_hidden_assignment_without_app_rules() {
    let (reactor, wid, user_space, default_workspace, secondary_workspace) =
        fullscreen_startup_fixture(false, true);

    assert_ne!(secondary_workspace, default_workspace);
    assert_eq!(
        reactor.test_workspace_for_window(user_space, wid),
        Some(secondary_workspace),
        "fullscreen startup discovery must preserve the existing hidden assignment instead of defaulting it"
    );
}

// Helper: check whether any window owned by `pid` appears in the layout tree for `space`.
fn has_window_in_layout(
    reactor: &mut Reactor,
    space: SpaceId,
    screen: CGRect,
    wid: WindowId,
) -> bool {
    test_layout(reactor, space, screen).iter().any(|(window, _)| *window == wid)
}

fn test_layout(reactor: &mut Reactor, space: SpaceId, screen: CGRect) -> Vec<(WindowId, CGRect)> {
    let gaps = reactor.config.settings.layout.gaps.clone();
    reactor
        .layout_manager
        .layout_engine
        .calculate_layout(space, screen, &gaps, Default::default())
}

fn make_active_app(
    apps: &mut Apps,
    reactor: &mut Reactor,
    pid: pid_t,
    windows: Vec<WindowInfo>,
    main_window: Option<WindowId>,
) {
    reactor.handle_events(apps.make_app_with_opts(pid, windows, main_window, true, true));
    reactor.handle_event(Event::ApplicationGloballyActivated(pid));
    apps.simulate_until_quiet(reactor);
}

fn make_active_app_with_count(
    apps: &mut Apps,
    reactor: &mut Reactor,
    pid: pid_t,
    window_count: usize,
    main_window: Option<WindowId>,
) {
    make_active_app(apps, reactor, pid, make_windows(window_count), main_window);
}

#[test]
fn discovery_minimize_transition_removes_window_from_layout() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    assert!(has_window_in_layout(&mut reactor, space, screen, wid));

    reactor.discover_test_windows(
        1,
        vec![(wid, WindowInfo {
            is_minimized: true,
            ..make_window(1)
        })],
        vec![],
    );

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, wid),
        "minimized window must be removed from layout when discovery reports it minimized"
    );
    assert!(
        reactor.windows.window(wid).is_some_and(|window| window.info.is_minimized),
        "reactor state must keep the window marked minimized"
    );
}

#[test]
fn discovery_restore_transition_readds_window_to_layout() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    let mut windows = make_windows(1);
    windows[0].is_minimized = true;

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, windows);

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, wid),
        "startup-minimized window must not be inserted into layout"
    );

    reactor.discover_test_windows(1, vec![(wid, make_window(1))], vec![wid]);

    assert!(
        has_window_in_layout(&mut reactor, space, screen, wid),
        "restored window must return to layout when discovery reports it visible again"
    );
    assert!(
        reactor.windows.window(wid).is_some_and(|window| !window.info.is_minimized),
        "reactor state must clear the minimized flag after restore"
    );
}

#[test]
fn discovery_manageability_loss_removes_window_from_layout() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    assert!(has_window_in_layout(&mut reactor, space, screen, wid));

    reactor.discover_test_windows(
        1,
        vec![(wid, WindowInfo {
            is_root: false,
            ..make_window(1)
        })],
        vec![wid],
    );

    assert!(
        !has_window_in_layout(&mut reactor, space, screen, wid),
        "window must be removed from layout when discovery marks it unmanageable"
    );
    assert!(
        reactor.windows.window(wid).is_some_and(|window| !window.is_manageable),
        "reactor state must keep the window marked unmanageable"
    );
}

#[test]
fn unfullscreen_restores_window_tracking() {
    let (mut apps, mut reactor) = test_context();

    let user_space = SpaceId::new(1);
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let full_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));

    // Set up a display with a user space and some windows.
    reactor.handle_event(space_state_event(vec![full_screen], vec![Some(user_space)]));
    make_active_app_with_count(&mut apps, &mut reactor, 1, 1, Some(WindowId::new(1, 1)));

    // Record the window as fullscreened.
    let window_id = WindowId::new(1, 1);
    let _ = reactor.windows.suspend_window_to_native_fullscreen(
        window_id,
        Some(WindowServerId::new(1)),
        Some(user_space),
        fullscreen_space,
        NativeFullscreenTransition::Suspended,
    );

    // Transition to fullscreen space.
    reactor.handle_event(space_state_event_with(vec![full_screen], vec![None], |state| {
        state.fullscreen_spaces.insert(fullscreen_space);
    }));
    apps.simulate_until_quiet(&mut reactor);
    assert!(reactor.windows.native_fullscreen_record_for_window(window_id).is_some());

    // Positive destruction, corroborated by an accepted snapshot. Bare omission
    // of an inactive fullscreen Space does not carry this authority.
    reactor.handle_event(space_state_event_with(
        vec![full_screen],
        vec![Some(user_space)],
        |state| {
            state.destroyed_spaces.insert(fullscreen_space);
        },
    ));

    // The reactor should trigger a window inventory request.
    let mut saw_get_visible_windows = false;
    for request in apps.requests() {
        if matches!(request, Request::RefreshWindowInventory(_)) {
            saw_get_visible_windows = true;
        }
    }
    assert!(
        saw_get_visible_windows,
        "Should send window inventory to app on unfullscreen"
    );

    // The fullscreen track should be removed.
    assert!(
        reactor.windows.native_fullscreen_record_for_window(window_id).is_none(),
        "Fullscreen track should be removed from space manager"
    );
}

#[test]
fn fullscreen_exit_space_restore_does_not_revive_stale_pre_rekey_window() {
    let (mut reactor, old_wid, wsid, user_space, _other_space, full_screen) =
        reactor_with_window_on_space1();
    let fullscreen_space = SpaceId::new(0x400000000 + user_space.get());
    let new_wid = WindowId::new(old_wid.pid, 99);

    window_server_appeared(&mut reactor, wsid, fullscreen_space, SpaceEventKind::Fullscreen);
    reactor.handle_event(space_state_event(vec![full_screen], vec![None]));
    reactor.windows.set_window_server_space(wsid, Some(fullscreen_space));
    rekey_window(&mut reactor, old_wid, new_wid);
    assert!(
        reactor.windows.window(old_wid).is_none(),
        "rekey should retire the old AX id before the fullscreen exit snapshot arrives"
    );

    assert!(reactor.windows.native_fullscreen_record_for_window(new_wid).is_some());
    reactor.handle_event(space_state_event_with(
        vec![full_screen],
        vec![Some(user_space)],
        |snapshot| {
            snapshot.active_window_spaces.insert(wsid, user_space);
            snapshot.membership_complete = true;
        },
    ));
    assert!(has_window_in_layout(
        &mut reactor,
        user_space,
        full_screen,
        new_wid
    ));
    assert!(reactor.windows.native_fullscreen_record_for_window(new_wid).is_none());

    assert!(
        !has_window_in_layout(&mut reactor, user_space, full_screen, old_wid),
        "fullscreen exit must not recreate a stale layout-only ghost for the old AX window id"
    );
}

#[test]
fn unchanged_snapshot_preserves_manual_workspaces_and_does_not_write_frames() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let windows = [WindowId::new(1, 1), WindowId::new(1, 2)];
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(2),
    });
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    let assignments = windows.map(|wid| reactor.test_workspace_for_window(space, wid));
    assert_ne!(assignments[0], assignments[1]);
    assert_eq!(reactor.test_active_workspace_windows(space), vec![windows[1]]);
    let before = active_container_tree(&reactor, space);
    assert!(apps.requests().is_empty());
    for _ in 0..2 {
        reactor.handle_loop_event(space_state_event(vec![screen], vec![Some(space)]));
        assert_eq!(
            windows.map(|wid| reactor.test_workspace_for_window(space, wid)),
            assignments
        );
        assert_eq!(reactor.test_active_workspace_windows(space), vec![windows[1]]);
        assert_eq!(active_container_tree(&reactor, space), before);
        assert!(
            apps.requests().is_empty(),
            "unchanged snapshots must not rewrite frames or refresh inventory"
        );
    }
}

#[test]
fn recovery_waits_for_fresh_snapshot_and_flushes_inventory_once() {
    for resume in [Event::SystemWoke, Event::SessionDidBecomeActive] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let wid = WindowId::new(1, 1);

        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

        let workspaces = reactor.test_workspace_ids(space);
        let secondary_workspace = workspaces[1];

        assert!(reactor.assign_test_window_to_workspace(space, wid, secondary_workspace));
        assert!(reactor.set_test_active_workspace(space, secondary_workspace));

        assert!(apps.requests().is_empty());

        reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
        reactor.discover_test_windows(1, vec![], vec![]);
        reactor.handle_event(Event::ApplicationGloballyActivated(1));

        let requests = apps.requests();
        assert!(
            requests
                .iter()
                .all(|request| !matches!(request, Request::RefreshWindowInventory(_))),
            "unstable-topology discovery should defer visible-window enumeration: {requests:?}"
        );
        assert!(
            requests.iter().any(
                |request| matches!(request, Request::ApplicationGloballyActivated(pid) if *pid == 1)
            ),
            "Carbon activation should still be reconciled by the app thread: {requests:?}"
        );
        assert_eq!(
            reactor.test_workspace_for_window(space, wid),
            Some(secondary_workspace),
            "ignored lock-session discovery must not reassign the window back to the default workspace"
        );

        reactor.handle_event(resume);
        assert!(
            apps.requests().is_empty(),
            "recovery should stay quarantined until the spaces actor publishes a fresh recovery snapshot"
        );
        let stale_snapshot = space_state_event_with(vec![screen], vec![Some(space)], |state| {
            state.revision = reactor.space_state.revision - 1
        });
        reactor.handle_event(stale_snapshot);
        assert!(
            apps.requests().is_empty(),
            "an older queued WM snapshot must not release the recovery quarantine"
        );

        let fresh_snapshot = space_state_event_with(vec![screen], vec![Some(space)], |state| {
            state.membership_complete = false
        });
        reactor.handle_event(fresh_snapshot);

        let requests = apps.requests();
        assert_eq!(
            requests
                .into_iter()
                .filter(|request| matches!(request, Request::RefreshWindowInventory(_)))
                .count(),
            1,
            "the first fresh recovery snapshot should flush exactly one deferred visibility refresh"
        );
    }
}

#[test]
fn post_wake_snapshot_replaces_an_inventory_that_never_replied() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 91;
    let (app_tx, mut app_rx) = actor::channel();

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.wake-inventory".into()),
            localized_name: Some("Wake Inventory".into()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });

    reactor.request_window_inventory(pid);
    let (_, Request::RefreshWindowInventory(stale_token)) =
        app_rx.try_recv().expect("the initial inventory should be requested")
    else {
        panic!("expected a window inventory request");
    };

    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SystemWoke);
    let fresh_snapshot = space_state_event_with(vec![screen], vec![Some(space)], |state| {
        state.membership_complete = false;
        state.should_force_refresh_layout = true;
    });
    reactor.handle_event(fresh_snapshot);

    let (_, Request::RefreshWindowInventory(fresh_token)) = app_rx
        .try_recv()
        .expect("wake recovery must replace an inventory that never replied")
    else {
        panic!("expected a replacement window inventory request");
    };
    assert_ne!(fresh_token.request_id, stale_token.request_id);

    let stale_window = WindowId::new(pid, 1);
    reactor.handle_event(Event::WindowsDiscovered {
        pid,
        token: stale_token,
        successful: true,
        new: vec![(
            stale_window,
            make_window_info(screen, None, "Stale Window", None),
        )],
        known_visible: vec![stale_window],
    });
    assert!(
        !reactor.windows.contains_window(stale_window),
        "a late reply from the abandoned request must not mutate recovery state",
    );
    assert_eq!(
        reactor.window_inventory_manager.in_flight.get(&pid),
        Some(&fresh_token),
        "a late stale reply must not clear the replacement request",
    );
    assert!(
        app_rx.try_recv().is_err(),
        "discarding the abandoned reply must not enqueue a third inventory",
    );
}

#[test]
fn ordinary_snapshot_does_not_abandon_current_inventory() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 92;
    let (app_tx, mut app_rx) = actor::channel();

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.apps.insert(pid, AppState {
        info: AppInfo {
            bundle_id: Some("com.test.ordinary-inventory".into()),
            localized_name: Some("Ordinary Inventory".into()),
        },
        handle: AppThreadHandle::new_for_test(app_tx),
    });

    reactor.request_window_inventory(pid);
    let (_, Request::RefreshWindowInventory(token)) =
        app_rx.try_recv().expect("the initial inventory should be requested")
    else {
        panic!("expected a window inventory request");
    };

    let snapshot = space_state_event_with(vec![screen], vec![Some(space)], |state| {
        // Spaces marks every coherent snapshot as a display-churn acknowledgement,
        // even when no churn is active.
        state.authoritative = true
    });
    reactor.handle_event(snapshot);

    assert_eq!(
        reactor.window_inventory_manager.in_flight.get(&pid),
        Some(&token)
    );
    assert!(
        app_rx.try_recv().is_err(),
        "an ordinary snapshot must not replace an unrelated current inventory",
    );
}

#[test]
fn partial_post_wake_snapshot_preserves_manual_workspace_assignment() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let kept = WindowId::new(1, 1);
    let omitted = WindowId::new(1, 2);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));

    let secondary_workspace = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, omitted, secondary_workspace));

    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SystemWoke);

    let mut fresh_state =
        forwarded_space_state(make_screen_snapshots(vec![screen], vec![Some(space)]));
    fresh_state.membership_complete = false;
    fresh_state
        .active_window_spaces
        .insert(WindowServerId::new(kept.idx.get()), space);
    reactor.handle_event(Event::SpaceStateChanged(fresh_state));

    assert_eq!(
        reactor.test_workspace_for_window(space, omitted),
        Some(secondary_workspace),
        "a partial recovery snapshot must not erase a manual workspace assignment"
    );

    reactor.discover_test_windows(1, vec![], vec![kept, omitted]);

    assert_eq!(
        reactor.test_workspace_for_window(space, omitted),
        Some(secondary_workspace),
        "post-wake discovery without an app rule must retain the manual workspace"
    );
}

#[test]
fn dock_disconnect_between_two_sleeps_preserves_workspace_assignments() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(3);
    let external = CGRect::new(CGPoint::new(0., 0.), CGSize::new(3008., 1692.));
    let internal = CGRect::new(CGPoint::new(3008., 32.), CGSize::new(1728., 1085.));
    let undocked = CGRect::new(CGPoint::new(0., 38.), CGSize::new(2056., 1291.));
    let space = SpaceId::new(1);
    let windows = make_windows(3);
    let ids: Vec<_> = (1..=3).map(|idx| WindowId::new(1, idx)).collect();
    let rediscovered = ids.iter().copied().zip(windows.iter().cloned()).collect::<Vec<_>>();
    reactor.handle_event(space_state_event(vec![external, internal], vec![
        Some(space),
        Some(SpaceId::new(6)),
    ]));
    apps.make_app_and_settle(&mut reactor, 1, windows);
    let workspaces = reactor.test_workspace_ids(space);
    for (&wid, &workspace) in ids.iter().zip(&workspaces) {
        assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));
    }
    assert!(reactor.set_test_active_workspace(space, workspaces[1]));
    apps.requests();

    // The capture wakes briefly after undocking, then sleeps again before unlock.
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SystemWoke);
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    let mut screens = make_screen_snapshots(vec![undocked], vec![Some(space)]);
    screens[0].display_uuid = "internal-display".into();
    let mut recovered = forwarded_space_state(screens);
    recovered.display_set_changed = true;
    recovered.should_force_refresh_layout = true;
    recovered.membership_complete = false;
    recovered.authoritative = true;
    recovered.resized_spaces.push((space, undocked.size));
    for &wid in &ids {
        recovered.active_window_spaces.insert(reactor.test_window_server_id(wid), space);
    }
    recovered.revision = reactor.space_state.revision - 1;
    reactor.handle_event(Event::SpaceStateChanged(recovered.clone()));
    assert!(
        reactor.refreshes_blocked(),
        "wake must not release the locked-session gate"
    );
    for &wid in &ids {
        reactor.handle_event(Event::WindowInvalidated(
            wid,
            super::WindowInvalidationSource::InvalidUiElement,
        ));
    }
    reactor.discover_test_windows(1, vec![], vec![]);
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SystemWoke);
    recovered.revision = reactor.space_state.revision - 1;
    reactor.handle_event(Event::SpaceStateChanged(recovered.clone()));
    assert!(reactor.refreshes_blocked());
    reactor.handle_event(Event::SessionDidBecomeActive);
    recovered.display_set_changed = false;
    recovered.resized_spaces.clear();
    recovered.revision = next_test_topology_revision();
    reactor.handle_event(Event::SpaceStateChanged(recovered.clone()));
    assert!(
        reactor.refreshes_blocked(),
        "an inconclusive membership sample keeps the old ownership and revokes writes"
    );
    // The spaces actor keeps resampling until membership is conclusive.
    recovered.membership_complete = true;
    recovered.revision = next_test_topology_revision();
    reactor.handle_event(Event::SpaceStateChanged(recovered));
    assert!(!reactor.refreshes_blocked());
    reactor.discover_test_windows(1, rediscovered, ids.clone());

    for (&wid, &workspace) in ids.iter().zip(&workspaces) {
        assert_eq!(reactor.test_workspace_for_window(space, wid), Some(workspace));
        assert_eq!(reactor.test_workspace_windows(space, workspace), vec![wid]);
    }
    assert_eq!(reactor.test_active_workspace_windows(space), vec![ids[1]]);
}

#[test]
fn ax_invalidation_before_lifecycle_signal_preserves_workspace_assignment() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let secondary_workspace = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, wid, secondary_workspace));

    // The issue #456 recordings show this event arriving before loginwindow or
    // any power/session notification, so no lifecycle quarantine is active yet.
    reactor.handle_event(Event::WindowInvalidated(
        wid,
        super::WindowInvalidationSource::InvalidUiElement,
    ));

    assert!(reactor.windows.contains_window(wid));
    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(secondary_workspace),
        "AX invalidation alone must not erase the logical workspace assignment"
    );

    let info = reactor.windows.window(wid).unwrap().info.clone();
    reactor.discover_test_windows(1, vec![(wid, info)], vec![wid]);

    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(secondary_workspace),
        "rediscovering the same WindowServer identity must update it in place"
    );
}

#[test]
fn ax_destroyed_window_stops_consuming_space_until_positive_ax_return() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    let window = WindowId::new(1, 2);
    let wsid = reactor.test_window_server_id(window);
    let original = test_layout(&mut reactor, space, screen);
    let owner = reactor.windows.workspace_for_window(window);
    let windows = (1..=3)
        .map(|idx| {
            let wid = WindowId::new(1, idx);
            (wid, reactor.windows.window(wid).unwrap().info.clone())
        })
        .collect();

    reactor.handle_event(Event::WindowInvalidated(
        window,
        super::WindowInvalidationSource::AxDestroyedNotification,
    ));
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));
    assert_eq!(reactor.windows.workspace_for_window(window), owner);

    apps.requests();
    // Neither selecting the owning workspace nor a cached native admission may
    // turn an invalid AX identity back into a participating window.
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    assert!(reactor.windows.is_temporarily_unavailable(window));
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));
    assert!(
        apps.requests().iter().all(|request| match request {
            Request::SetWindowFrames(frames, ..) => frames.iter().all(|(wid, _)| *wid != window),
            _ => true,
        }),
        "workspace switches must not write frames to an invalid AX identity"
    );
    window_server_appeared(&mut reactor, wsid, space, SpaceEventKind::User);
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));

    // Capso's AX inventory is empty before WindowHidden arrives: cached native
    // visibility must not re-admit the invalidated AX identity during discovery.
    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_discovered_windows(changes, window_discovery::WindowDiscovery {
            pid: window.pid,
            pointer_candidate: None,
            known_visible: &[],
            resumed: &HashSet::default(),
            app_info: &None,
            window_spaces: [(window, (Some(space), Some(space)))].into_iter().collect(),
            focused_window: None,
        })
    });
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));
    reactor.handle_event(Event::WindowServerHidden(wsid));
    reactor.handle_event(Event::WindowServerUnhidden(wsid));
    assert!(!has_window_in_layout(&mut reactor, space, screen, window));

    // AX replacement is still allowed to restore the retained middle slot.
    reactor.discover_test_windows(window.pid, windows, vec![]);
    assert_eq!(test_layout(&mut reactor, space, screen), original);
    // Yab omits its closed settings window from AXWindows while WindowServer
    // still reports a suitable, ordered-out native window. No WindowClosed follows.
    reactor.handle_event(Event::WindowServerHidden(wsid));
    reactor.handle_event(Event::WindowInvalidated(
        window,
        super::WindowInvalidationSource::StaleAxElement,
    ));
    let retired = reactor.windows.inventory_retirements(
        window.pid,
        [WindowId::new(1, 1), WindowId::new(1, 3)],
        |_| false,
        |_, info| crate::model::window_store::InventoryWindowObservation {
            info,
            suitable: Some(true),
            ordered_in: Some(false),
        },
    );
    for retired in retired {
        reactor.commit_test(|reactor, changes| reactor.retire_window(changes, retired));
    }
    assert!(reactor.windows.record(window).is_none());
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    assert_eq!(test_layout(&mut reactor, space, screen).len(), 2);
}

#[test]
fn window_server_destroy_after_ax_invalidation_removes_logical_window() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let workspace = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));
    let wsid = reactor.test_window_server_id(wid);

    reactor.handle_event(Event::WindowInvalidated(
        wid,
        super::WindowInvalidationSource::InvalidUiElement,
    ));
    assert!(reactor.windows.contains_window(wid));

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.handle_event(Event::WindowServerDestroyed(wsid, space, SpaceEventKind::User));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(!reactor.windows.contains_window(wid));
    assert_eq!(reactor.test_workspace_for_window(space, wid), None);
}

#[test]
fn closing_ax_invalidated_scrolling_window_returns_to_previous_column() {
    for window_count in [2, 3] {
        assert_scrolling_close_returns_to_previous_column(window_count);
    }
}

fn assert_scrolling_close_returns_to_previous_column(window_count: pid_t) {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let survivor = WindowId::new(window_count - 1, 1);
    let closing = WindowId::new(window_count, 1);
    let scrolling = &mut reactor.config.settings.layout.scrolling;
    scrolling.column_width_ratio = 1.0;
    scrolling.max_column_width_ratio = 1.0;
    scrolling.preserve_window_sizes = false;
    reactor
        .layout_manager
        .layout_engine
        .set_layout_settings(&reactor.config.settings.layout);
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    for pid in 1..=window_count {
        let window = WindowId::new(pid, 1);
        make_active_app(&mut apps, &mut reactor, pid, make_windows(1), Some(window));
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, window));
        apps.simulate_until_quiet(&mut reactor);
    }

    let visible_frame = apps.windows[&closing].frame;
    assert!(screen.contains(visible_frame.mid()));
    assert!(apps.windows[&survivor].frame.mid().x < screen.origin.x);

    let (sender, receiver) = super::animation::AnimationSender::channel();
    reactor.animation_tx = Some(sender);
    assert!(reactor.arrange_test(false, Some(space)));
    let (raise_tx, mut raises) = actor::channel();
    reactor.focus_plans = Some(raise_tx);

    let wsid = reactor.test_window_server_id(closing);
    let mut presenter = super::animation::AnimationManager::new();
    for event in [
        Event::WindowInvalidated(closing, super::WindowInvalidationSource::InvalidUiElement),
        Event::WindowClosed(wsid),
    ] {
        reactor.handle_event(event);
        for message in receiver.commands.try_iter() {
            presenter.handle_message(message);
        }
        presenter.tick_at(Instant::now() + Duration::from_secs(2));
        // Apply the frame writes while controlling the close notification order.
        apps.simulate_events();
        assert_eq!(apps.windows[&survivor].frame, visible_frame);
    }

    assert!(reactor.windows.record(closing).is_none());
    assert_eq!(next_raise(&mut raises).focus_window.unwrap().0, survivor);
}

#[test]
fn window_closed_removes_logical_window_without_inventory_refresh() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);

    reactor.handle_event(Event::ApplicationGloballyActivated(wid.pid));
    reactor.handle_event(Event::WindowServerFocusChanged(wid, space, None));
    assert_eq!(reactor.main_window(), Some(wid));

    reactor.handle_event(Event::WindowClosed(wsid));

    assert_eq!(reactor.main_window(), None);
    assert!(reactor.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn app_termination_after_ax_invalidation_removes_logical_windows() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 1;
    let wid = WindowId::new(pid, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(1));
    let workspace = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, wid, workspace));

    reactor.handle_event(Event::WindowInvalidated(
        wid,
        super::WindowInvalidationSource::AxDestroyedNotification,
    ));
    assert!(reactor.windows.contains_window(wid));

    reactor.handle_event(Event::ApplicationThreadTerminated(pid));

    assert!(!reactor.windows.contains_window(wid));
    assert_eq!(reactor.test_workspace_for_window(space, wid), None);
}

#[test]
fn current_ax_destruction_after_quarantine_release_removes_window() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    assert!(!reactor.refreshes_blocked());
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));
    let wsid = reactor.test_window_server_id(wid);

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.handle_event(Event::WindowDestroyed(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn ax_destruction_removes_window_on_known_inactive_space_outside_churn() {
    let (mut reactor, wid, wsid, active_space, inactive_space, _frame) =
        reactor_with_window_on_space1();
    let inactive_workspace = reactor.test_workspace(inactive_space, 0);
    assert!(reactor.assign_test_window_to_workspace(inactive_space, wid, inactive_workspace));
    reactor.windows.set_window_server_space(wsid, Some(inactive_space));
    reactor.windows.mark_window_hidden(wsid);
    assert!(
        reactor
            .authoritative_space_for_window_id(wid)
            .is_some_and(|space| !reactor.is_space_active(space))
    );

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.handle_event(Event::WindowDestroyed(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.windows.record(wid).is_none());
    assert_eq!(reactor.test_workspace_for_window(inactive_space, wid), None);
    assert_eq!(reactor.test_workspace_for_window(active_space, wid), None);
}

#[test]
fn ax_destruction_removes_already_minimized_window_outside_churn() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    reactor.handle_event(Event::WindowMinimized(wid));
    assert!(reactor.windows.window(wid).unwrap().info.is_minimized);

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.handle_event(Event::WindowDestroyed(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn repeated_ordered_out_ax_replacement_does_not_accumulate_layout_ghosts() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let pid = 1;
    let middle = WindowId::new(pid, 2);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, pid, make_windows(3));
    let middle_info = reactor.windows.window(middle).unwrap().info.clone();
    let wsid = reactor.test_window_server_id(middle);
    assert_eq!(test_layout(&mut reactor, space, screen).len(), 3);

    for _ in 0..2 {
        crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
        reactor.handle_event(Event::WindowDestroyed(middle));
        crate::sys::window_server::set_window_ordered_in_override(wsid, None);

        assert!(reactor.windows.record(middle).is_none());
        assert_eq!(
            test_layout(&mut reactor, space, screen).len(),
            2,
            "ordered-out AX destruction must remove its slot completely",
        );

        reactor.track_test_window_server_info(wsid, pid, middle_info.frame);
        reactor.mark_test_window_visible_in_space(wsid, space);
        reactor.discover_test_windows(pid, vec![(middle, middle_info.clone())], vec![
            WindowId::new(pid, 1),
            middle,
            WindowId::new(pid, 3),
        ]);
        assert_eq!(
            test_layout(&mut reactor, space, screen).len(),
            3,
            "rediscovery must restore exactly one slot",
        );
    }
}

#[test]
fn ax_destruction_removes_ordered_in_window_outside_churn() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    assert!(!reactor.refreshes_blocked());
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(true));
    reactor.handle_event(Event::WindowDestroyed(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
    assert!(
        apps.requests()
            .iter()
            .all(|request| !matches!(request, Request::RefreshWindowInventory(_))),
        "AX destruction outside churn should not trigger replacement-element polling",
    );
}

#[test]
fn stale_cleanup_preserves_returned_server_identity_before_ax_rekey() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let old_wid = WindowId::new(1, 1);
    let new_wid = WindowId::new(1, 99);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let workspace = reactor.test_workspace_ids(space)[1];
    assert!(reactor.assign_test_window_to_workspace(space, old_wid, workspace));
    assert!(reactor.set_test_active_workspace(space, workspace));
    let wsid = reactor.test_window_server_id(old_wid);

    // Even an explicit negative native observation must not retire an identity
    // returned by this inventory under a replacement AX id.
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    rekey_window(&mut reactor, old_wid, new_wid);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.windows.window(old_wid).is_none());
    assert!(reactor.windows.window(new_wid).is_some());
    assert_eq!(reactor.windows.tracked_window_id(wsid), Some(new_wid));
    assert_eq!(
        reactor.test_workspace_for_window(space, new_wid),
        Some(workspace)
    );
}

#[test]
fn empty_inventory_retires_last_ordered_out_window_without_cached_visibility() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    reactor.windows.mark_window_hidden(wsid);
    assert!(!reactor.windows.is_window_visible(wsid));

    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.discover_test_windows(wid.pid, vec![], vec![]);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert!(reactor.windows.record(wid).is_none());
    assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn empty_inventory_keeps_window_parked_on_inactive_workspace() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    let workspaces = reactor.test_workspace_ids(space);
    let secondary = workspaces[1];
    assert!(reactor.assign_test_window_to_workspace(space, wid, secondary));

    // A parked window is hidden and can be reported ordered out. During
    // lock/unlock the app inventory can transiently come back empty. An empty
    // inventory must not retire it.
    reactor.windows.mark_window_hidden(wsid);
    assert!(!reactor.windows.is_window_visible(wsid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.discover_test_windows(wid.pid, vec![], vec![]);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(secondary),
        "an empty app inventory must not retire a window on a non-active workspace"
    );
    assert!(
        reactor.test_workspace_windows(space, secondary).contains(&wid),
        "the window must stay in its workspace layout"
    );

    // Lock/unlock invalidates the AX identity before the inventory settles.
    // The same omission must not retire the parked window in that state either.
    reactor.handle_event(Event::WindowInvalidated(
        wid,
        super::WindowInvalidationSource::InvalidUiElement,
    ));
    assert!(reactor.windows.is_temporarily_unavailable(wid));
    crate::sys::window_server::set_window_ordered_in_override(wsid, Some(false));
    reactor.discover_test_windows(wid.pid, vec![], vec![]);
    crate::sys::window_server::set_window_ordered_in_override(wsid, None);

    assert_eq!(
        reactor.test_workspace_for_window(space, wid),
        Some(secondary),
        "AX invalidation must not make an empty inventory retire the parked window"
    );
    assert!(reactor.test_workspace_windows(space, secondary).contains(&wid));
}

#[test]
fn window_hidden_requests_inventory_and_defers_during_display_churn() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);
    let _ = apps.requests();

    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::WindowServerHidden(wsid));
    assert!(reactor.windows.contains_window(wid));
    assert!(apps.requests().is_empty());
    assert!(reactor.window_inventory_manager.pending.contains(&wid.pid));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    assert!(
        apps.requests()
            .iter()
            .any(|request| matches!(request, Request::RefreshWindowInventory(_)))
    );
}

#[test]
fn clamshell_sleep_preserves_nested_layout_across_display_replacement() {
    fn without_frames(
        mut node: rift_protocol::ContainerTreeNode,
    ) -> rift_protocol::ContainerTreeNode {
        node.frame = Default::default();
        node.children = node.children.into_iter().map(without_frames).collect();
        node
    }

    fn without_frames_or_node_ids(
        mut node: rift_protocol::ContainerTreeNode,
    ) -> rift_protocol::ContainerTreeNode {
        node.frame = Default::default();
        node.node_id = 0;
        node.children = node.children.into_iter().map(without_frames_or_node_ids).collect();
        node
    }

    let (mut apps, mut reactor) = test_context();
    let external_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(3440., 1409.));
    let internal_screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1728., 1083.));
    let space = SpaceId::new(1);
    let windows = make_windows(4);
    let window_ids: Vec<_> = (1..=4).map(|idx| WindowId::new(1, idx)).collect();
    let rediscovered = window_ids.iter().copied().zip(windows.iter().cloned()).collect::<Vec<_>>();

    apps.make_app_and_settle_on_screen(&mut reactor, external_screen, space, 1, windows);
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, window_ids[1]));
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Up));

    let topology_before = reactor
        .query_layout_state(Some(space.get()), None)
        .expect("external-display layout state")
        .container_tree;
    assert!(
        topology_before.children.iter().any(|child| !child.children.is_empty()),
        "test setup must reproduce the nested split/stack topology from the clamshell capture",
    );

    reactor.handle_loop_event(Event::TopologyInvalidated(next_test_topology_revision()));
    for &wid in &window_ids {
        reactor.handle_loop_event(Event::WindowDestroyed(wid));
    }
    reactor.handle_loop_event(Event::SystemWoke);
    reactor.handle_loop_event(Event::SessionDidBecomeActive);
    reactor.handle_loop_event(space_state_event(vec![external_screen], vec![Some(space)]));
    reactor.discover_test_windows(1, rediscovered.clone(), window_ids.clone());
    assert_eq!(
        active_container_tree(&reactor, space),
        topology_before,
        "same-display recovery must retain the modified tree and its node identities",
    );

    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    for wid in &window_ids {
        reactor.handle_event(Event::WindowDestroyed(*wid));
    }

    assert_eq!(
        without_frames(
            reactor
                .query_layout_state(Some(space.get()), None)
                .expect("quarantined layout state")
                .container_tree,
        ),
        without_frames(topology_before.clone()),
        "sleep-time AX destruction must not flatten the nested layout",
    );

    reactor.handle_event(Event::SystemWoke);
    reactor.handle_event(Event::SessionDidBecomeActive);
    let mut screens = make_screen_snapshots(vec![internal_screen], vec![Some(space)]);
    screens[0].display_uuid = "internal-display".to_string();
    let mut recovered = forwarded_space_state(screens);
    recovered.display_set_changed = true;
    recovered.should_force_refresh_layout = true;
    recovered.membership_complete = false;
    recovered.authoritative = true;
    recovered.resized_spaces.push((space, internal_screen.size));
    for wid in &window_ids {
        recovered.active_window_spaces.insert(WindowServerId::new(wid.idx.get()), space);
    }
    reactor.handle_event(Event::SpaceStateChanged(recovered));
    reactor.discover_test_windows(1, rediscovered, window_ids.clone());

    assert_eq!(
        without_frames_or_node_ids(
            reactor
                .query_layout_state(Some(space.get()), None)
                .expect("internal-display layout state")
                .container_tree,
        ),
        without_frames_or_node_ids(topology_before.clone()),
        "clamshell recovery must preserve container nesting, order, selection, and weights",
    );
    assert_eq!(
        test_layout(&mut reactor, space, internal_screen).len(),
        window_ids.len(),
        "every rediscovered window must occupy exactly one layout slot",
    );

    let mut screens = make_screen_snapshots(vec![external_screen], vec![Some(space)]);
    screens[0].display_uuid = "external-display".to_string();
    let mut reconnected = forwarded_space_state(screens);
    reconnected.display_set_changed = true;
    reconnected.should_force_refresh_layout = true;
    reconnected.authoritative = true;
    reconnected.resized_spaces.push((space, external_screen.size));
    for wid in &window_ids {
        reconnected
            .active_window_spaces
            .insert(WindowServerId::new(wid.idx.get()), space);
    }
    reactor.handle_event(Event::SpaceStateChanged(reconnected));

    assert_eq!(
        without_frames(
            reactor
                .query_layout_state(Some(space.get()), None)
                .expect("reconnected external-display layout state")
                .container_tree,
        ),
        without_frames(topology_before),
        "reconnecting a known display size must reactivate the exact saved layout tree",
    );
}

fn native_tab_layout_fixture() -> (Apps, Reactor, CGRect, SpaceId, WindowId, WindowId) {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1200., 900.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(2));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    apps.simulate_until_quiet(&mut reactor);
    let old = WindowId::new(2, 1);
    let separate = WindowId::new(2, 2);
    reactor.handle_event(Event::ApplicationGloballyActivated(2));
    reactor.handle_event(Event::WindowServerFocusChanged(old, space, None));
    reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: 0.1 });
    apps.simulate_until_quiet(&mut reactor);
    reactor.windows.window_mut(separate).unwrap().info.has_native_tabs = true;
    (apps, reactor, screen, space, old, separate)
}

#[test]
fn native_tab_creation_and_close_preserve_layout_slot_and_other_windows() {
    let modes = [
        LayoutMode::Traditional,
        LayoutMode::Bsp,
        LayoutMode::Stack,
        LayoutMode::MasterStack,
        LayoutMode::Scrolling,
        LayoutMode::Floating,
    ];
    for (mode, departure_first, old_ordered_in) in modes.into_iter().flat_map(|mode| {
        [(false, true), (false, false), (true, false)]
            .map(|(departure, ordered)| (mode, departure, ordered))
    }) {
        let (mut apps, mut reactor, screen, space, old, separate) = native_tab_layout_fixture();
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode,
        });
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, old));
        let before = test_layout(&mut reactor, space, screen);
        let old_info = reactor.windows.window(old).unwrap().info.clone();
        let frame = reactor.windows.window(old).unwrap().frame_monotonic;
        let old_wsid = old_info.sys_id.unwrap();
        let new = WindowId::new(2, 3);
        let new_wsid = WindowServerId::new(20_003);
        let mut new_info = old_info.clone();
        new_info.frame = frame;
        new_info.sys_id = Some(new_wsid);
        new_info.has_native_tabs = true;
        window_server::set_window_ordered_in_override(old_wsid, Some(old_ordered_in));
        if departure_first {
            reactor.native_tab_successor = Some((WindowId::new(2, 20_003), frame));
            reactor.handle_event(Event::WindowServerHidden(old_wsid));
            reactor.handle_event(Event::WindowServerDestroyed(
                old_wsid,
                space,
                SpaceEventKind::User,
            ));
            assert_eq!(
                test_layout(&mut reactor, space, screen),
                before,
                "retain the slot while the incoming tab is being discovered"
            );
            reactor.discover_test_windows(2, vec![(new, new_info)], vec![new, separate]);
        } else {
            reactor.handle_event(Event::WindowCreated(
                new,
                new_info,
                Some(WindowServerInfo {
                    id: new_wsid,
                    pid: 2,
                    layer: 0,
                    frame,
                    min_frame: CGSize::ZERO,
                    max_frame: CGSize::ZERO,
                    attributes: Default::default(),
                }),
                None,
            ));
            window_server::set_window_ordered_in_override(old_wsid, Some(false));
            reactor.handle_event(Event::WindowServerDestroyed(
                old_wsid,
                space,
                SpaceEventKind::User,
            ));
        }
        window_server::set_window_ordered_in_override(old_wsid, None);
        let expected: Vec<_> = before
            .iter()
            .map(|(wid, frame)| (if *wid == old { new } else { *wid }, *frame))
            .collect();
        assert_eq!(
            test_layout(&mut reactor, space, screen),
            expected,
            "creating a tab must preserve order, widths, selection, and camera position"
        );
        assert_eq!(
            reactor.windows.window(new).unwrap().info.frame.size,
            old_info.frame.size
        );

        // Closing the new tab returns to the original, now a single-tab window.
        let mut restored = old_info;
        restored.frame = frame;
        restored.has_native_tabs = false;
        reactor.native_tab_successor = Some((WindowId::new(2, old_wsid.as_u32()), frame));
        window_server::set_window_ordered_in_override(new_wsid, Some(false));
        reactor.handle_event(Event::WindowClosed(new_wsid));
        reactor.discover_test_windows(2, vec![(old, restored)], vec![old, separate]);
        window_server::set_window_ordered_in_override(new_wsid, None);
        assert_eq!(
            test_layout(&mut reactor, space, screen),
            before,
            "closing a tab must restore the original identity in the same slot"
        );
        assert!(!reactor.windows.contains_window(new));
    }
}

#[test]
fn native_tab_replacement_remains_eligible_for_workspace_navigation() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let old = WindowId::new(1, 1);
    let new = WindowId::new(1, 2);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let workspace = reactor.test_workspace(space, 0);
    let other = reactor.test_workspace(space, 1);
    reactor.handle_event(Event::ApplicationGloballyActivated(old.pid));
    reactor.handle_event(Event::WindowServerFocusChanged(old, space, None));

    let mut info = reactor.windows.window(old).unwrap().info.clone();
    let old_wsid = info.sys_id.unwrap();
    let new_wsid = WindowServerId::new(10_002);
    info.sys_id = Some(new_wsid);
    info.has_native_tabs = true;
    info.frame = reactor.windows.window(old).unwrap().frame_monotonic;
    // The incoming tab can be visible before AX discovers it, while the old
    // representative has already been ordered out.
    reactor.mark_test_window_visible_in_space(new_wsid, space);
    reactor.handle_event(Event::WindowServerHidden(old_wsid));
    window_server::set_window_ordered_in_override(old_wsid, Some(false));
    reactor.discover_test_windows(old.pid, vec![(new, info)], vec![new]);
    window_server::set_window_ordered_in_override(old_wsid, None);

    assert_eq!(reactor.test_workspace_for_window(space, new), Some(workspace));
    assert_eq!(reactor.windows.workspace_windows(workspace), vec![new]);
    assert!(reactor.windows.can_place_window(new));
    assert!(reactor.windows.is_window_visible(new_wsid));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().step_workspace(
            &reactor.windows,
            space,
            other,
            Some(true),
            Direction::Left,
        ),
        Some(workspace),
        "skip_empty must not skip a workspace containing a native tab group"
    );
}

#[test]
fn native_tab_switches_in_two_groups_preserve_each_groups_slot() {
    let (_apps, mut reactor, screen, space, first, second) = native_tab_layout_fixture();
    // Switch both groups, then return to their original tabs. Neither group
    // may inherit the other's slot, width, or identity.
    for (old, incoming) in [
        (first, WindowId::new(2, 3)),
        (second, WindowId::new(2, 4)),
        (WindowId::new(2, 3), first),
        (WindowId::new(2, 4), second),
    ] {
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, old));
        let mut expected = test_layout(&mut reactor, space, screen);
        let mut info = reactor.windows.window(old).unwrap().info.clone();
        let old_wsid = info.sys_id.unwrap();
        info.frame = reactor.windows.window(old).unwrap().frame_monotonic;
        info.sys_id = Some(WindowServerId::new(20_000 + incoming.idx.get()));
        info.has_native_tabs = true;
        window_server::set_window_ordered_in_override(old_wsid, Some(false));
        reactor.handle_event(Event::WindowCreated(incoming, info, None, None));
        reactor.handle_event(Event::WindowClosed(old_wsid));
        window_server::set_window_ordered_in_override(old_wsid, None);
        for (wid, _) in &mut expected {
            if *wid == old {
                *wid = incoming;
            }
        }
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, incoming));
        assert_eq!(test_layout(&mut reactor, space, screen), expected);
        assert!(!reactor.windows.contains_window(old));
    }
}

#[test]
fn native_tab_floating_transitions_preserve_position_and_floating_state() {
    for departure_first in [false, true] {
        let (mut apps, mut reactor, screen, space, old, separate) = native_tab_layout_fixture();
        reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
        apps.simulate_until_quiet(&mut reactor);
        let workspace = reactor
            .layout_manager
            .layout_engine
            .workspaces()
            .active_workspace(space)
            .unwrap();
        let frame = CGRect::new(CGPoint::new(75., 110.), CGSize::new(430., 320.));
        reactor.windows.window_mut(old).unwrap().frame_monotonic = frame;
        reactor
            .layout_manager
            .layout_engine
            .store_floating_position(workspace, old, frame);
        let before = test_layout(&mut reactor, space, screen);
        let old_info = reactor.windows.window(old).unwrap().info.clone();
        let old_wsid = old_info.sys_id.unwrap();
        let new = WindowId::new(2, 3);
        let new_wsid = WindowServerId::new(20_003);
        let mut info = old_info.clone();
        info.frame = frame;
        info.sys_id = Some(new_wsid);
        info.has_native_tabs = true;
        window_server::set_window_ordered_in_override(old_wsid, Some(false));
        if departure_first {
            reactor.native_tab_successor = Some((WindowId::new(2, 20_003), frame));
            reactor.handle_event(Event::WindowClosed(old_wsid));
            reactor.discover_test_windows(2, vec![(new, info)], vec![new, separate]);
        } else {
            reactor.handle_event(Event::WindowCreated(new, info, None, None));
            reactor.handle_event(Event::WindowClosed(old_wsid));
        }
        window_server::set_window_ordered_in_override(old_wsid, None);
        reactor.handle_event(Event::ApplicationMainWindowChanged(2, Some(new), Quiet::No));
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, new));
        assert!(reactor.layout_manager.layout_engine.is_window_floating(new));
        assert_eq!(
            reactor.layout_manager.layout_engine.get_floating_position(workspace, new),
            Some(frame)
        );
        assert_eq!(
            test_layout(&mut reactor, space, screen),
            before,
            "floating tab changes must not rearrange tiled windows"
        );
        let mut restored = old_info;
        restored.frame = frame;
        restored.has_native_tabs = false;
        reactor.native_tab_successor = Some((WindowId::new(2, old_wsid.as_u32()), frame));
        window_server::set_window_ordered_in_override(new_wsid, Some(false));
        reactor.handle_event(Event::WindowClosed(new_wsid));
        reactor.discover_test_windows(2, vec![(old, restored)], vec![old, separate]);
        window_server::set_window_ordered_in_override(new_wsid, None);
        assert!(reactor.layout_manager.layout_engine.is_window_floating(old));
        assert_eq!(
            reactor.layout_manager.layout_engine.get_floating_position(workspace, old),
            Some(frame)
        );
    }
}

#[test]
fn native_tab_matching_does_not_merge_independent_windows() {
    for (tabbed, outgoing_hidden, same_frame) in [
        (false, true, true),
        (true, false, true),
        (true, true, false),
    ] {
        let (_apps, mut reactor, screen, space, old, separate) = native_tab_layout_fixture();
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, separate));
        let before = test_layout(&mut reactor, space, screen);
        let new = WindowId::new(2, 3);
        let mut info = reactor.windows.window(old).unwrap().info.clone();
        let wsid = info.sys_id.unwrap();
        info.sys_id = Some(WindowServerId::new(20_003));
        info.frame = reactor.windows.window(old).unwrap().frame_monotonic;
        info.has_native_tabs = tabbed;
        if !same_frame {
            info.frame.origin.x += 40.0;
        }
        window_server::set_window_ordered_in_override(wsid, Some(!outgoing_hidden));
        reactor.replace_native_tab(new, &mut info);
        window_server::set_window_ordered_in_override(wsid, None);
        assert_eq!(test_layout(&mut reactor, space, screen), before);
        assert!(reactor.windows.contains_window(old));
        assert!(!reactor.windows.contains_window(new));
    }
}

#[test]
fn native_tab_departure_preserves_focus_before_notifications_and_discovery() {
    for (ax_first, server_first, discovered, invalidated) in [
        (false, false, true, false),
        (true, false, true, false),
        (true, true, true, false),
        (false, false, false, false),
        (false, false, true, true),
        (false, false, false, true),
    ] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let old_tab = WindowId::new(2, 1);
        let new_tab = WindowId::new(2, 2);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
        apps.make_app_and_settle(&mut reactor, 2, make_windows(if discovered { 2 } else { 1 }));
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(old_tab, space, None));
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.focus_plans = Some(raise_tx);

        // Native focus has moved, but its notifications and AX discovery can lag
        // behind the outgoing tab's Space departure in either order.
        if ax_first {
            reactor.handle_event(Event::ApplicationMainWindowChanged(2, Some(new_tab), Quiet::No));
        }
        if server_first {
            reactor.handle_event(Event::WindowServerFocusChanged(new_tab, space, None));
        }
        if invalidated {
            reactor.handle_event(Event::WindowInvalidated(
                old_tab,
                super::WindowInvalidationSource::AxDestroyedNotification,
            ));
        }
        let native_new = WindowId::new(2, 20_002);
        reactor.native_focus_for_removal = Some(native_new);
        let wsid = reactor.test_window_server_id(old_tab);
        reactor.handle_event(Event::WindowServerHidden(wsid));
        window_server::set_window_ordered_in_override(wsid, Some(false));
        reactor.handle_event(Event::WindowServerDestroyed(wsid, space, SpaceEventKind::User));
        window_server::set_window_ordered_in_override(wsid, None);
        reactor.native_focus_for_removal = None;

        let raises: Vec<_> = std::iter::from_fn(|| raise_rx.try_recv().ok()).collect();
        assert!(
            raises.is_empty(),
            "a native tab switch must not request fallback focus: {raises:?}"
        );
        assert!(!reactor.windows.contains_window(old_tab));
        if discovered {
            reactor.handle_event(Event::WindowServerFocusChanged(new_tab, space, None));
            assert_eq!(
                reactor.layout_manager.layout_engine.focused_window(),
                Some(new_tab)
            );
            assert!(reactor.create_window_data(new_tab).unwrap().is_focused);
        } else {
            assert!(
                reactor.window_inventory_manager.in_flight.contains_key(&2),
                "an unknown native successor must request AX discovery"
            );
        }
    }
}

#[test]
fn native_tab_departure_keeps_recovery_without_a_native_successor() {
    for successor_state in ["missing", "unchanged", "other-app", "inactive"] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let old_tab = WindowId::new(2, 1);
        let new_tab = WindowId::new(2, 2);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
        apps.make_app_and_settle(&mut reactor, 2, make_windows(2));
        reactor.handle_event(Event::ApplicationGloballyActivated(2));
        reactor.handle_event(Event::WindowServerFocusChanged(old_tab, space, None));
        // Even a fresh AX hint must not suppress recovery without native evidence.
        reactor.handle_event(Event::ApplicationMainWindowChanged(2, Some(new_tab), Quiet::No));
        let native = match successor_state {
            "unchanged" => Some(old_tab),
            "other-app" => Some(WindowId::new(1, 10_001)),
            "inactive" => {
                let inactive = reactor.test_workspace(space, 1);
                assert!(reactor.assign_test_window_to_workspace(space, new_tab, inactive));
                Some(WindowId::new(2, 20_002))
            }
            _ => None,
        };
        reactor.native_focus_for_removal = native;
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.focus_plans = Some(raise_tx);
        let wsid = reactor.test_window_server_id(old_tab);
        reactor.handle_event(Event::WindowServerHidden(wsid));
        window_server::set_window_ordered_in_override(wsid, Some(false));
        reactor.handle_event(Event::WindowServerDestroyed(wsid, space, SpaceEventKind::User));
        window_server::set_window_ordered_in_override(wsid, None);
        reactor.native_focus_for_removal = None;

        let raises: Vec<_> = std::iter::from_fn(|| raise_rx.try_recv().ok())
            .map(|(_, request)| request)
            .collect();
        assert!(
            raises.iter().any(|request| matches!(request,
                FocusPlan { focus_window: Some((wid, _)), .. }
                    if *wid != old_tab
            )),
            "{successor_state} native focus must not suppress recovery: {raises:?}"
        );
    }
}

#[test]
fn closing_focused_window_refocuses_survivor() {
    for mode in [
        LayoutMode::Traditional,
        LayoutMode::Stack,
        LayoutMode::Scrolling,
    ] {
        for ax_first in [false, true] {
            for (closed_idx, survivor_idx) in [(2, 3), (3, 2)] {
                let (mut apps, mut reactor) = test_context_with_workspace_count(2);
                let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
                let space = SpaceId::new(1);
                let survivor = WindowId::new(1, survivor_idx);
                let closed = WindowId::new(1, closed_idx);
                let other_workspace_window = WindowId::new(1, 4);

                apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(4));
                let active_workspace = reactor
                    .layout_manager
                    .layout_engine
                    .workspaces()
                    .active_workspace(space)
                    .unwrap();
                let other_workspace = reactor
                    .test_workspace_ids(space)
                    .into_iter()
                    .find(|workspace| *workspace != active_workspace)
                    .unwrap();
                assert!(reactor.assign_test_window_to_workspace(
                    space,
                    other_workspace_window,
                    other_workspace
                ));
                assert!(reactor.assign_test_window_to_workspace(
                    space,
                    WindowId::new(1, 1),
                    other_workspace
                ));
                reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                    workspace: None,
                    mode,
                });
                apps.simulate_until_quiet(&mut reactor);
                let (focus_tx, mut focus_rx) = actor::channel();
                reactor.focus_plans = Some(focus_tx);
                reactor.handle_event(Event::ApplicationGloballyActivated(1));
                reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, closed));
                assert_eq!(
                    reactor.layout_manager.layout_engine.focused_window(),
                    Some(closed)
                );
                while focus_rx.try_recv().is_ok() {}

                let wsid = reactor.test_window_server_id(closed);
                if ax_first {
                    reactor.handle_event(Event::WindowInvalidated(
                        closed,
                        super::WindowInvalidationSource::AxDestroyedNotification,
                    ));
                    reactor.handle_event(Event::WindowServerHidden(wsid));
                    window_server::set_window_ordered_in_override(wsid, Some(false));
                    reactor.handle_event(Event::WindowServerDestroyed(
                        wsid,
                        space,
                        SpaceEventKind::User,
                    ));
                    window_server::set_window_ordered_in_override(wsid, None);
                } else {
                    reactor.handle_event(Event::WindowClosed(wsid));
                }

                let requests: Vec<_> = std::iter::from_fn(|| focus_rx.try_recv().ok())
                    .map(|(_, event)| event)
                    .collect();
                assert!(
                    requests.iter().any(|event| matches!(
                        event,
                        FocusPlan { focus_window: Some((wid, _)), .. }
                            if *wid == survivor
                    )),
                    "{mode:?}, ax_first={ax_first}: closing the focused window must request deliverable focus for the survivor: {requests:?}"
                );
                reactor.handle_event(Event::WindowServerFocusChanged(survivor, space, None));
                assert!(reactor.create_window_data(survivor).unwrap().is_focused);
            }
        }
    }
}

#[test]
fn closing_focused_app_refocuses_surviving_app() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let closed = WindowId::new(1, 1);
    let survivor = WindowId::new(2, 1);

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    let (focus_tx, mut focus_rx) = actor::channel();
    reactor.focus_plans = Some(focus_tx);
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, closed));
    while focus_rx.try_recv().is_ok() {}

    // A stale native snapshot must not suppress recovery after the whole app exits.
    reactor.native_focus_for_removal = Some(WindowId::new(1, 99));
    reactor.handle_event(Event::ApplicationThreadTerminated(1));

    let requests: Vec<_> = std::iter::from_fn(|| focus_rx.try_recv().ok())
        .map(|(_, event)| event)
        .collect();
    assert!(
        requests.iter().any(|event| matches!(
            event,
            FocusPlan { focus_window: Some((wid, _)), .. }
                if *wid == survivor
        )),
        "closing the focused app must request focus for the survivor: {requests:?}"
    );
    assert_ne!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(closed)
    );
}

#[test]
fn recovery_retires_genuinely_closed_windows_with_or_without_survivors() {
    for survivors in [0, 1] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let survivor = WindowId::new(1, 1);
        let closed = WindowId::new(1, survivors + 1);

        apps.make_app_and_settle_on_screen(
            &mut reactor,
            screen,
            space,
            1,
            make_windows((survivors + 1) as usize),
        );
        let closed_wsid = reactor.test_window_server_id(closed);

        reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
        reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
        reactor.handle_event(Event::WindowDestroyed(closed));
        assert!(
            has_window_in_layout(&mut reactor, space, screen, closed),
            "the ambiguous AX edge must be preserved while sleep quarantine is active",
        );

        reactor.handle_event(Event::SystemWoke);
        reactor.handle_event(Event::SessionDidBecomeActive);
        let mut recovered =
            forwarded_space_state(make_screen_snapshots(vec![screen], vec![Some(space)]));
        recovered.membership_complete = true;
        if survivors == 1 {
            recovered
                .active_window_spaces
                .insert(reactor.test_window_server_id(survivor), space);
        }

        crate::sys::window_server::set_window_ordered_in_override(closed_wsid, Some(false));
        reactor.handle_event(Event::SpaceStateChanged(recovered));
        reactor.discover_test_windows(
            1,
            vec![],
            if survivors == 1 {
                vec![survivor]
            } else {
                vec![]
            },
        );
        crate::sys::window_server::set_window_ordered_in_override(closed_wsid, None);

        assert!(reactor.windows.record(closed).is_none());
        assert!(!has_window_in_layout(&mut reactor, space, screen, closed));
        if survivors == 1 {
            assert!(reactor.windows.contains_window(survivor));
            assert!(has_window_in_layout(&mut reactor, space, screen, survivor));
        }
        assert_eq!(
            test_layout(&mut reactor, space, screen).len(),
            survivors as usize,
            "post-sleep discovery must not retain a stale layout slot for the closed window",
        );
    }
}

#[test]
fn authoritative_destruction_removes_window_server_backed_state() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
    let wsid = reactor.test_window_server_id(wid);

    reactor.handle_event(Event::WindowDestroyed(wid));

    assert!(reactor.windows.record(wid).is_none());
    assert_eq!(reactor.windows.tracked_window_id(wsid), None);
    assert_eq!(reactor.windows.workspace_for_window(wid), None);
}

#[test]
fn authoritative_active_space_membership_comes_from_space_window_ids_directly() {
    let mut reactor = test_reactor();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wsid_a = WindowServerId::new(41);
    let wsid_b = WindowServerId::new(42);

    crate::sys::window_server::set_space_window_list_for_connection_override(Some(vec![
        wsid_a.as_u32(),
        wsid_b.as_u32(),
    ]));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    let before = crate::sys::window_server::window_order_query_count();
    let snapshot = reactor.authoritative_active_space_windows();
    assert_eq!(crate::sys::window_server::window_order_query_count(), before);

    crate::sys::window_server::set_space_window_list_for_connection_override(None);

    let ids: Vec<_> = snapshot.into_iter().map(|(wsid, _)| wsid).collect();
    assert_eq!(
        ids,
        vec![wsid_a, wsid_b],
        "active-space membership should be built from the space's own WS ids rather than the lagging global visible-window list"
    );
}

#[test]
fn authoritative_active_space_membership_queries_each_active_space_independently() {
    let mut reactor = test_reactor();
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
    let space1 = SpaceId::new(1);
    let space2 = SpaceId::new(2);
    let wsid_left = WindowServerId::new(41);
    let wsid_right = WindowServerId::new(42);

    crate::sys::window_server::set_space_window_list_for_space_override(
        space1.get(),
        Some(vec![wsid_left.as_u32()]),
    );
    crate::sys::window_server::set_space_window_list_for_space_override(
        space2.get(),
        Some(vec![wsid_right.as_u32()]),
    );
    crate::sys::window_server::set_window_spaces_override(wsid_left, Some(vec![space1.get()]));
    crate::sys::window_server::set_window_spaces_override(wsid_right, Some(vec![space2.get()]));

    reactor.handle_event(space_state_event(vec![left, right], vec![
        Some(space1),
        Some(space2),
    ]));
    let mut snapshot = reactor.authoritative_active_space_windows();

    crate::sys::window_server::set_space_window_list_for_space_override(space1.get(), None);
    crate::sys::window_server::set_space_window_list_for_space_override(space2.get(), None);
    crate::sys::window_server::set_window_spaces_override(wsid_left, None);
    crate::sys::window_server::set_window_spaces_override(wsid_right, None);

    snapshot.sort_unstable_by_key(|(wsid, _)| wsid.as_u32());
    assert_eq!(
        snapshot,
        vec![(wsid_left, Some(space1)), (wsid_right, Some(space2))],
        "multi-display active-space membership should be collected per active space so stale union snapshots do not keep windows visible after topology changes"
    );
}

#[test]
fn empty_active_space_membership_during_wake_race_does_not_blank_known_active_windows() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let wid = WindowId::new(1, 1);
    let wsid = WindowServerId::new(10001);

    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

    reactor.mark_test_window_visible_in_space(wsid, space);

    crate::sys::window_server::set_space_window_list_for_connection_override(Some(vec![]));
    reactor.space_state.membership_complete = false;
    let active_windows = reactor.authoritative_active_space_windows();
    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_authoritative_active_window_snapshot(changes, active_windows, true, &[])
    });
    crate::sys::window_server::set_space_window_list_for_connection_override(None);

    assert!(
        reactor.windows.is_window_visible(wsid),
        "a transient empty active-space WS-id result after wake must not blank windows we already know belong to the active space"
    );
    assert!(
        has_window_in_layout(&mut reactor, space, screen, wid),
        "preserving the visibility basis must also preserve the active workspace layout until discovery catches up"
    );
    let mut snapshot =
        forwarded_space_state(make_screen_snapshots(vec![screen], vec![Some(space)]));
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.clear();
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    assert!(!reactor.windows.is_window_visible(wsid));
    assert!(reactor.test_workspace_for_window(space, wid).is_some());
    assert!(has_window_in_layout(&mut reactor, space, screen, wid));
}

#[test]
fn wsid_rekey_preserves_non_default_workspace_without_app_rules() {
    for created_event in [false, true] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let old_wid = WindowId::new(1, 1);
        let new_wid = WindowId::new(1, 99);

        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));

        let workspaces = reactor.test_workspace_ids(space);
        let secondary_workspace = workspaces[1];

        assert!(reactor.assign_test_window_to_workspace(space, old_wid, secondary_workspace));
        assert!(reactor.set_test_active_workspace(space, secondary_workspace));

        let wsid = reactor.test_window_server_id(old_wid);
        if created_event {
            let mut info = make_window(99);
            info.sys_id = Some(wsid);
            reactor.handle_event(Event::WindowCreated(new_wid, info, None, None));
        } else {
            rekey_window(&mut reactor, old_wid, new_wid);
        }
        assert_eq!(reactor.windows.tracked_window_count(), 1);
        assert_eq!(reactor.windows.tracked_window_id(wsid), Some(new_wid));
        assert!(!reactor.windows.contains_window(old_wid));
        reactor.windows.debug_assert_invariants();

        assert_eq!(
            reactor.test_workspace_for_window(space, new_wid),
            Some(secondary_workspace),
            "AX id churn for the same WindowServer window must preserve its workspace assignment"
        );
        assert_eq!(
            reactor.windows.workspace_for_window(old_wid),
            None,
            "old AX window id should relinquish its assignment after rekey"
        );
    }
}
#[test]
fn wsid_rekey_preserves_floating_membership_and_position() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let old_wid = WindowId::new(1, 1);
    let new_wid = WindowId::new(1, 99);
    let stored_position = CGRect::new(CGPoint::new(320., 180.), CGSize::new(240., 200.));

    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    make_active_app(&mut apps, &mut reactor, 1, make_windows(1), Some(old_wid));

    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    apps.simulate_until_quiet(&mut reactor);
    assert!(reactor.layout_manager.layout_engine.is_window_floating(old_wid));

    let active_workspace = reactor
        .layout_manager
        .layout_engine
        .workspaces()
        .active_workspace(space)
        .expect("active workspace");
    reactor.layout_manager.layout_engine.store_floating_position(
        active_workspace,
        old_wid,
        stored_position,
    );

    rekey_window(&mut reactor, old_wid, new_wid);

    assert!(!reactor.layout_manager.layout_engine.is_window_floating(old_wid));
    assert!(reactor.layout_manager.layout_engine.is_window_floating(new_wid));
    assert_eq!(
        reactor
            .layout_manager
            .layout_engine
            .get_floating_position(active_workspace, old_wid),
        None
    );
    assert_eq!(
        reactor
            .layout_manager
            .layout_engine
            .get_floating_position(active_workspace, new_wid),
        Some(stored_position)
    );
}

#[test]
fn native_space_resolution_queries_only_when_needed() {
    use crate::sys::window_server::{set_window_spaces_override, window_space_query_count};

    // Exercise all live outcomes, including unavailable and a third space.
    for pending_move in [false, true] {
        for live_id in [None, Some(1), Some(2), Some(3)] {
            let (reactor, _wid, wsid, origin, target, _) = if pending_move {
                reactor_with_window_moved_to_space2()
            } else {
                reactor_with_window_on_space1()
            };
            let live = live_id.map(SpaceId::new);
            set_window_spaces_override(wsid, Some(live_id.into_iter().collect()));
            for observation in [Some(origin), Some(target), None] {
                let before = window_space_query_count();
                let resolved = reactor.resolve_native_space(wsid, observation);
                let queries = window_space_query_count() - before;
                let needs_live =
                    observation.is_none() || (pending_move && observation != Some(target));
                let expected = match observation {
                    Some(observed) if pending_move && observed != target => {
                        Some(if live == Some(observed) {
                            observed
                        } else {
                            target
                        })
                    }
                    Some(observed) => Some(observed),
                    None => {
                        live.or(if pending_move { Some(target) } else { None }).or(Some(origin))
                    }
                };
                assert_eq!(
                    resolved, expected,
                    "pending={pending_move}, observation={observation:?}, live={live:?}"
                );
                assert_eq!(
                    queries,
                    usize::from(needs_live),
                    "pending={pending_move}, observation={observation:?}, live={live:?}"
                );
            }
            set_window_spaces_override(wsid, None);
        }
    }
    // Geometry is used only when no native or prior WindowServer state exists.
    {
        let mut reactor = test_reactor();
        let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let right = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.));
        let space2 = SpaceId::new(2);
        reactor.handle_event(space_state_event(vec![left, right], vec![
            Some(SpaceId::new(1)),
            Some(space2),
        ]));
        let frame = CGRect::new(CGPoint::new(1200., 100.), CGSize::new(400., 400.));
        let wsid = WindowServerId::new(9999);
        set_window_spaces_override(wsid, Some(vec![]));
        assert_eq!(reactor.resolve_native_space(wsid, None), None);
        assert_eq!(reactor.best_space_for_window(&frame, Some(wsid)), Some(space2));
        set_window_spaces_override(wsid, None);
    }
}

fn laid_out_frame(
    reactor: &mut Reactor,
    space: SpaceId,
    screen: CGRect,
    wid: WindowId,
) -> Option<CGRect> {
    let gaps = reactor.config.settings.layout.gaps.clone();
    reactor
        .layout_manager
        .layout_engine
        .calculate_layout_with_virtual_workspaces(
            &reactor.windows,
            space,
            screen,
            &gaps,
            Default::default(),
            |q| reactor.windows.window(q).map(|w| w.frame_monotonic),
            &[screen],
        )
        .into_iter()
        .find(|(w, _)| *w == wid)
        .map(|(_, f)| f)
}

#[test]
fn floating_window_toggles_to_fullscreen() {
    let (mut reactor, wid, space1, screen, _floating_frame) = reactor_with_floating_window();
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    let laid_out = laid_out_frame(&mut reactor, space1, screen, wid).expect("window laid out");
    assert!(
        laid_out.same_as(screen),
        "expected fullscreen {screen:?}, got {laid_out:?}"
    );
}

#[test]
fn floating_window_toggle_off_restore_previous_frame() {
    let (mut reactor, wid, space1, screen, floating_frame) = reactor_with_floating_window();
    // Turn on
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    // Turn off
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    let laid_out = laid_out_frame(&mut reactor, space1, screen, wid).expect("window laid out");
    assert!(
        laid_out.same_as(floating_frame),
        "expected restore to {floating_frame:?}, got {laid_out:?}"
    );
}

#[test]
fn directional_focus_exits_floating_fullscreen_only_when_enabled_and_focus_moves() {
    for enabled in [false, true] {
        for command in [
            LayoutCommand::ToggleFullscreen,
            LayoutCommand::ToggleFullscreenWithinGaps,
        ] {
            let (mut reactor, wid, space, screen, floating_frame) = reactor_with_floating_window();
            if enabled {
                let mut config = reactor.config.clone();
                config.settings.layout.exit_fullscreen_on_move_focus = true;
                reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
            }
            reactor.handle_test_layout_command(command);
            let fullscreen = laid_out_frame(&mut reactor, space, screen, wid).unwrap();
            assert!(!fullscreen.same_as(floating_frame));

            let before = reactor.layout_calculations.len();
            reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
            assert_eq!(reactor.layout_calculations.len(), before);
            assert!(laid_out_frame(&mut reactor, space, screen, wid).unwrap().same_as(fullscreen));

            let target = WindowId::new(1, 2);
            let workspace = reactor
                .layout_manager
                .layout_engine
                .workspaces()
                .active_workspace(space)
                .unwrap();
            reactor.add_test_window(target, WindowServerId::new(122), Some(space), floating_frame);
            assert!(reactor.assign_test_window_to_workspace(space, target, workspace));
            reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, target));
            reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, wid));
            let before = reactor.layout_calculations.len();
            reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));

            assert_eq!(
                reactor.layout_manager.layout_engine.focused_window(),
                Some(target)
            );
            let expected = if enabled { floating_frame } else { fullscreen };
            assert!(laid_out_frame(&mut reactor, space, screen, wid).unwrap().same_as(expected));
            assert_eq!(reactor.layout_calculations.len() - before, usize::from(enabled));
        }
    }
}

#[test]
fn directional_focus_arranges_the_fullscreen_source_display() {
    let (mut reactor, source, wid_server, left, right, frame, right_screen) =
        reactor_with_window_on_space1_two_displays();
    let left_screen = CGRect::new(CGPoint::ZERO, right_screen.size);
    let mut config = reactor.config.clone();
    config.settings.layout.exit_fullscreen_on_move_focus = true;
    config.settings.layout.gaps.outer.left = 30.;
    reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(left, source));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(left, source));
    let normal = laid_out_frame(&mut reactor, left, left_screen, source).unwrap();
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    assert!(
        laid_out_frame(&mut reactor, left, left_screen, source)
            .unwrap()
            .same_as(left_screen)
    );

    let before = reactor.layout_calculations.len();
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
    assert_eq!(reactor.raw_command_space(), Some(right));
    assert_eq!(reactor.layout_calculations.len(), before);
    assert!(
        laid_out_frame(&mut reactor, left, left_screen, source)
            .unwrap()
            .same_as(left_screen)
    );
    reactor.handle_event(focus_display_command(DisplaySelector::Direction(
        Direction::Left,
    )));
    assert_eq!(reactor.raw_command_space(), Some(left));

    let target = WindowId::new(1, 2);
    let workspace = reactor.test_workspace(right, 0);
    reactor.add_test_window(target, WindowServerId::new(122), Some(right), frame);
    assert!(reactor.assign_test_window_to_workspace(right, target, workspace));
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(right, target));
    let before = reactor.layout_calculations.len();
    reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));

    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(target)
    );
    assert_eq!(&reactor.layout_calculations[before..], &[left]);
    assert!(
        reactor
            .window_tx_store
            .get(&wid_server)
            .and_then(|record| record.target())
            .unwrap()
            .same_as(normal)
    );
}

#[test]
fn floating_window_toggles_to_fullscreen_within_gaps() {
    let (mut reactor, wid, space1, screen, _floating_frame) = reactor_with_floating_window();
    // Assymetric gaps to prevent swapped left/right or swapped width/height bugs from passing
    reactor.config.settings.layout.gaps.outer = OuterGaps {
        top: 10.,
        left: 20.,
        bottom: 30.,
        right: 40.,
    };
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreenWithinGaps);
    let expected = CGRect::new(
        CGPoint::new(screen.origin.x + 20., screen.origin.y + 10.),
        CGSize::new(screen.size.width - 20. - 40., screen.size.height - 10. - 30.),
    );
    let laid_out = laid_out_frame(&mut reactor, space1, screen, wid).expect("window laid out");
    assert!(
        laid_out.same_as(expected),
        "expected {expected:?}, got {laid_out:?}"
    );
}

fn menu_fullscreen_flags(
    reactor: &mut Reactor,
    rx: &mut crate::actor::Receiver<menu_bar::Event>,
) -> Vec<bool> {
    reactor.maybe_send_menu_update();
    let mut latest = None;
    while let Ok((_, event)) = rx.try_recv() {
        if let menu_bar::Event::Update(update) = event {
            latest = Some(update);
        }
    }
    let update = latest.expect("expected menu update");
    update.displays[0].workspaces.iter().map(|ws| ws.has_fullscreen).collect()
}

#[test]
fn menu_bar_reports_tiled_fullscreen_per_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_tx = Some(tx);

    assert!(!menu_fullscreen_flags(&mut reactor, &mut rx)[0]);

    for command in [
        LayoutCommand::ToggleFullscreen,
        LayoutCommand::ToggleFullscreenWithinGaps,
    ] {
        reactor.handle_test_layout_command(command.clone());
        assert!(menu_fullscreen_flags(&mut reactor, &mut rx)[0], "{command:?}");

        // Inactive workspaces keep reporting their fullscreen window.
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(1));
        let flags = menu_fullscreen_flags(&mut reactor, &mut rx);
        assert!(flags[0] && !flags[1], "{command:?}: {flags:?}");
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(0));

        reactor.handle_test_layout_command(command.clone());
        assert!(!menu_fullscreen_flags(&mut reactor, &mut rx)[0], "{command:?}");
    }
}

#[test]
fn menu_bar_ignores_fullscreen_toggle_on_empty_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_tx = Some(tx);

    reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    let flags = menu_fullscreen_flags(&mut reactor, &mut rx);
    assert!(!flags[0] && !flags[1], "{flags:?}");
}

#[test]
fn menu_bar_reports_floating_fullscreen() {
    let (mut reactor, _wid, _space, _screen, _frame) = reactor_with_floating_window();
    let (tx, mut rx) = crate::actor::channel();
    reactor.menu_tx = Some(tx);

    assert!(!menu_fullscreen_flags(&mut reactor, &mut rx)[0]);
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    assert!(menu_fullscreen_flags(&mut reactor, &mut rx)[0]);
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    assert!(!menu_fullscreen_flags(&mut reactor, &mut rx)[0]);
}

#[test]
fn binding_mode_changes_update_query_state_before_broadcast() {
    let mut reactor = test_reactor();
    let (tx, mut rx) = crate::actor::channel();
    reactor.channels.event_broadcaster = tx;
    let (menu_tx, mut menu_rx) = crate::actor::channel();
    reactor.menu_tx = Some(menu_tx);
    assert_eq!(reactor.binding_mode, "default");
    reactor.handle_loop_event(Event::BindingModeChanged { mode: "resize".into() });
    assert_eq!(reactor.binding_mode, "resize");
    assert_eq!(rx.try_recv().unwrap().1, BroadcastEvent::BindingModeChanged {
        previous_mode: "default".into(),
        mode: "resize".into(),
    });
    assert!(matches!(
        menu_rx.try_recv().unwrap().1,
        menu_bar::Event::BindingModeChanged(mode) if mode == "resize"
    ));
    reactor.handle_loop_event(Event::BindingModeChanged { mode: "resize".into() });
    assert!(rx.try_recv().is_err());
    assert!(menu_rx.try_recv().is_err());
    reactor.handle_loop_event(Event::BindingModeChanged { mode: "default".into() });
    assert!(matches!(
        menu_rx.try_recv().unwrap().1,
        menu_bar::Event::BindingModeChanged(mode) if mode == "default"
    ));
}

#[test]
fn overview_drop_rejects_missing_window_workspace_and_display_before_mutation() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.))],
        vec![Some(space)],
    ));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    let window = WindowId::new(1, 1);
    let workspaces = reactor.query_workspaces(Some(space));
    let source = reactor
        .layout_manager
        .layout_engine
        .workspaces()
        .workspace_for_window(&reactor.windows, space, window)
        .unwrap();
    let destination = workspaces.iter().find(|ws| ws.workspace_id != source).unwrap();
    let intent = OverviewDrop {
        window,
        workspace: destination.workspace_id,
        target: None,
        frame: None,
    };
    for (index, mut invalid) in
        [intent.clone(), intent.clone(), intent.clone()].into_iter().enumerate()
    {
        match index {
            0 => invalid.window = WindowId::new(1, 99),
            1 => invalid.workspace = crate::model::VirtualWorkspaceId::default(),
            _ => {
                invalid.target = Some((
                    WindowId::new(1, 99),
                    crate::layout_engine::WindowDropAction::Stack,
                ))
            }
        }
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        let before = reactor.layout_calculations.len();
        reactor.handle_event(Event::OverviewDrop { intent: invalid, reply });
        assert!(!rx.recv().unwrap());
        assert_eq!(reactor.layout_calculations.len(), before);
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().workspace_for_window(
                &reactor.windows,
                space,
                window
            ),
            Some(source)
        );
    }
    let screens = std::mem::take(&mut reactor.space_state.screens);
    let removed = intent.clone();
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::OverviewDrop { intent: removed, reply });
    assert!(!rx.recv().unwrap());
    assert_eq!(reactor.layout_calculations.len(), before);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().workspace_for_window(
            &reactor.windows,
            space,
            window
        ),
        Some(source)
    );
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    reactor.space_state.screens = screens;
    reactor.handle_event(Event::OverviewDrop { intent, reply });
    assert!(rx.recv().unwrap());
    assert_ne!(
        reactor.layout_manager.layout_engine.workspaces().workspace_for_window(
            &reactor.windows,
            space,
            window
        ),
        Some(source)
    );
}

#[test]
fn overview_cross_display_drop_arranges_only_source_and_destination_spaces() {
    let (mut apps, mut reactor) = test_context();
    let source = SpaceId::new(1);
    let destination = SpaceId::new(2);
    reactor.handle_event(space_state_event(
        vec![
            CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.)),
            CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1200., 900.)),
            CGRect::new(CGPoint::new(2200., 0.), CGSize::new(1000., 800.)),
        ],
        vec![Some(source), Some(destination), Some(SpaceId::new(3))],
    ));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    let window = WindowId::new(1, 1);
    let target = reactor.query_workspaces(Some(destination))[1].workspace_id;
    let intent = OverviewDrop {
        window,
        workspace: target.clone(),
        target: None,
        frame: None,
    };
    let (reply, rx) = std::sync::mpsc::sync_channel(1);
    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::OverviewDrop { intent, reply });
    assert!(rx.recv().unwrap());
    assert_eq!(&reactor.layout_calculations[before..], &[source, destination]);
    assert!(
        reactor
            .window_tx_store
            .get(&reactor.test_window_server_id(window))
            .and_then(|record| record.target())
            .is_some_and(|frame| frame.origin.x >= 1000.0)
    );
    assert_eq!(
        reactor
            .layout_manager
            .layout_engine
            .workspaces()
            .workspace_for_window(&reactor.windows, destination, window)
            .unwrap(),
        target
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().workspace_for_window(
            &reactor.windows,
            source,
            window
        ),
        None
    );
    apps.simulate_until_quiet(&mut reactor);
    for (wid, space) in [(window, destination), (WindowId::new(1, 2), source)] {
        let screen = reactor.space_state.screen_by_space(space).unwrap().frame;
        let expected = laid_out_frame(&mut reactor, space, screen, wid).unwrap();
        assert!(apps.windows[&wid].frame.same_as(expected));
    }
}

#[test]
fn overview_selects_exact_display_workspace_without_back_and_forth() {
    let mut settings = crate::common::config::VirtualWorkspaceSettings::default();
    settings.workspace_auto_back_and_forth = true;
    let mut reactor = test_reactor_with_workspace_settings(&settings);
    let left_space = SpaceId::new(1);
    let right_space = SpaceId::new(2);
    reactor.handle_event(space_state_event(
        vec![
            CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.)),
            CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 1000.)),
        ],
        vec![Some(left_space), Some(right_space)],
    ));
    let right = reactor.query_workspaces(Some(right_space));
    let left_active =
        reactor.layout_manager.layout_engine.workspaces().active_workspace(left_space);
    let target = right[1].workspace_id;
    reactor.handle_event(Event::OverviewSelectWorkspace {
        display: "test-display-1".into(),
        workspace: target.clone(),
        window: None,
        transition: None,
    });
    let selected = reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space);
    assert_ne!(selected, Some(right[0].workspace_id));
    assert_eq!(selected, Some(target));
    let before = reactor.layout_calculations.len();
    reactor.handle_event(Event::OverviewSelectWorkspace {
        display: "test-display-1".into(),
        workspace: target,
        window: None,
        transition: None,
    });
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space),
        selected
    );
    assert_eq!(reactor.layout_calculations.len(), before);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(left_space),
        left_active
    );
    reactor.handle_event(Event::OverviewSelectWorkspace {
        display: "test-display-1".into(),
        workspace: crate::model::VirtualWorkspaceId::default(),
        window: None,
        transition: None,
    });
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(right_space),
        selected
    );
}

#[test]
fn mission_control_keeps_display_remaps_when_a_newer_membership_sample_arrives() {
    for transition in 0..3 {
        let (mut reactor, wid, wsid, origin, _, frame) = reactor_with_window_on_space1();
        let workspace = reactor.test_workspace_for_window(origin, wid).unwrap();
        let target = SpaceId::new(39);
        reactor.handle_event(Event::MissionControlNativeEntered);
        let mut remapped =
            forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
        remapped.space_remaps.push((origin, target));
        remapped.should_force_refresh_layout = true;
        remapped.active_window_spaces.insert(wsid, target);
        reactor.handle_event(Event::SpaceStateChanged(remapped.clone()));
        if transition == 2 {
            reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
            reactor.handle_event(Event::MissionControlNativeExited);
            assert!(reactor.refreshes_blocked());
        }
        let mut latest =
            forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
        if transition == 0 {
            latest.revision = remapped.revision;
        }
        latest.active_window_spaces.insert(wsid, target);
        if transition == 2 {
            assert_eq!(
                reactor
                    .pending_space_change
                    .as_ref()
                    .map(|pending| pending.space_remaps.clone()),
                Some(vec![(origin, target)]),
                "a sample superseded by an invalidation must keep its remap for the next one"
            );
        }
        reactor.handle_event(Event::SpaceStateChanged(latest.clone()));
        // A redelivered older sample must neither replace the newer one nor duplicate remaps.
        reactor.handle_event(Event::SpaceStateChanged(remapped));
        let held = reactor
            .pending_space_change
            .as_ref()
            .map(|pending| (pending.revision, pending.space_remaps.clone()));
        if transition == 2 {
            assert_eq!(
                held, None,
                "the newer sample commits once Mission Control has exited"
            );
            assert_eq!(reactor.space_state.revision, latest.revision);
        } else {
            assert_eq!(held, Some((latest.revision, vec![(origin, target)])));
        }
        crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![target.get()]));
        reactor.handle_event(Event::MissionControlNativeExited);
        crate::sys::window_server::set_window_spaces_override(wsid, None);
        assert_eq!(reactor.test_workspace_for_window(target, wid), Some(workspace));
        assert_eq!(reactor.workspace_command_space(), Some(target));
        reactor.pending_space_change = Some(latest);
        reactor.space_state.revision += 1;
        reactor.commit_test(|reactor, changes| reactor.try_apply_pending_space_change(changes));
        assert!(reactor.pending_space_change.is_none());
    }
}

#[test]
fn sample_superseded_before_it_is_handled_keeps_its_remap_for_the_next_sample() {
    let (mut reactor, wid, wsid, origin, _, frame) = reactor_with_window_on_space1();
    let workspace = reactor.test_workspace_for_window(origin, wid).unwrap();
    let target = SpaceId::new(39);
    // The producer already advanced its Space history when it sampled the replug, then
    // invalidated again before the reactor dequeued the sample. Later samples cannot
    // repeat the remap.
    let mut remapped =
        forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
    remapped.space_remaps.push((origin, target));
    remapped.should_force_refresh_layout = true;
    remapped.active_window_spaces.insert(wsid, target);
    reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
    reactor.handle_event(Event::SpaceStateChanged(remapped));
    assert!(reactor.refreshes_blocked());
    assert_eq!(
        reactor.test_workspace_for_window(origin, wid),
        Some(workspace),
        "a superseded sample must not be committed"
    );

    let mut latest = forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
    latest.active_window_spaces.insert(wsid, target);
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![target.get()]));
    reactor.handle_event(Event::SpaceStateChanged(latest));
    crate::sys::window_server::set_window_spaces_override(wsid, None);
    assert!(!reactor.refreshes_blocked());
    assert!(reactor.pending_space_change.is_none());
    assert_eq!(reactor.test_workspace_for_window(target, wid), Some(workspace));
    assert_eq!(reactor.workspace_command_space(), Some(target));
}

#[test]
fn inconclusive_membership_never_becomes_authoritative_by_retry_exhaustion() {
    use crate::actor::spaces::REFRESH_MAX_RETRIES;
    let (mut reactor, wid, wsid, origin, _, frame) = reactor_with_window_on_space1();
    let workspace = reactor.test_workspace_for_window(origin, wid).unwrap();
    let target = SpaceId::new(39);
    for _ in 0..REFRESH_MAX_RETRIES * 2 {
        let mut sample =
            forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
        sample.display_set_changed = true;
        sample.should_force_refresh_layout = true;
        reactor.handle_event(Event::SpaceStateChanged(sample));
        assert!(reactor.refreshes_blocked());
        assert_eq!(reactor.test_workspace_for_window(origin, wid), Some(workspace));
    }
    let mut complete =
        forwarded_space_state(make_screen_snapshots(vec![frame], vec![Some(target)]));
    complete.membership_complete = true;
    complete.active_window_spaces.insert(wsid, target);
    reactor.handle_event(Event::SpaceStateChanged(complete));
    assert!(!reactor.refreshes_blocked());
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(target));
}

#[test]
fn duplicate_minimize_suspends_geometry_and_preserves_inactive_assignment() {
    for tiled in [false, true] {
        let (mut reactor, wid, _wsid, space, inactive, screen) = reactor_with_window_on_space1();
        if tiled {
            reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
        } else {
            let workspace = reactor.test_workspace(inactive, 0);
            assert!(reactor.assign_test_window_to_workspace(inactive, wid, workspace));
        }
        reactor.windows.window_mut(wid).unwrap().info.is_minimized = true;

        assert_eq!(has_window_in_layout(&mut reactor, space, screen, wid), tiled);

        let before = reactor.layout_calculations.len();
        reactor.handle_event(Event::WindowMinimized(wid));
        assert_eq!(reactor.layout_calculations.len() - before, usize::from(tiled));
        reactor.handle_event(Event::WindowMinimized(wid));
        assert_eq!(reactor.layout_calculations.len() - before, usize::from(tiled));

        assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
        assert!(reactor.windows.workspace_for_window(wid).is_some());
        reactor.windows.debug_assert_invariants();
    }
}
#[test]
fn authoritative_snapshot_repairs_hidden_window_stale_in_active_layout() {
    let (mut reactor, moved, moved_wsid, active_space, inactive_space, frame) =
        reactor_with_window_on_space1();
    let retained = WindowId::new(moved.pid, 2);
    let retained_wsid = WindowServerId::new(102);
    let active_workspace = reactor.test_workspace(active_space, 0);
    reactor.assign_test_window_to_active_workspace(active_space, moved);
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(active_space, moved));
    reactor.add_test_window(retained, retained_wsid, Some(active_space), frame);
    assert!(reactor.assign_test_window_to_workspace(active_space, retained, active_workspace,));
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(active_space, retained));

    reactor.windows.mark_window_visible(WindowServerId::new(99999));
    let queries = crate::sys::window_server::window_space_query_count();
    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_authoritative_active_window_snapshot(
            changes,
            vec![
                (moved_wsid, Some(active_space)),
                (retained_wsid, Some(active_space)),
            ],
            false,
            &[],
        )
    });
    assert_eq!(crate::sys::window_server::window_space_query_count(), queries);
    reactor.windows.mark_window_hidden(moved_wsid);
    reactor.mark_test_window_visible_in_space(retained_wsid, active_space);
    crate::sys::window_server::set_window_spaces_override(
        moved_wsid,
        Some(vec![inactive_space.get()]),
    );

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_authoritative_active_window_snapshot(
            changes,
            vec![(retained_wsid, Some(active_space))],
            false,
            &[],
        )
    });

    assert_eq!(
        crate::sys::window_server::window_space_query_count(),
        queries + 1
    );
    crate::sys::window_server::set_window_spaces_override(moved_wsid, None);

    assert_eq!(reactor.assigned_space_for_window_id(moved), Some(inactive_space));
    assert!(reactor.test_workspace_for_window(active_space, moved).is_none());
    assert!(reactor.test_workspace_for_window(inactive_space, moved).is_some());
    assert!(!has_window_in_layout(&mut reactor, active_space, frame, moved));
    assert!(has_window_in_layout(&mut reactor, active_space, frame, retained));
}

#[test]
fn close_and_native_hide_inventory_retile_survivors_without_duplicate_arrange() {
    for native_hide in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let closed = WindowId::new(1, 2);
        let survivors = [WindowId::new(1, 1), WindowId::new(1, 3)];

        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
        let closed_wsid = reactor.test_window_server_id(closed);
        let before = apps.windows[&survivors[0]].frame;

        if native_hide {
            // Some apps order a closed window out without emitting WindowClosed or an AX
            // destruction notification. An inventory following the native hide is then
            // the only opportunity to retire its stale layout slot.
            let queries = crate::sys::window_server::window_space_query_count();
            let arrangements = reactor.layout_calculations.len();
            for event in [
                Event::WindowServerHidden(closed_wsid),
                Event::WindowServerHidden(closed_wsid),
                Event::WindowServerUnhidden(closed_wsid),
            ] {
                reactor.handle_event(event);
            }
            assert_eq!(
                apps.requests()
                    .iter()
                    .filter(|request| matches!(request, Request::RefreshWindowInventory(_)))
                    .count(),
                1
            );
            assert_eq!(crate::sys::window_server::window_space_query_count(), queries);
            assert_eq!(reactor.layout_calculations.len(), arrangements);
            assert!(reactor.windows.contains_window(closed));
            crate::sys::window_server::set_window_ordered_in_override(closed_wsid, Some(false));
            reactor.discover_test_windows(1, vec![], survivors.to_vec());
            crate::sys::window_server::set_window_ordered_in_override(closed_wsid, None);
        } else {
            let arrangements = reactor.layout_calculations.len();
            reactor.handle_event(Event::WindowClosed(closed_wsid));
            assert_eq!(reactor.layout_calculations.len() - arrangements, 1);
            reactor.handle_event(Event::WindowClosed(closed_wsid));
            assert_eq!(reactor.layout_calculations.len() - arrangements, 1);
        }
        assert!(reactor.windows.record(closed).is_none());
        apps.simulate_until_quiet(&mut reactor);

        let layout = test_layout(&mut reactor, space, screen);
        assert_eq!(layout.len(), 2);
        for wid in survivors {
            let expected = layout.iter().find(|(candidate, _)| *candidate == wid).unwrap().1;
            assert!(
                apps.windows[&wid].frame.same_as(expected),
                "surviving window {wid:?} kept a stale frame after close"
            );
        }
        assert!(!before.same_as(apps.windows[&survivors[0]].frame));
        let before = reactor.layout_calculations.len();
        reactor.handle_event(Event::ApplicationThreadTerminated(1));
        assert!(reactor.test_active_workspace_windows(space).is_empty());
        reactor.handle_event(Event::ApplicationThreadTerminated(1));
        assert_eq!(reactor.layout_calculations.len(), before);
        reactor.windows.debug_assert_invariants();
    }
}

#[test]
fn inventory_negatives_require_native_authority_even_when_hidden() {
    use crate::model::window_store::InventoryWindowObservation;
    for (invalidated, inactive) in [(false, false), (true, false), (true, true)] {
        for visible in [true, false] {
            for (suitable, ordered_in, retired) in [
                (Some(true), Some(false), invalidated && !inactive),
                (Some(true), Some(true), false),
                (Some(true), None, false),
                (None, Some(true), false),
                (None, None, false),
                (Some(false), None, !inactive),
                (None, Some(false), !inactive),
            ] {
                let (mut reactor, wid, wsid, _, _, _) = reactor_with_window_on_space1();
                if invalidated {
                    reactor.handle_event(Event::WindowInvalidated(
                        wid,
                        super::WindowInvalidationSource::StaleAxElement,
                    ));
                }
                reactor.windows.observe_native_visibility(wsid, visible);
                let result = reactor.windows.inventory_retirements(
                    wid.pid,
                    [],
                    |_| inactive,
                    |_, _| InventoryWindowObservation {
                        info: None,
                        suitable,
                        ordered_in,
                    },
                );
                assert_eq!(result, if retired { vec![wid] } else { vec![] });
                assert!(reactor.windows.contains_window(wid));
            }
        }
    }
}

#[test]
fn inventory_observes_only_eligible_omitted_windows() {
    use crate::model::window_store::InventoryWindowObservation;
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(5));
    let windows: Vec<_> = (1..=5).map(|index| WindowId::new(1, index)).collect();
    reactor.windows.window_mut(windows[2]).unwrap().info.is_minimized = true;
    reactor.windows.suspend_window_to_native_fullscreen(
        windows[4],
        None,
        Some(space),
        SpaceId::new(99),
        NativeFullscreenTransition::Suspended,
    );
    let omitted_wsid = reactor.test_window_server_id(windows[1]);
    let mut observed = Vec::new();
    let retired = reactor.windows.inventory_retirements(
        1,
        [windows[0]],
        |wid| wid == windows[3],
        |wsid, _| {
            observed.push(wsid);
            InventoryWindowObservation {
                info: None,
                suitable: None,
                ordered_in: Some(false),
            }
        },
    );
    assert_eq!(observed, vec![omitted_wsid]);
    assert_eq!(retired, vec![windows[1]]);
    reactor.windows.debug_assert_invariants();
}

#[test]
fn topology_snapshot_preserves_workspace_placement_with_incomplete_delta() {
    // Reused ID, removed display, and stable ownership during unrelated churn.
    for (scenario, early_move) in (0..5).flat_map(|scenario| [(scenario, false), (scenario, true)])
    {
        let (mut apps, mut reactor) = test_context_with_workspace_count(4);
        let old = SpaceId::new(1);
        let destination = SpaceId::new(327);
        let frame = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let mut before =
            make_screen_snapshots(vec![frame, frame], vec![Some(old), Some(destination)]);
        before[0].display_uuid = "external".into();
        before[1].display_uuid = "builtin".into();
        before[1].frame.origin.x = 1000.;
        if scenario == 0 {
            before.pop();
        }
        reactor.handle_event(space_state_event_from_screens(before.clone()));
        reactor.config.virtual_workspaces.app_rules =
            vec![crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp44".into()),
                workspace: Some(WorkspaceSelector::Index(0)),
                ..Default::default()
            }];
        apps.make_app_and_settle(&mut reactor, 44, make_windows(2));
        let windows = [WindowId::new(44, 1), WindowId::new(44, 2)];
        for (index, wid) in windows.into_iter().enumerate() {
            let workspace = reactor.test_workspace(old, index + 1);
            assert!(reactor.assign_test_window_to_workspace(old, wid, workspace));
        }
        let original_old_workspace = reactor.test_workspace(old, 3);
        let active = reactor.test_workspace(destination, 3);
        assert!(reactor.set_test_active_workspace(destination, active));
        let after = match scenario {
            0 => {
                let mut screens = before.clone();
                screens[0].space = Some(destination);
                let mut builtin = screens[0].clone();
                builtin.display_uuid = "builtin".into();
                builtin.id = crate::sys::screen::ScreenId::new(2);
                builtin.space = Some(old);
                screens.push(builtin);
                screens
            }
            1 => vec![before[1].clone()],
            4 => {
                let mut screens = before;
                screens[0].space = Some(SpaceId::new(5));
                screens[1].frame.origin.x += 50.;
                screens
            }
            _ => before,
        };
        let mut snapshot = forwarded_space_state(after);
        snapshot.display_set_changed = scenario != 3;
        snapshot.should_force_refresh_layout = scenario != 3;
        snapshot.membership_complete = true;
        if scenario == 4 {
            snapshot.display_space_ids.insert("external".into(), vec![old, SpaceId::new(5)]);
        }
        snapshot.space_remaps.clear();
        snapshot.active_window_spaces.clear();
        for wid in windows {
            crate::sys::window_server::set_window_spaces_override(
                reactor.test_window_server_id(wid),
                Some(vec![destination.get()]),
            );
            snapshot
                .active_window_spaces
                .insert(reactor.test_window_server_id(wid), destination);
        }
        if early_move {
            for wid in windows {
                reactor.handle_event(Event::WindowServerAppeared(
                    reactor.test_window_server_id(wid),
                    destination,
                    SpaceEventKind::User,
                ));
                assert_eq!(reactor.assigned_space_for_window_id(wid), Some(old));
            }
            for wid in windows {
                for x in [1100., 1200.] {
                    reactor.handle_event(Event::WindowFrameChanged(
                        wid,
                        CGRect::new(CGPoint::new(x, 100.), CGSize::new(800., 600.)),
                        None,
                        Requested(false),
                        Some(MouseState::Up),
                    ));
                }
            }
            reactor.discover_test_windows(44, vec![], windows.to_vec());
            for wid in windows {
                assert_eq!(reactor.assigned_space_for_window_id(wid), Some(old));
            }
            if scenario == 1 {
                let manual = reactor.test_workspace(destination, 0);
                assert!(reactor.assign_test_window_to_workspace(destination, windows[1], manual));
            }
            reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
            snapshot.revision = next_test_topology_revision();
        }
        if early_move && scenario == 0 {
            let mut incomplete = snapshot.clone();
            incomplete.membership_complete = false;
            incomplete.active_window_spaces.clear();
            reactor.handle_event(Event::SpaceStateChanged(incomplete));
            assert!(
                reactor.refreshes_blocked(),
                "deferred geometry cannot authorize writes"
            );
            apps.simulate_until_quiet(&mut reactor);
            for wid in windows {
                assert_eq!(reactor.assigned_space_for_window_id(wid), Some(old));
            }
            snapshot.revision = next_test_topology_revision();
            snapshot.display_set_changed = false;
            snapshot.should_force_refresh_layout = false;
        }
        reactor.handle_event(Event::SpaceStateChanged(snapshot));
        for (index, wid) in windows.into_iter().enumerate() {
            crate::sys::window_server::set_window_spaces_override(
                reactor.test_window_server_id(wid),
                None,
            );
            assert_eq!(reactor.assigned_space_for_window_id(wid), Some(destination));
            let ordinal = if early_move && scenario == 1 && index == 1 {
                0 // A manual placement after the early native event wins.
            } else if scenario >= 2 {
                3
            } else {
                index + 1
            };
            let expected = reactor.test_workspace(destination, ordinal);
            assert_eq!(
                reactor.test_workspace_for_window(destination, wid),
                Some(expected),
                "scenario {scenario}, early move {early_move}"
            );
        }
        if scenario == 0 {
            assert_eq!(reactor.test_workspace(old, 3), original_old_workspace);
        }
        if scenario == 3 && early_move {
            let mut later = forwarded_space_state(vec![reactor.space_state.screens[1].clone()]);
            later.display_set_changed = true;
            later.should_force_refresh_layout = true;
            later.membership_complete = true;
            for wid in windows {
                later
                    .active_window_spaces
                    .insert(reactor.test_window_server_id(wid), destination);
            }
            reactor.handle_event(Event::SpaceStateChanged(later));
            for wid in windows {
                assert_eq!(reactor.test_workspace_for_window(destination, wid), Some(active));
            }
        }
    }
}

#[test]
fn stack_tabs_follow_focus_without_arranging_windows() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.config.settings.ui.stack_line.enabled = true;
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    reactor.handle_events(apps.make_app(1, make_windows(2)));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_test_layout_command(LayoutCommand::ToggleStack);
    apps.simulate_until_quiet(&mut reactor);
    let (tx, mut rx) = actor::channel();
    reactor.channels.stack_line_tx = Some(tx);
    let first = WindowId::new(1, 1);
    let second = WindowId::new(1, 2);
    for window in [second, first, first] {
        reactor.handle_event(Event::WindowServerFocusChanged(window, space, None));
        let (_, stack_line::Event::GroupsUpdated { groups, .. }) =
            rx.try_recv().expect("focus-only changes must publish fresh tab selection")
        else {
            panic!("expected tab groups");
        };
        assert!(groups.iter().any(|group| {
            group.tabs.get(group.selected_index).is_some_and(|tab| tab.window_id == window)
        }));
        assert!(
            !apps
                .requests()
                .iter()
                .any(|request| matches!(request, Request::SetWindowFrames(..))),
            "focus must not arrange windows"
        );
    }
}

type Inbox<T> = actor::Receiver<T>;

/// Three offset windows in a stack, with tab and broadcast events captured from the start.
fn stacked_reactor(
    horizontal: bool,
) -> (Apps, Reactor, Inbox<stack_line::Event>, Inbox<BroadcastEvent>) {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
    reactor.config.settings.layout.stack.stack_offset = 40.0;
    reactor.handle_event(space_state_event(vec![screen], vec![Some(SpaceId::new(1))]));
    reactor.handle_events(apps.make_app(1, make_windows(3)));
    apps.simulate_until_quiet(&mut reactor);
    let (tabs_tx, tabs) = actor::channel();
    let (events_tx, events) = actor::channel();
    reactor.channels.stack_line_tx = Some(tabs_tx);
    reactor.channels.event_broadcaster = events_tx;
    reactor.handle_test_layout_command(LayoutCommand::ToggleStack);
    if horizontal {
        reactor.handle_test_layout_command(LayoutCommand::ToggleOrientation);
    }
    apps.simulate_until_quiet(&mut reactor);
    (apps, reactor, tabs, events)
}

fn last_groups(rx: &mut Inbox<stack_line::Event>) -> Option<Vec<stack_line::GroupInfo>> {
    std::iter::from_fn(|| rx.try_recv().ok())
        .filter_map(|(_, event)| match event {
            stack_line::Event::GroupsUpdated { groups, .. } => Some(groups),
            _ => None,
        })
        .last()
}

#[test]
fn stack_tabs_publish_in_on_screen_order_and_follow_focus() {
    for horizontal in [true, false] {
        let (mut apps, mut reactor, mut tabs, mut events) = stacked_reactor(horizontal);
        let along = |reactor: &Reactor, window: WindowId| {
            let origin = reactor.windows.window(window).unwrap().frame_monotonic.origin;
            if horizontal { origin.x } else { origin.y }
        };
        for idx in [3, 1, 2] {
            let focused = WindowId::new(1, idx);
            reactor.handle_event(Event::WindowServerFocusChanged(focused, SpaceId::new(1), None));
            let [group] = &last_groups(&mut tabs).unwrap()[..] else {
                panic!()
            };
            assert_eq!(group.horizontal, horizontal);
            let at: Vec<_> = group.tabs.iter().map(|t| along(&reactor, t.window_id)).collect();
            assert!(at.len() == 3 && at.windows(2).all(|p| p[0] < p[1]), "{at:?}");
            assert_eq!(group.tabs[group.selected_index].window_id, focused);
        }
        // A tab click focuses its window.
        let clicked = WindowId::new(1, 3);
        reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
            window_id: clicked.into(),
            window_server_id: None,
        })));
        apps.simulate_until_quiet(&mut reactor);
        let [group] = &last_groups(&mut tabs).unwrap()[..] else {
            panic!()
        };
        assert_eq!(group.tabs[group.selected_index].window_id, clicked);
        // Clients have always received vertical stacks bottom to top.
        let stack = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|(_, event)| match event {
                BroadcastEvent::StacksChanged { mut stacks, .. } => stacks.pop(),
                _ => None,
            })
            .last()
            .unwrap();
        let mut expected: Vec<_> =
            group.tabs.iter().map(|t| t.window_id.to_debug_string()).collect();
        if !horizontal {
            expected.reverse();
        }
        assert_eq!(stack.windows, expected);
    }
}

#[test]
fn toggling_stack_tabs_reserves_and_publishes_only_while_enabled() {
    let (mut apps, mut reactor, mut tabs, mut events) = stacked_reactor(false);
    let left = |reactor: &Reactor| {
        reactor.windows.window(WindowId::new(1, 1)).unwrap().frame_monotonic.origin.x
    };
    let enabled_left = left(&reactor);
    last_groups(&mut tabs);
    for enabled in [false, true] {
        while events.try_recv().is_ok() {}
        let mut config = reactor.config.clone();
        config.settings.ui.stack_line.enabled = enabled;
        reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
        reactor.handle_event(Event::WindowServerFocusChanged(
            WindowId::new(1, 2),
            SpaceId::new(1),
            None,
        ));
        apps.simulate_until_quiet(&mut reactor);
        // A vertical stack's bar sits on its left edge.
        assert_eq!(enabled_left - left(&reactor), if enabled { 0.0 } else { 28.0 });
        assert_eq!(last_groups(&mut tabs).map(|g| g.len()), enabled.then_some(1));
        assert!(
            std::iter::from_fn(|| events.try_recv().ok()).any(|(_, event)| matches!(
                event,
                BroadcastEvent::StacksChanged { stacks, .. }
                    if stacks.len() == 1 && stacks[0].total_count == 3
            )),
            "IPC clients must receive stack data with the overlay enabled={enabled}"
        );
    }
    reactor.handle_test_layout_command(LayoutCommand::ToggleStack);
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(
        last_groups(&mut tabs),
        Some(Vec::new()),
        "unstacked spaces drop their bars"
    );
}

#[test]
fn stack_tabs_keep_fullscreen_suppression_when_another_display_has_focus() {
    let (mut apps, mut reactor, mut tabs, _) = stacked_reactor(false);
    let first = SpaceId::new(1);
    let second = SpaceId::new(2);
    reactor.handle_test_layout_command(LayoutCommand::ToggleFullscreen);
    apps.simulate_until_quiet(&mut reactor);
    let left = CGRect::new(CGPoint::ZERO, CGSize::new(1000.0, 1000.0));
    let right = CGRect::new(CGPoint::new(1000.0, 0.0), left.size);
    reactor.handle_event(space_state_event_with(
        vec![left, right],
        vec![Some(first), Some(second)],
        |state| {
            state.command_space = Some(second);
            state.menu_bar_space = Some(second);
        },
    ));
    assert_eq!(reactor.workspace_command_space(), Some(second));
    for focus_only in [true, false] {
        while tabs.try_recv().is_ok() {}
        if focus_only {
            reactor.refresh_stack_tabs(first);
        } else {
            reactor.arrange_test(false, None);
        }
        let fullscreen =
            std::iter::from_fn(|| tabs.try_recv().ok()).find_map(|(_, event)| match event {
                stack_line::Event::GroupsUpdated {
                    space_id,
                    active_workspace_for_space_has_fullscreen,
                    ..
                } if space_id == first => Some(active_workspace_for_space_has_fullscreen),
                _ => None,
            });
        assert_eq!(fullscreen, Some(true), "focus-only: {focus_only}");
    }
}

#[test]
fn dragging_a_stack_tab_reorders_the_published_stack() {
    for mode in [LayoutMode::Traditional, LayoutMode::Stack] {
        let (mut apps, mut reactor, mut tabs, _) = stacked_reactor(false);
        if mode == LayoutMode::Stack {
            reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                workspace: None,
                mode,
            });
            apps.simulate_until_quiet(&mut reactor);
        }
        let order = |groups: Option<Vec<stack_line::GroupInfo>>| {
            let groups = groups.unwrap();
            let group = groups.iter().max_by_key(|g| g.tabs.len()).unwrap();
            group.tabs.iter().map(|t| t.window_id).collect::<Vec<_>>()
        };
        reactor.refresh_stack_tabs(SpaceId::new(1));
        let before = order(last_groups(&mut tabs));
        assert_eq!(before.len(), 3, "{mode:?}");
        reactor.handle_event(Event::Command(Command::Layout(LayoutCommand::MoveStackTab {
            window: before[0].into(),
            target: before[2].into(),
        })));
        apps.simulate_until_quiet(&mut reactor);
        let mut expected = before.clone();
        expected.rotate_left(1);
        assert_eq!(order(last_groups(&mut tabs)), expected, "{mode:?}");
    }
}

#[test]
fn topology_revocation_protects_windows_before_queued_invalidation_is_delivered() {
    let (mut reactor, wid, wsid, space, _, frame) = reactor_with_window_on_space1();
    // Use the real authority's shared record, but intentionally delay its queued
    // invalidation behind stale AX, WindowServer and controller observations.
    let (events, mut invalidations) = actor::channel();
    let (wm, _) = actor::channel();
    let (spaces, sender) = crate::actor::spaces::SpacesActor::new_for_tests(events, wm);
    let (controller, _) = actor::channel();
    reactor.handle_event(Event::RegisterSenders {
        wm: controller,
        spaces: sender.clone(),
        topology_guard: spaces.topology_guard(),
    });
    reactor.space_state.revision = 0;
    sender.send(crate::actor::spaces::Event::SystemWillSleep);
    let mut running = std::pin::pin!(spaces.run());
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(running.as_mut(), &mut context).is_pending());
    let invalidation = invalidations.try_recv().unwrap().1;
    let before = reactor.layout_manager.layout_engine.serialize_to_string(&reactor.windows);
    for event in [
        Event::WindowServerAppeared(wsid, space, SpaceEventKind::User),
        Event::WindowServerDestroyed(wsid, space, SpaceEventKind::User),
        Event::WindowInvalidated(wid, super::WindowInvalidationSource::InvalidUiElement),
        Event::WindowDestroyed(wid),
        Event::WindowClosed(wsid),
        Event::WindowServerHidden(wsid),
        Event::WindowFrameChanged(
            wid,
            CGRect::new(CGPoint::new(4000., 4000.), frame.size),
            None,
            Requested(false),
            None,
        ),
        Event::Command(Command::Layout(LayoutCommand::ToggleWindowFloating)),
    ] {
        reactor.handle_loop_event(event);
        assert!(reactor.windows.contains_window(wid));
        assert_eq!(reactor.assigned_space_for_window_id(wid), Some(space));
        assert_eq!(
            reactor.layout_manager.layout_engine.serialize_to_string(&reactor.windows),
            before
        );
    }
    let mut stale = reactor.space_state.clone();
    stale.screens.clear();
    reactor.handle_loop_event(Event::SpaceStateChanged(stale));
    assert!(
        !reactor.space_state.screens.is_empty(),
        "an older snapshot cannot release the quarantine"
    );
    assert!(reactor.refreshes_blocked());
    assert!(!reactor.arrange_test(false, None));
    reactor.handle_loop_event(invalidation);
    assert!(reactor.refreshes_blocked());
    // Even a fresh native revision cannot authorize old geometry while its membership
    // is incomplete. A newly registered app must inherit the same revoked authority.
    let mut recovered = reactor.space_state.clone();
    let target = SpaceId::new(99);
    recovered.authoritative = true;
    recovered.screens[0].space = Some(target);
    recovered.display_space_ids.clear();
    recovered
        .display_space_ids
        .insert(recovered.screens[0].display_uuid.clone(), vec![target]);
    recovered.active_spaces = [target].into_iter().collect();
    recovered.display_set_changed = true;
    recovered.should_force_refresh_layout = true;
    recovered.membership_complete = false;
    recovered.active_window_spaces.clear();
    reactor.handle_loop_event(Event::SpaceStateChanged(recovered.clone()));
    assert!(reactor.refreshes_blocked());
    let mut apps = Apps::new();
    reactor.handle_events(apps.make_app(999, vec![]));
    assert!(!reactor.apps[&999].handle.can_write_frames());
    // A complete same-revision sample replaces pending observations and releases the hold.
    recovered.membership_complete = true;
    recovered.active_window_spaces.insert(wsid, target);
    reactor.handle_loop_event(Event::SpaceStateChanged(recovered));
    assert!(!reactor.refreshes_blocked());
    assert!(reactor.apps[&999].handle.can_write_frames());
    assert_eq!(reactor.assigned_space_for_window_id(wid), Some(target));
    assert!(reactor.windows.contains_window(wid));
}

/// Two displays on one Space each: D1 holds A and B in workspace 0 and E in workspace 1; D2
/// holds C and D in workspace 0 and F in workspace 2. D2 is unplugged (macOS merges every window
/// onto D1's Space) and plugged back in under a new Space id.
fn unplug_and_replug_second_display(
    between: impl FnOnce(&mut Reactor, &[WindowId; 6], SpaceId),
) -> (Reactor, [WindowId; 6], SpaceId, SpaceId) {
    let mut reactor = test_reactor_with_workspace_count(3);
    let (a, b, returned) = (SpaceId::new(901), SpaceId::new(902), SpaceId::new(903));
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.));
    let right = CGRect::new(CGPoint::new(1000., 0.), left.size);
    reactor.handle_loop_event(space_state_event_with(
        vec![left, right],
        vec![Some(a), Some(b)],
        |s| {
            s.display_set_changed = true;
            s.membership_complete = true;
        },
    ));
    let display = reactor.space_state.screens[1].display_uuid.clone();
    reactor.add_test_app(91);
    let place = |reactor: &mut Reactor, idx, space, frame, workspace| {
        let wid = WindowId::new(91, idx);
        reactor.add_test_window(wid, WindowServerId::new(910_000 + idx), Some(space), frame);
        reactor.assign_test_window_to_active_workspace(space, wid);
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(space, wid));
        if workspace != 0 {
            reactor.handle_test_workspace_command(space, &LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(workspace),
                follow: false,
                window_id: Some(wid.idx.get()),
            });
        }
        wid
    };
    let windows = [
        place(&mut reactor, 1, a, left, 0),
        place(&mut reactor, 2, a, left, 0),
        place(&mut reactor, 3, a, left, 1),
        place(&mut reactor, 4, b, right, 0),
        place(&mut reactor, 5, b, right, 0),
        place(&mut reactor, 6, b, right, 2),
    ];
    let native = |reactor: &Reactor, space: Option<SpaceId>| {
        for wid in &windows {
            let wsid = reactor.test_window_server_id(*wid);
            window_server::set_window_spaces_override(wsid, space.map(|s| vec![s.get()]));
            window_server::set_window_ordered_in_override(wsid, space.map(|_| true));
        }
    };

    native(&reactor, Some(a));
    reactor.handle_loop_event(space_state_event_with(vec![left], vec![Some(a)], |s| {
        s.display_set_changed = true;
        s.membership_complete = true;
        for wid in &windows {
            s.active_window_spaces.insert(WindowServerId::new(910_000 + wid.idx.get()), a);
        }
    }));
    native(&reactor, None);
    between(&mut reactor, &windows, a);

    let back = &windows[3..];
    for wid in back {
        let wsid = reactor.test_window_server_id(*wid);
        window_server::set_window_spaces_override(wsid, Some(vec![returned.get()]));
        window_server::set_window_ordered_in_override(wsid, Some(true));
    }
    let mut screens = make_screen_snapshots(vec![left, right], vec![Some(a), Some(returned)]);
    screens[1].id = crate::sys::screen::ScreenId::new(99);
    screens[1].display_uuid = display;
    let mut snapshot = forwarded_space_state(screens);
    snapshot.display_set_changed = true;
    snapshot.membership_complete = true;
    snapshot.space_remaps.push((b, returned));
    for (index, wid) in windows.iter().enumerate() {
        let space = if index >= 3 { returned } else { a };
        snapshot
            .active_window_spaces
            .insert(WindowServerId::new(910_000 + wid.idx.get()), space);
    }
    reactor.handle_loop_event(Event::SpaceStateChanged(snapshot));
    native(&reactor, None);
    (reactor, windows, a, returned)
}

fn workspace_position(reactor: &mut Reactor, wid: WindowId) -> Option<(SpaceId, usize)> {
    let space = reactor.assigned_space_for_window_id(wid)?;
    let workspace = reactor.test_workspace_for_window(space, wid)?;
    let position = reactor.test_workspace_ids(space).iter().position(|id| *id == workspace)?;
    Some((space, position))
}

#[test]
fn unplugged_display_windows_land_on_matching_workspaces_and_return_to_them() {
    let mut on_unplug = Vec::new();
    let (mut reactor, windows, survivor, returned) =
        unplug_and_replug_second_display(|reactor, windows, _| {
            on_unplug = windows.iter().map(|wid| workspace_position(reactor, *wid)).collect();
        });
    // The unplug kept each window's workspace position on the surviving display.
    assert_eq!(on_unplug, vec![
        Some((survivor, 0)),
        Some((survivor, 0)),
        Some((survivor, 1)),
        Some((survivor, 0)),
        Some((survivor, 0)),
        Some((survivor, 2)),
    ]);
    // The return restored the replugged display's windows, including the hidden workspace.
    let positions: Vec<_> =
        windows.iter().map(|wid| workspace_position(&mut reactor, *wid)).collect();
    assert_eq!(positions, vec![
        Some((survivor, 0)),
        Some((survivor, 0)),
        Some((survivor, 1)),
        Some((returned, 0)),
        Some((returned, 0)),
        Some((returned, 2)),
    ]);
}

#[test]
fn a_placement_made_while_the_display_was_away_beats_the_remembered_position() {
    let (mut reactor, windows, survivor, returned) =
        unplug_and_replug_second_display(|reactor, windows, survivor| {
            // The user moves F, remembered at workspace 2, to workspace 1 while D2 is away.
            reactor.handle_test_workspace_command(
                survivor,
                &LayoutCommand::MoveWindowToWorkspace {
                    workspace: WorkspaceSelector::Index(1),
                    follow: false,
                    window_id: Some(windows[5].idx.get()),
                },
            );
            assert_eq!(workspace_position(reactor, windows[5]), Some((survivor, 1)));
        });
    let (space, position) = workspace_position(&mut reactor, windows[5]).unwrap();
    assert_eq!(space, returned);
    assert_ne!(
        position, 2,
        "the user's placement must not be undone by the remembered one"
    );
    assert_eq!(workspace_position(&mut reactor, windows[2]), Some((survivor, 1)));
}

#[test]
fn disconnect_does_not_erase_display_layout_memory() {
    let mut reactor = test_reactor_with_workspace_count(2);
    let (a, b, returned) = (SpaceId::new(901), SpaceId::new(902), SpaceId::new(903));
    let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 800.));
    let right = CGRect::new(CGPoint::new(1000., 0.), left.size);
    reactor.handle_loop_event(space_state_event_with(
        vec![left, right],
        vec![Some(a), Some(b)],
        |s| {
            s.display_set_changed = true;
            s.membership_complete = true;
        },
    ));
    let display = reactor.space_state.screens[1].display_uuid.clone();
    let wid = WindowId::new(91, 1);
    let wsid = WindowServerId::new(910_001);
    reactor.add_test_app(wid.pid);
    reactor.add_test_window(wid, wsid, Some(b), right);
    reactor.assign_test_window_to_active_workspace(b, wid);
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(b, wid));
    let workspaces = reactor.test_workspace_ids(b);
    reactor.handle_test_workspace_command(b, &LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: true,
        window_id: Some(wid.idx.get()),
    });
    assert_eq!(reactor.test_workspace_for_window(b, wid), Some(workspaces[1]));
    assert_eq!(reactor.test_active_workspace_windows(b), vec![wid]);
    assert!(has_window_in_layout(&mut reactor, b, right, wid));
    let before = active_container_tree(&reactor, b);
    assert!(before.children.iter().any(|child| child.window_id.is_some()));
    window_server::set_window_spaces_override(wsid, Some(vec![b.get()]));
    window_server::set_window_ordered_in_override(wsid, Some(true));
    reactor.handle_loop_event(space_state_event_with(vec![left], vec![Some(a)], |s| {
        s.display_set_changed = true;
        s.membership_complete = true;
    }));
    assert_eq!(reactor.space_state.screens.len(), 1);
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display),
        Some(b)
    );
    assert_eq!(reactor.test_workspace_ids(b), workspaces);
    assert_eq!(reactor.test_workspace_for_window(b, wid), Some(workspaces[1]));
    let saved = reactor.layout_manager.layout_engine.serialize_to_string(&reactor.windows);
    let loaded = LayoutEngine::deserialize_from_str(&saved).unwrap();
    assert_eq!(loaded.last_space_for_display_uuid(&display), Some(b));

    let mut screens = make_screen_snapshots(vec![left, right], vec![Some(a), Some(returned)]);
    screens[1].id = crate::sys::screen::ScreenId::new(99);
    screens[1].display_uuid = display.clone();
    let mut snapshot = forwarded_space_state(screens);
    snapshot.display_set_changed = true;
    snapshot.membership_complete = true;
    snapshot.space_remaps.push((b, returned));
    snapshot.active_window_spaces.insert(wsid, returned);
    window_server::set_window_spaces_override(wsid, Some(vec![returned.get()]));
    reactor.handle_loop_event(Event::SpaceStateChanged(snapshot));
    window_server::set_window_spaces_override(wsid, None);
    window_server::set_window_ordered_in_override(wsid, None);
    assert_eq!(reactor.test_workspace_ids(returned), workspaces);
    assert_eq!(
        reactor.test_workspace_for_window(returned, wid),
        Some(workspaces[1])
    );
    assert_eq!(reactor.test_active_workspace_windows(returned), vec![wid]);
    assert_eq!(active_container_tree(&reactor, returned), before);
    assert_eq!(
        reactor.layout_manager.layout_engine.last_space_for_display_uuid(&display),
        Some(returned)
    );
}

fn stack_members(
    node: &rift_protocol::ContainerTreeNode,
) -> Vec<(rift_protocol::LayoutKind, Vec<u32>)> {
    let mut result = Vec::new();
    if let Some(
        kind @ (rift_protocol::LayoutKind::HorizontalStack
        | rift_protocol::LayoutKind::VerticalStack),
    ) = node.layout_kind
    {
        let windows: Vec<_> = node
            .children
            .iter()
            .filter_map(|child| child.window_id)
            .map(|wid| wid.idx)
            .collect();
        if !windows.is_empty() {
            result.push((kind, windows));
        }
    }
    for child in &node.children {
        result.extend(stack_members(child));
    }
    result
}

// Ported from rift-plus's display-attach stack regression: accepted native
// membership really moves all four windows away and then returns them.
#[test]
fn authoritative_display_membership_round_trip_preserves_ordered_stack() {
    for case in [
        "native fullscreen",
        "all",
        "partial",
        "closed",
        "new member",
        "user edit",
        "resized",
        "native resize",
        "focus navigation",
        "survivor focus",
        "workspace navigation",
    ] {
        let (mut apps, mut reactor) = test_context();
        let left = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.));
        let right = CGRect::new(CGPoint::new(1440., 0.), CGSize::new(2560., 1440.));
        let (origin, destination) = (SpaceId::new(1), SpaceId::new(2));
        apps.make_app_and_settle_on_screen(&mut reactor, left, origin, 91, make_windows(4));
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode: LayoutMode::Traditional,
        });
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_test_layout_command(LayoutCommand::Ascend);
        reactor.handle_test_layout_command(LayoutCommand::ToggleStack);
        apps.simulate_until_quiet(&mut reactor);
        let before_tree = active_container_tree(&reactor, origin);
        let before = stack_members(&before_tree);
        assert_eq!(before.len(), 1);
        assert_eq!(
            before[0].1.len(),
            4,
            "fixture must contain all four ordered stack members"
        );
        if case == "native fullscreen" {
            let wid = WindowId::new(91, 1);
            let wsid = reactor.test_window_server_id(wid);
            let fullscreen = SpaceId::new(0x400000001);
            window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
            assert!(!has_window_in_layout(&mut reactor, origin, left, wid));
            window_server_appeared(&mut reactor, wsid, origin, SpaceEventKind::User);
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                active_container_tree(&reactor, origin),
                before_tree,
                "native fullscreen must restore its original slot"
            );
            continue;
        }
        let mut windows: Vec<_> = (1..=4).map(|idx| WindowId::new(91, idx)).collect();
        let departing: Vec<_> = windows
            .iter()
            .copied()
            .filter(|wid| match case {
                "partial" | "native resize" => wid.idx.get() != 1,
                "survivor focus" => wid.idx.get() > 2,
                _ => true,
            })
            .collect();
        let mut survivor_focus = None;
        for returning in [false, true] {
            if returning && case == "focus navigation" {
                reactor.handle_test_layout_command(LayoutCommand::NextWindow);
            }
            if returning && case == "workspace navigation" {
                reactor.handle_test_workspace_command(
                    destination,
                    &LayoutCommand::SwitchToWorkspace(0),
                );
            }
            if returning && case == "native resize" {
                let wid = windows[0];
                let old = reactor.windows.window(wid).unwrap().frame_monotonic;
                let new = CGRect::new(
                    old.origin,
                    CGSize::new(old.size.width - 100., old.size.height - 50.),
                );
                reactor.handle_loop_event(Event::WindowFrameChanged(
                    wid,
                    new,
                    None,
                    Requested(false),
                    Some(MouseState::Up),
                ));
                assert!(!reactor.is_in_drag());
            }
            if returning && case == "closed" {
                let closed = windows.pop().unwrap();
                reactor
                    .handle_loop_event(Event::WindowClosed(reactor.test_window_server_id(closed)));
                assert!(reactor.windows.window(closed).is_none());
                apps.windows.remove(&closed);
            }
            if returning && case == "user edit" {
                reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                    workspace: None,
                    mode: LayoutMode::Bsp,
                });
            }
            if returning && case == "new member" {
                let wid = WindowId::new(91, 5);
                let wsid = WindowServerId::new(910_005);
                reactor.add_test_window(wid, wsid, Some(origin), left);
                apps.windows.insert(wid, TestWindowState {
                    frame: left,
                    ..Default::default()
                });
                reactor.assign_test_window_to_active_workspace(origin, wid);
                reactor.handle_test_layout_event(LayoutEvent::WindowAdded(origin, wid));
                windows.push(wid);
            }
            let mut frame = left;
            if returning && case == "resized" {
                frame.size = CGSize::new(1200., 800.);
            }
            let mut snapshot =
                forwarded_space_state(make_screen_snapshots(vec![frame, right], vec![
                    Some(origin),
                    Some(destination),
                ]));
            snapshot.display_set_changed = !returning;
            snapshot.should_force_refresh_layout = true;
            snapshot.membership_complete = true;
            let shown = |wid| {
                if returning || !departing.contains(&wid) {
                    origin
                } else {
                    destination
                }
            };
            for &wid in &windows {
                let space = shown(wid);
                let wsid = reactor.test_window_server_id(wid);
                window_server::set_window_spaces_override(wsid, Some(vec![space.get()]));
                snapshot.active_window_spaces.insert(wsid, space);
            }
            let repeated = (case == "survivor focus" && !returning).then(|| snapshot.clone());
            reactor.handle_loop_event(Event::SpaceStateChanged(snapshot));
            apps.simulate_until_quiet(&mut reactor);
            for &wid in &windows {
                window_server::set_window_spaces_override(reactor.test_window_server_id(wid), None);
                assert_eq!(
                    reactor.assigned_space_for_window_id(wid),
                    Some(shown(wid)),
                    "{case}"
                );
            }
            if let Some(mut repeated) = repeated {
                reactor.handle_event(Event::ActiveDisplayChanged {
                    menu_bar_space: Some(origin),
                    command_space: Some(origin),
                });
                reactor.handle_event(Event::WindowServerFocusChanged(windows[0], origin, None));
                // A stack reveals only its selected member to Next/PrevWindow, so move
                // along the stack's own axis to select the other survivor.
                reactor.handle_test_layout_command(LayoutCommand::MoveFocus(match before[0].0 {
                    rift_protocol::LayoutKind::HorizontalStack => Direction::Right,
                    _ => Direction::Down,
                }));
                apps.simulate_until_quiet(&mut reactor);
                survivor_focus = reactor.layout_manager.layout_engine.selected_window(origin);
                assert_eq!(
                    survivor_focus,
                    Some(windows[1]),
                    "navigation must actually select the other surviving member"
                );
                let navigated = active_container_tree(&reactor, origin);
                for (&wsid, &space) in &repeated.active_window_spaces {
                    window_server::set_window_spaces_override(wsid, Some(vec![space.get()]));
                }
                repeated.display_set_changed = false;
                reactor.handle_loop_event(Event::SpaceStateChanged(repeated));
                apps.simulate_until_quiet(&mut reactor);
                for &wid in &windows {
                    window_server::set_window_spaces_override(
                        reactor.test_window_server_id(wid),
                        None,
                    );
                }
                assert_eq!(
                    active_container_tree(&reactor, origin),
                    navigated,
                    "unchanged forced inventory must preserve the surviving members' selected tree"
                );
            }
            if !returning && !matches!(case, "partial" | "native resize" | "survivor focus") {
                assert!(
                    stack_members(&active_container_tree(&reactor, origin)).is_empty(),
                    "all windows must actually leave the original stack"
                );
            }
        }
        let tree = active_container_tree(&reactor, origin);
        if case == "survivor focus" {
            assert_eq!(
                reactor.layout_manager.layout_engine.selected_window(origin),
                survivor_focus,
                "real returns must preserve the user's surviving selection"
            );
        }
        if matches!(
            case,
            "all" | "partial" | "native resize" | "focus navigation" | "workspace navigation"
        ) {
            assert_eq!(
                tree, before_tree,
                "tree, weights, selection and node identities: {case}"
            );
        }
        if case == "user edit" {
            assert_eq!(
                reactor.layout_manager.layout_engine.active_layout_mode_at(origin),
                LayoutMode::Bsp
            );
            assert!(
                stack_members(&tree).is_empty(),
                "native return must retain explicit user edits"
            );
        } else {
            let after = stack_members(&tree);
            assert_eq!(after.len(), 1, "{case}");
            assert_eq!(after[0].0, before[0].0, "{case}");
            let expected: Vec<_> = before[0]
                .1
                .iter()
                .copied()
                .filter(|idx| case != "closed" || *idx != 4)
                .collect();
            assert_eq!(
                after[0]
                    .1
                    .iter()
                    .copied()
                    .filter(|idx| case != "new member" || *idx != 5)
                    .collect::<Vec<_>>(),
                expected,
                "{case}"
            );
            assert_eq!(
                after[0].1.len(),
                windows.len(),
                "no missing or ghost members: {case}"
            );
            assert_eq!(
                reactor.test_active_workspace_windows(origin).len(),
                windows.len(),
                "{case}"
            );
            if case == "resized" {
                assert_eq!(tree.frame.size, rift_protocol::Size {
                    width: 1200.,
                    height: 800.
                });
            }
        }
    }
}

#[test]
fn simultaneous_display_membership_swap_preserves_both_original_layouts() {
    let (mut apps, mut reactor) = test_context();
    let frames = [
        CGRect::new(CGPoint::new(0., 0.), CGSize::new(1440., 900.)),
        CGRect::new(CGPoint::new(1440., 0.), CGSize::new(1920., 1080.)),
    ];
    let spaces = [SpaceId::new(1), SpaceId::new(2)];
    reactor.handle_event(space_state_event(frames.to_vec(), spaces.map(Some).to_vec()));
    let groups = [
        (1..=4).map(|idx| WindowId::new(92, idx)).collect::<Vec<_>>(),
        (1..=4).map(|idx| WindowId::new(93, idx)).collect::<Vec<_>>(),
    ];
    for (side, windows) in groups.iter().enumerate() {
        for &wid in windows {
            let wsid = WindowServerId::new(wid.pid as u32 * 10_000 + wid.idx.get());
            window_server::set_window_spaces_override(wsid, Some(vec![spaces[side].get()]));
        }
        let mut infos = make_windows(windows.len());
        for info in &mut infos {
            info.frame.origin = frames[side].origin;
        }
        reactor.handle_events(apps.make_app_with_opts(
            windows[0].pid,
            infos,
            Some(windows[0]),
            false,
            true,
        ));
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_event(Event::ActiveDisplayChanged {
            menu_bar_space: Some(spaces[side]),
            command_space: Some(spaces[side]),
        });
        reactor.handle_event(Event::WindowServerFocusChanged(windows[0], spaces[side], None));
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode: LayoutMode::Traditional,
        });
        if side == 1 {
            reactor.handle_test_layout_command(LayoutCommand::ToggleOrientation);
            reactor.handle_test_layout_command(LayoutCommand::NextWindow);
            reactor.handle_test_layout_command(LayoutCommand::ResizeWindowBy { amount: 0.1 });
        }
        reactor.handle_test_layout_command(LayoutCommand::Ascend);
        reactor.handle_test_layout_command(LayoutCommand::ToggleStack);
        apps.simulate_until_quiet(&mut reactor);
        for &wid in windows {
            assert_eq!(reactor.assigned_space_for_window_id(wid), Some(spaces[side]));
        }
    }
    let before = spaces.map(|space| active_container_tree(&reactor, space));
    assert!(
        before
            .iter()
            .all(|tree| stack_members(tree).iter().any(|(_, windows)| windows.len() == 4)),
        "both original layouts must contain a real four-window stack"
    );
    for returning in [false, true] {
        let mut snapshot = forwarded_space_state(make_screen_snapshots(
            frames.to_vec(),
            spaces.map(Some).to_vec(),
        ));
        snapshot.display_set_changed = !returning;
        snapshot.should_force_refresh_layout = true;
        snapshot.membership_complete = true;
        for (side, windows) in groups.iter().enumerate() {
            let target = spaces[if returning { side } else { 1 - side }];
            for &wid in windows {
                let wsid = reactor.test_window_server_id(wid);
                window_server::set_window_spaces_override(wsid, Some(vec![target.get()]));
                snapshot.active_window_spaces.insert(wsid, target);
            }
        }
        reactor.handle_loop_event(Event::SpaceStateChanged(snapshot));
        apps.simulate_until_quiet(&mut reactor);
        for (side, windows) in groups.iter().enumerate() {
            let target = spaces[if returning { side } else { 1 - side }];
            for &wid in windows {
                assert_eq!(reactor.assigned_space_for_window_id(wid), Some(target));
            }
            assert_eq!(reactor.test_active_workspace_windows(target).len(), 4);
        }
    }
    for (side, windows) in groups.iter().enumerate() {
        for &wid in windows {
            window_server::set_window_spaces_override(reactor.test_window_server_id(wid), None);
        }
        assert_eq!(
            active_container_tree(&reactor, spaces[side]),
            before[side],
            "both workspace trees, ordering, selection and weights must survive the full swap"
        );
    }
}

#[test]
fn rejected_config_preserves_live_graph_and_mode_migration_preserves_dormant_members() {
    let (_, mut reactor, a, b) = two_displays(Default::default());
    reactor.handle_event(space_state_event(vec![shared_left(), shared_right()], vec![
        Some(a),
        Some(SpaceId::new(3)),
    ]));
    let original = reactor.layout_manager.layout_engine.serialize_to_string(&reactor.windows);
    let mut invalid = reactor.config.clone();
    invalid.virtual_workspaces.default_workspace_count = 0;
    let mut changes = Changes::default();
    assert!(reactor.dispatch(Event::ConfigUpdated(Box::new(invalid)), &mut changes).is_err());
    reactor.finish(changes, None, None);
    assert_eq!(
        reactor.layout_manager.layout_engine.serialize_to_string(&reactor.windows),
        original
    );
    let mut invalid = reactor.config.clone();
    invalid.virtual_workspaces.workspace_names = vec!["Main".into(); 3];
    let mut changes = Changes::default();
    assert!(reactor.dispatch(Event::ConfigUpdated(Box::new(invalid)), &mut changes).is_err());
    reactor.finish(changes, None, None);
    assert_eq!(
        reactor.layout_manager.layout_engine.serialize_to_string(&reactor.windows),
        original
    );
    let dormant = reactor.test_workspace_ids(b);
    let assignments: Vec<_> = reactor.windows.iter_workspace_assignments().collect();
    for mode in [
        crate::common::config::WorkspaceMode::Global,
        crate::common::config::WorkspaceMode::PerDisplay,
    ] {
        let mut config = reactor.config.clone();
        config.virtual_workspaces.mode = mode;
        reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
        assert_eq!(reactor.test_workspace_ids(b), dormant);
        let workspaces = reactor.layout_manager.layout_engine.workspaces();
        if mode == crate::common::config::WorkspaceMode::Global {
            let names: HashSet<_> = workspaces.catalog().map(|id| &workspaces[id].name).collect();
            assert_eq!(names.len(), workspaces.catalog().count());
        }
        assert_eq!(
            reactor.windows.iter_workspace_assignments().collect::<Vec<_>>(),
            assignments
        );
    }
}

#[test]
fn shared_display_departure_restores_only_the_recorded_native_context() {
    let (_, mut reactor, a, b) = two_displays(shared_settings());
    let id = reactor.test_workspace_ids(b)[0];
    let other = SpaceId::new(3);
    let screens =
        |right| space_state_event(vec![shared_left(), shared_right()], vec![Some(a), Some(right)]);
    reactor.handle_event(screens(other));
    let dormant = reactor.test_workspace_ids(other);
    reactor.handle_event(screens(b));
    reactor.handle_event(space_state_event(vec![shared_left()], vec![Some(a)]));
    assert_eq!(reactor.layout_manager.layout_engine.workspaces()[id].space, a);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().workspace_ids(other),
        dormant
    );
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(other)],
        |s| {
            s.display_space_ids.insert("test-display-1".into(), vec![b, other]);
        },
    ));
    assert_eq!(reactor.layout_manager.layout_engine.workspaces()[id].space, a);
    reactor.handle_event(screens(b));
    assert_eq!(reactor.layout_manager.layout_engine.workspaces()[id].space, b);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(b),
        Some(id)
    );
}

#[test]
fn shared_window_transfer_keeps_logical_target_through_stale_native_membership() {
    let (_, mut reactor, a, b) = two_displays(shared_settings());
    let window = WindowId::new(1, 1);
    let wsid = reactor.test_window_server_id(window);
    let target = reactor.test_workspace_ids(b)[0];
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(2),
        follow: false,
        window_id: Some(1),
    });
    // Incomplete evidence at the target and complete evidence at the old Space
    // must both preserve the logical move and its unconfirmed native intent.
    for (complete, observed) in [(false, b), (true, a), (true, b)] {
        reactor.handle_event(space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(a), Some(b)],
            |s| {
                s.membership_complete = complete;
                s.active_window_spaces.insert(wsid, observed);
            },
        ));
        assert_eq!(reactor.windows.workspace_for_window(window), Some(target));
        assert_eq!(
            reactor.windows.record(window).unwrap().pending_transfer().is_none(),
            complete && observed == b
        );
    }
}

/// Shared fixture: four workspaces, workspace 0 (two windows) moved to the right display.
fn shared_two_display_fixture() -> (
    Apps,
    Reactor,
    Vec<crate::model::VirtualWorkspaceId>,
    [WindowServerId; 2],
) {
    let (mut apps, mut reactor, _, _) = two_displays(shared_settings());
    make_active_app(&mut apps, &mut reactor, 2, make_windows(1), None);
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWorkspaceToDisplay {
            selector: DisplaySelector::Index(1),
            wrap_around: false,
        },
    )));
    apps.simulate_until_quiet(&mut reactor);
    let ids = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
    let wsids = [1, 2].map(|pid| reactor.test_window_server_id(WindowId::new(pid, 1)));
    (apps, reactor, ids, wsids)
}

fn shared_left() -> CGRect { CGRect::new(CGPoint::ZERO, CGSize::new(1000., 900.)) }
fn shared_right() -> CGRect { CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1600., 1000.)) }

#[test]
fn retrying_native_transfer_does_not_reveal_an_inactive_virtual_workspace() {
    let (a, b) = (SpaceId::new(1), SpaceId::new(2));
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(2));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces().active_workspace(b),
        Some(ids[2])
    );
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        assert!(!shared_right().contains(apps.windows[&window].frame.mid()));
    }
    // The second accepted snapshot changes only command-display context and
    // normally requests no arrangement; a retry still must restore parking.
    for _ in 0..2 {
        reactor.handle_event(space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(a), Some(b)],
            |state| {
                state.membership_complete = true;
                for wsid in wsids {
                    state.active_window_spaces.insert(wsid, a);
                }
            },
        ));
        apps.simulate_until_quiet(&mut reactor);
    }
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        assert!(
            !shared_right().contains(apps.windows[&window].frame.mid()),
            "retry revealed {window:?} from the inactive workspace"
        );
        assert_eq!(reactor.windows.workspace_for_window(window), Some(ids[0]));
    }
}

#[test]
fn single_display_remap_replaces_an_already_initialized_catalog() {
    let settings = crate::common::config::VirtualWorkspaceSettings {
        mode: crate::common::config::WorkspaceMode::Global,
        default_workspace_count: 4,
        workspace_names: (1..=4).map(|index| index.to_string()).collect(),
        ..Default::default()
    };
    let a = SpaceId::new(801);
    let b = SpaceId::new(802);
    let frame = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));

    let mut reactor = test_reactor_with_workspace_settings(&settings);
    let mut show = |space, inventory, replacement| {
        reactor.handle_event(space_state_event_with(vec![frame], vec![Some(space)], |state| {
            state.display_space_ids.insert("test-display-0".into(), inventory);
            state.membership_complete = true;
            if replacement {
                state.space_remaps.push((a, b));
            }
        }));
        reactor.query_workspaces(None)
    };
    let original = show(a, vec![a, b], false);
    let independent = show(b, vec![a, b], false);
    assert_ne!(original[0].workspace_id, independent[0].workspace_id);

    for _ in 0..2 {
        let queried = show(b, vec![b], true);
        assert_eq!(queried.len(), 4);
        for (actual, expected) in queried.iter().zip(&original) {
            assert_eq!(actual.workspace_id, expected.workspace_id);
            assert_eq!(actual.is_active, expected.is_active);
        }
    }
}

#[test]
fn closing_an_unvisited_native_desktop_preserves_the_current_workspace_catalog() {
    let settings = crate::common::config::VirtualWorkspaceSettings {
        mode: crate::common::config::WorkspaceMode::Global,
        default_workspace_count: 4,
        workspace_names: (1..=4).map(|index| index.to_string()).collect(),
        ..Default::default()
    };
    let mut reactor = test_reactor_with_workspace_settings(&settings);
    let frame = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let (current, other) = (SpaceId::new(801), SpaceId::new(802));
    let (window, wsid) = (WindowId::new(1, 1), WindowServerId::new(101));
    let snapshot = |native_spaces, window_space, removed| {
        space_state_event_with(vec![frame], vec![Some(current)], |state| {
            state.display_space_ids.insert("test-display-0".into(), native_spaces);
            state.membership_complete = true;
            state.should_force_refresh_layout = removed;
            if removed {
                state.destroyed_spaces.insert(other);
            }
            if let Some(space) = window_space {
                state.active_window_spaces.insert(wsid, space);
            }
        })
    };
    reactor.handle_event(snapshot(vec![current, other], Some(current), false));
    reactor.add_test_app(window.pid);
    reactor.add_test_window(window, wsid, Some(current), frame);
    let original = reactor.query_workspaces(None);
    assert_eq!(original.len(), 4);
    assert!(reactor.assign_test_window_to_workspace(current, window, original[0].workspace_id));
    reactor.mark_test_window_visible_in_space(wsid, current);

    // Moving a window to the other desktop can initialize it without ever showing it.
    window_server::set_window_spaces_override(wsid, Some(vec![other.get()]));
    reactor.handle_event(snapshot(vec![current, other], None, false));
    window_server::set_window_spaces_override(wsid, None);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(other));

    // macOS returns the window to the surviving desktop when the other one closes.
    window_server::set_window_spaces_override(wsid, Some(vec![current.get()]));
    reactor.handle_event(snapshot(vec![current], Some(current), true));
    window_server::set_window_spaces_override(wsid, None);
    let queried = reactor.query_workspaces(None);
    assert_eq!(
        queried.iter().map(|workspace| workspace.workspace_id).collect::<Vec<_>>(),
        original.iter().map(|workspace| workspace.workspace_id).collect::<Vec<_>>(),
    );
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(current));
}

#[test]
fn shared_destroyed_desktop_evacuates_even_when_its_display_stays_connected() {
    let (a, b, replacement) = (SpaceId::new(1), SpaceId::new(2), SpaceId::new(3));
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    let mut config = reactor.config.clone();
    config.virtual_workspaces.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Index(2),
        layout: None,
        display: Some(vec!["test-display-1".into()]),
    }];
    reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
    let balanced = reactor.layout_manager.layout_engine.workspaces();
    assert_eq!(balanced.workspace_ids(a), [ids[1], ids[3]]);
    assert_eq!(balanced.workspace_ids(b), [ids[0], ids[2]]);
    let mut survivor = reactor.space_state.screens[1].clone();
    // Clamshell transition from the log: the LG stays connected but borrows the
    // built-in desktop, and its original native desktop is destroyed.
    survivor.space = Some(a);
    survivor.frame.origin = CGPoint::ZERO;
    let mut snapshot = forwarded_space_state(vec![survivor.clone()]);
    snapshot.display_set_changed = true;
    snapshot.should_force_refresh_layout = true;
    snapshot.membership_complete = true;
    snapshot.destroyed_spaces.insert(b);
    snapshot.active_window_spaces.extend(wsids.map(|wsid| (wsid, a)));
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    apps.simulate_until_quiet(&mut reactor);
    let workspaces = reactor.layout_manager.layout_engine.workspaces();
    for &id in &ids {
        assert_eq!(
            workspaces[id].space, a,
            "no workspace may remain on a destroyed desktop"
        );
    }
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        assert_eq!(reactor.windows.workspace_for_window(window), Some(ids[0]));
    }
    assert_eq!(workspaces[ids[0]].home_space, Some(b));

    // A later accepted sample identifies the external display's replacement.
    survivor.space = Some(replacement);
    let mut snapshot = forwarded_space_state(vec![survivor]);
    snapshot.display_space_ids.insert("test-display-0".into(), vec![a]);
    snapshot.space_remaps.push((b, replacement));
    snapshot.should_force_refresh_layout = true;
    snapshot.membership_complete = true;
    snapshot.active_window_spaces.extend(wsids.map(|wsid| (wsid, replacement)));
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    apps.simulate_until_quiet(&mut reactor);
    let workspaces = reactor.layout_manager.layout_engine.workspaces();
    for &id in &[ids[0], ids[2]] {
        assert_eq!(
            workspaces[id].space, replacement,
            "{id:?} returns to its home display"
        );
    }
    assert_eq!(workspaces.active_workspace(replacement), Some(ids[0]));
    assert_eq!(
        workspaces.workspace_ids(a),
        [ids[1], ids[3]],
        "the built-in desktop is dormant, not destroyed"
    );
    assert_eq!(workspaces.catalog().count(), 4);
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        assert_eq!(reactor.windows.workspace_for_window(window), Some(ids[0]));
    }
}

#[test]
fn desktop_lost_after_a_display_departure_evacuates_its_workspaces() {
    // Unplugging the main display from the log: macOS hands its desktop to the built-in
    // display, and only a later sample drops the built-in display's own desktop. That
    // sample keeps the display set, and the lost desktop is not among the destroyed ones.
    let (a, b, returned) = (SpaceId::new(1), SpaceId::new(2), SpaceId::new(3));
    for (case, empty_sample_first, survivor_first) in [
        ("inherited first", false, a),
        ("own first", false, b),
        ("empty sample first", true, a),
    ] {
        let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
        let windows = [WindowId::new(1, 1), WindowId::new(2, 1)];
        let assigned = windows.map(|window| reactor.windows.workspace_for_window(window));
        let workspaces = reactor.layout_manager.layout_engine.workspaces();
        let native = assigned.map(|id| id.and_then(|id| workspaces.workspace_space(id)));
        assert!(
            native.contains(&Some(b)),
            "a window must start on the desktop to be lost"
        );

        let departed = reactor.space_state.screens[0].clone();
        let survivor_home = reactor.space_state.screens[1].clone();
        let mut survivor = survivor_home.clone();
        survivor.frame.origin = CGPoint::ZERO;
        // SpacesActor forces a refresh when the display set changes or a desktop leaves
        // its display, so every sample below carries the flag.
        let sample = |reactor: &mut Reactor,
                      shown: &[(&ScreenInfo, SpaceId, Vec<SpaceId>)],
                      window_spaces: [Option<SpaceId>; 2],
                      display_set_changed: bool| {
            let screens = shown
                .iter()
                .map(|(screen, current, _)| ScreenInfo {
                    space: Some(*current),
                    ..(*screen).clone()
                })
                .collect();
            let mut snapshot = forwarded_space_state(screens);
            for (screen, _, inventory) in shown {
                snapshot
                    .display_space_ids
                    .insert(screen.display_uuid.clone(), inventory.clone());
            }
            snapshot.display_set_changed = display_set_changed;
            snapshot.should_force_refresh_layout = true;
            snapshot.membership_complete = true;
            snapshot.active_window_spaces = wsids
                .into_iter()
                .zip(window_spaces)
                .filter_map(|(wsid, space)| Some((wsid, space?)))
                .collect();
            reactor.handle_event(Event::SpaceStateChanged(snapshot));
        };

        if empty_sample_first {
            sample(&mut reactor, &[], [None; 2], true);
        }
        sample(
            &mut reactor,
            &[(&survivor, survivor_first, vec![a, b])],
            native,
            true,
        );
        apps.simulate_until_quiet(&mut reactor);
        sample(&mut reactor, &[(&survivor, a, vec![a])], [Some(a); 2], false);
        apps.simulate_until_quiet(&mut reactor);

        let workspaces = reactor.layout_manager.layout_engine.workspaces();
        for &id in &ids {
            assert_eq!(
                workspaces[id].space, a,
                "{case}: {id:?} stays on the lost desktop"
            );
        }
        assert_eq!(
            reactor
                .query_workspaces(None)
                .iter()
                .map(|workspace| workspace.workspace_id)
                .collect::<Vec<_>>(),
            ids,
            "{case}: the survivor keeps the catalog order"
        );
        assert_eq!(
            windows.map(|window| reactor.windows.workspace_for_window(window)),
            assigned,
            "{case}: windows keep their workspaces"
        );

        // The departed display returns on a new desktop.
        sample(
            &mut reactor,
            &[
                (&departed, returned, vec![returned]),
                (&survivor_home, a, vec![a]),
            ],
            [Some(a); 2],
            true,
        );
        apps.simulate_until_quiet(&mut reactor);
        let workspaces = reactor.layout_manager.layout_engine.workspaces();
        assert_eq!(workspaces.catalog().count(), ids.len(), "{case}: replug");
        for &id in &ids {
            assert!(
                [a, returned].contains(&workspaces[id].space),
                "{case}: replug leaves {id:?} on a lost desktop"
            );
        }
        assert_eq!(
            windows.map(|window| reactor.windows.workspace_for_window(window)),
            assigned,
            "{case}: replug keeps window workspaces"
        );
    }
}

#[test]
fn shared_display_returning_on_new_desktop_restores_its_workspaces() {
    let (a, b, b_new) = (SpaceId::new(1), SpaceId::new(2), SpaceId::new(3));
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    reactor.handle_event(space_state_event_with(vec![], vec![], |s| {
        s.display_set_changed = true;
        s.membership_complete = true;
    }));
    reactor.handle_event(space_state_event_with(vec![shared_left()], vec![Some(a)], |s| {
        s.display_set_changed = true;
        s.membership_complete = true;
        // macOS migrates the lost display's desktop onto the remaining display.
        s.display_space_ids.insert("test-display-0".into(), vec![a, b]);
        for wsid in wsids {
            s.active_window_spaces.insert(wsid, a);
        }
    }));
    apps.simulate_until_quiet(&mut reactor);
    // The old desktop stays on the built-in display; the external returns on a new one.
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(b_new)],
        |s| {
            s.display_set_changed = true;
            s.membership_complete = true;
            s.display_space_ids.insert("test-display-0".into(), vec![a, b]);
            for wsid in wsids {
                s.active_window_spaces.insert(wsid, a);
            }
        },
    ));
    apps.simulate_until_quiet(&mut reactor);
    let ws = reactor.layout_manager.layout_engine.workspaces();
    for &id in [ids[0], ids[2], ids[3]].iter() {
        assert_eq!(ws[id].space, b_new);
    }
    assert_eq!(
        ws.active_workspace(b_new),
        Some(ids[0]),
        "shows what it showed before"
    );
    assert_eq!(ws.active_workspace(a), Some(ids[1]));
    assert_eq!(
        ws.catalog().count(),
        4,
        "no workspace is created for the new desktop"
    );
    for window in [WindowId::new(1, 1), WindowId::new(2, 1)] {
        let frame = reactor.windows.window(window).unwrap().frame_monotonic;
        assert!(
            shared_right().contains(frame.mid()),
            "{window:?} returns to the display"
        );
    }
}

#[test]
fn workspace_commands_follow_workspace_mode() {
    use crate::common::config::WorkspaceMode::{Global, PerDisplay};
    for mode in [Global, PerDisplay] {
        let mut settings = shared_settings();
        settings.mode = mode;
        settings.default_workspace_count = if mode == Global { 4 } else { 2 };
        let (_, mut reactor, a, b) = two_displays(settings);
        let ids: Vec<_> = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
        reactor
            .layout_manager
            .layout_engine
            .workspaces_mut()
            .set_active_workspace(a, ids[1]);
        reactor.space_state.command_space = Some(a);
        reactor.handle_test_layout_command(LayoutCommand::NextWorkspace(None));
        if mode == Global {
            assert_eq!(reactor.raw_command_space(), Some(b));
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(a),
                Some(ids[1])
            );
        } else {
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(a),
                Some(ids[0])
            );
        }
        reactor.space_state.command_space = Some(b);
        reactor.handle_test_layout_command(LayoutCommand::PrevWorkspace(None));
        if mode == Global {
            assert_eq!(reactor.raw_command_space(), Some(a));
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(b),
                Some(ids[2])
            );
        } else {
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(b),
                Some(ids[3])
            );
        }
    }
}

#[test]
fn shared_history_navigation_never_targets_a_dormant_native_space() {
    let (a1, a2, b1) = (SpaceId::new(1), SpaceId::new(3), SpaceId::new(2));
    let (_, mut reactor, ids, _) = shared_two_display_fixture();
    reactor
        .layout_manager
        .layout_engine
        .workspaces_mut()
        .settings
        .workspace_auto_back_and_forth = true;
    let screens =
        |a| space_state_event(vec![shared_left(), shared_right()], vec![Some(a), Some(b1)]);
    reactor.space_state.command_space = Some(a1);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(3));
    let workspaces = |r: &Reactor| r.layout_manager.layout_engine.workspaces().active_workspace(b1);
    assert_eq!(workspaces(&reactor), Some(ids[3]));
    reactor.handle_event(screens(a2));
    reactor.space_state.command_space = Some(b1);
    for command in [
        LayoutCommand::SwitchToLastWorkspace,
        LayoutCommand::SwitchToWorkspace(3),
    ] {
        reactor.handle_test_layout_command(command);
        assert_eq!(reactor.raw_command_space(), Some(b1));
        assert_eq!(workspaces(&reactor), Some(ids[3]));
    }
    reactor.handle_event(screens(a1));
    reactor.space_state.command_space = Some(b1);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToLastWorkspace);
    assert_eq!(
        reactor.raw_command_space(),
        Some(a1),
        "retained history works again"
    );
}

#[test]
fn shared_fullscreen_exit_needs_native_evidence_and_follows_its_workspace() {
    let (a, a2, b) = (SpaceId::new(1), SpaceId::new(3), SpaceId::new(2));
    let fullscreen = SpaceId::new(0x400000000 + b.get());
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    let window = WindowId::new(1, 1);
    let snapshot = |a, b, fs: bool, visible: &[(WindowServerId, SpaceId)]| {
        space_state_event_with(vec![shared_left(), shared_right()], vec![a, b], |state| {
            state.membership_complete = true;
            state.fullscreen_spaces.extend(fs.then_some(fullscreen));
            state.active_window_spaces.extend(visible.iter().copied());
        })
    };
    let pending = |r: &Reactor| r.windows.record(window).unwrap().pending_transfer().unwrap();
    let on_right = |apps: &Apps| shared_right().contains(apps.windows[&window].frame.mid());
    window_server_appeared(&mut reactor, wsids[0], fullscreen, SpaceEventKind::Fullscreen);
    reactor.handle_event(snapshot(Some(a), None, true, &[]));
    // A pin moves the workspace to the laptop while its member is fullscreen.
    let mut config = reactor.config.clone();
    config.virtual_workspaces.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Index(0),
        layout: None,
        display: Some(vec!["test-display-0".into()]),
    }];
    reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces()[ids[0]].space,
        a
    );
    assert_eq!(
        pending(&reactor).status,
        crate::model::window_store::TransferStatus::Unavailable
    );
    assert!(on_right(&apps), "no frame write reaches a fullscreen window");
    reactor.handle_event(snapshot(Some(a2), Some(b), false, &[]));
    assert!(reactor.windows.is_window_native_fullscreen_suspended(window));
    // Exit while the owner is dormant: membership kept, placement deferred.
    reactor.handle_event(snapshot(Some(a2), Some(b), false, &[(wsids[0], b)]));
    window_server_destroyed(&mut reactor, wsids[0], fullscreen, SpaceEventKind::Fullscreen);
    apps.simulate_until_quiet(&mut reactor);
    assert!(reactor.windows.native_fullscreen_record_for_window(window).is_none());
    assert_eq!(reactor.windows.workspace_for_window(window), Some(ids[0]));
    assert_eq!(pending(&reactor).requested_space, a);
    assert!(on_right(&apps));
    // The owner returns: the same transfer resumes onto the laptop.
    reactor.handle_event(snapshot(Some(a), Some(b), false, &[(wsids[0], b)]));
    reactor.space_state.command_space = Some(a);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    assert!(shared_left().contains(apps.windows[&window].frame.mid()));
}

#[test]
fn another_displays_space_changes_never_move_workspaces_around_a_fullscreen_display() {
    let (a, a2, b) = (SpaceId::new(1), SpaceId::new(3), SpaceId::new(2));
    let fullscreen = SpaceId::new(0x400000000 + b.get());
    let (mut apps, mut reactor, ids, wsids) = shared_two_display_fixture();
    let [first, second] = [1, 2].map(|pid| WindowId::new(pid, 1));
    let model = |r: &Reactor| {
        let store = r.layout_manager.layout_engine.workspaces();
        let owners: Vec<_> = store.catalog().map(|id| (id, store[id].space)).collect();
        (
            owners,
            [first, second].map(|w| r.windows.workspace_for_window(w)),
        )
    };
    let before = model(&reactor);
    let snapshot =
        |screens: Vec<CGRect>, spaces, fs: bool, visible: &[(WindowServerId, SpaceId)]| {
            space_state_event_with(screens, spaces, |state| {
                state.membership_complete = true;
                state.fullscreen_spaces.extend(fs.then_some(fullscreen));
                state.display_space_ids.insert("test-display-0".into(), vec![a, a2]);
                state.display_space_ids.insert("test-display-1".into(), vec![b]);
                state.active_window_spaces.extend(visible.iter().copied());
            })
        };
    let both = || vec![shared_left(), shared_right()];
    window_server_appeared(&mut reactor, wsids[1], fullscreen, SpaceEventKind::Fullscreen);
    reactor.handle_event(snapshot(both(), vec![Some(a), None], true, &[]));
    apps.simulate_until_quiet(&mut reactor);
    let parked = apps.windows[&first].frame;
    // Left switches desktops, departs and returns while right stays fullscreen.
    for event in [
        snapshot(both(), vec![Some(a2), None], true, &[]),
        snapshot(vec![shared_right()], vec![None], true, &[]),
        snapshot(both(), vec![Some(a), None], true, &[]),
        snapshot(both(), vec![Some(a2), None], true, &[]),
    ] {
        reactor.handle_event(event);
        apps.simulate_until_quiet(&mut reactor);
        let current = model(&reactor);
        assert_eq!(&current.0[..before.0.len()], &before.0);
        assert_eq!(current.1, before.1);
        assert!(reactor.windows.is_window_native_fullscreen_suspended(second));
        assert_eq!(apps.windows[&first].frame, parked);
    }
    // Right exits while left shows another desktop; nothing else changes.
    reactor.handle_event(snapshot(both(), vec![Some(a2), Some(b)], false, &[
        (wsids[0], b),
        (wsids[1], b),
    ]));
    apps.simulate_until_quiet(&mut reactor);
    let current = model(&reactor);
    assert_eq!(&current.0[..before.0.len()], &before.0);
    assert_eq!(current.1, before.1);
    assert!(reactor.windows.native_fullscreen_record_for_window(second).is_none());
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces()[ids[0]].space,
        b
    );
    for window in [first, second] {
        assert!(has_window_in_layout(&mut reactor, b, shared_right(), window));
        assert!(shared_right().contains(apps.windows[&window].frame.mid()));
    }
}

#[test]
fn fullscreen_omission_is_inconclusive_and_completed_exits_do_not_resuspend() {
    for exit_by_membership in [false, true] {
        let (mut reactor, window, wsid, user, _, screen) = reactor_with_window_on_space1();
        let fullscreen = SpaceId::new(0x400000000 + user.get());
        let workspace = reactor.windows.workspace_for_window(window);
        window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
        // Listing on a user Space while the fullscreen Space still exists is transitional.
        for (complete, returned) in [(false, true), (true, false), (true, true)] {
            reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |s| {
                s.membership_complete = complete;
                s.active_window_spaces.clear();
                if returned {
                    s.active_window_spaces.insert(wsid, user);
                    s.fullscreen_spaces.insert(fullscreen);
                }
            }));
            assert!(reactor.windows.is_window_native_fullscreen_suspended(window));
            assert!(!has_window_in_layout(&mut reactor, user, screen, window));
        }
        reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |s| {
            s.membership_complete = true;
            s.active_window_spaces.clear();
            if exit_by_membership {
                s.active_window_spaces.insert(wsid, user);
            } else {
                s.destroyed_spaces.insert(fullscreen);
            }
        }));
        assert!(reactor.windows.native_fullscreen_record_for_window(window).is_none());
        assert_eq!(reactor.windows.workspace_for_window(window), workspace);
        reactor.windows.set_window_server_space(wsid, Some(fullscreen));
        reactor.windows.mark_window_hidden(wsid);
        window_server_destroyed(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
        assert!(reactor.windows.native_fullscreen_record_for_window(window).is_none());
        assert!(has_window_in_layout(&mut reactor, user, screen, window));
        let next = SpaceId::new(fullscreen.get() + 10);
        window_server_appeared(&mut reactor, wsid, next, SpaceEventKind::Fullscreen);
        window_server_destroyed(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
        assert_eq!(
            reactor
                .windows
                .native_fullscreen_record_for_window(window)
                .unwrap()
                .fullscreen_space,
            next
        );
    }
}

#[test]
fn fullscreen_exit_waits_for_ax_identity_without_losing_workspace() {
    let (mut reactor, window, wsid, user, _, screen) = reactor_with_window_on_space1();
    let fullscreen = SpaceId::new(0x400000000 + user.get());
    let workspace = reactor.windows.workspace_for_window(window).unwrap();
    let mut info = reactor.windows.window(window).unwrap().info.clone();
    let initial_size = info.frame.size;
    info.frame.size = screen.size;
    window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
    reactor.handle_event(Event::WindowDestroyed(window));
    reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |state| {
        state.active_window_spaces.insert(wsid, user);
        state.membership_complete = true;
    }));
    assert_eq!(reactor.windows.workspace_for_window(window), Some(workspace));
    assert!(reactor.windows.native_fullscreen_record_for_window(window).is_some());
    assert!(!has_window_in_layout(&mut reactor, user, screen, window));
    // A duplicate appearance of the exiting Space cannot roll recovery back
    // while AX admission is still unavailable.
    window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
    // The surviving WindowServer identity binds a replacement AX identity.
    let replacement = WindowId::new(window.pid, 99);
    reactor.discover_test_windows(window.pid, vec![(replacement, info)], vec![replacement]);
    assert_eq!(
        reactor.windows.window(replacement).unwrap().info.frame.size,
        initial_size
    );
    assert!(reactor.windows.native_fullscreen_record_for_window(replacement).is_none());
    assert_eq!(
        reactor.windows.workspace_for_window(replacement),
        Some(workspace)
    );
    assert!(has_window_in_layout(&mut reactor, user, screen, replacement));
    assert!(!has_window_in_layout(&mut reactor, user, screen, window));
}

#[test]
fn transfer_exhaustion_preserves_written_geometry_and_accepts_later_membership() {
    let (mut reactor, window, wsid, _, target, _) = reactor_with_window_on_space1();
    let stale = reactor.windows.window(window).unwrap().frame_monotonic;
    let written = CGRect::new(CGPoint::new(1300., 200.), CGSize::new(700., 500.));
    reactor.windows.window_mut(window).unwrap().frame_monotonic = written;
    reactor.track_test_window_server_info(wsid, window.pid, stale);
    let store = &mut reactor.windows;
    store.request_transfer(window, Some(written), target, true);
    let generation = store.record(window).unwrap().pending_transfer().unwrap().generation;
    for revision in [11, 12, 13] {
        store.advance_transfer(window, revision, true);
    }
    assert_eq!(store.record(window).unwrap().frame(), Some(written));
    assert_eq!(
        store.record(window).unwrap().pending_transfer().unwrap().status,
        crate::model::window_store::TransferStatus::Deferred
    );
    assert!(!store.confirm_transfer(window, generation, 14, None));
    assert!(store.confirm_transfer(window, generation, 14, Some(target)));
    assert_eq!(store.record(window).unwrap().frame(), Some(written));
}

#[test]
fn startup_discovers_fullscreen_without_an_entry_notification() {
    let mut reactor = test_reactor();
    let user = SpaceId::new(1);
    let fullscreen = SpaceId::new(0x400000001);
    let window = WindowId::new(61, 1);
    let wsid = WindowServerId::new(610001);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let frame = CGRect::new(CGPoint::new(50., 50.), CGSize::new(900., 700.));
    reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |state| {
        state.fullscreen_spaces.insert(fullscreen);
    }));
    reactor.add_test_app(window.pid);
    reactor.track_test_window_server_info(wsid, window.pid, frame);
    let info = make_window_info(frame, Some(wsid), "Already Fullscreen", None);
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![fullscreen.get()]));
    reactor.discover_test_windows(window.pid, vec![(window, info.clone())], vec![window]);
    assert!(reactor.windows.is_window_native_fullscreen_suspended(window));
    assert!(!has_window_in_layout(&mut reactor, user, screen, window));
    // The membership query can be transitional; a user Space alongside a
    // fullscreen Space in the same response is not an unambiguous return.
    crate::sys::window_server::set_window_spaces_override(
        wsid,
        Some(vec![fullscreen.get(), user.get()]),
    );
    reactor.discover_test_windows(window.pid, vec![(window, info.clone())], vec![window]);
    assert!(reactor.windows.is_window_native_fullscreen_suspended(window));
    crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![user.get()]));
    reactor.discover_test_windows(window.pid, vec![(window, info)], vec![window]);
    assert!(reactor.windows.native_fullscreen_record_for_window(window).is_none());
    assert!(has_window_in_layout(&mut reactor, user, screen, window));
    crate::sys::window_server::set_window_spaces_override(wsid, None);
}

#[test]
fn fullscreen_space_replacement_during_churn_keeps_geometry_suspended() {
    // A transitional listing on the user Space does not outweigh a live replacement.
    for listed in [false, true] {
        let (mut reactor, window, wsid, user, _, screen) = reactor_with_window_on_space1();
        let old = SpaceId::new(0x400000001);
        let new = SpaceId::new(0x400000002);
        let workspace = reactor.windows.workspace_for_window(window);
        window_server_appeared(&mut reactor, wsid, old, SpaceEventKind::Fullscreen);
        crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![new.get()]));
        reactor.handle_event(space_state_event_with(vec![screen], vec![Some(user)], |state| {
            state.fullscreen_spaces.insert(new);
            state.destroyed_spaces.insert(old);
            state.active_window_spaces.clear();
            if listed {
                state.membership_complete = true;
                state.active_window_spaces.insert(wsid, user);
            }
        }));
        let record = reactor.windows.native_fullscreen_record_for_window(window).unwrap();
        assert_eq!(record.fullscreen_space, new);
        assert_eq!(reactor.windows.workspace_for_window(window), workspace);
        assert!(!has_window_in_layout(&mut reactor, user, screen, window));
        crate::sys::window_server::set_window_spaces_override(wsid, Some(vec![user.get()]));
        window_server_appeared(&mut reactor, wsid, user, SpaceEventKind::User);
        assert!(reactor.windows.native_fullscreen_record_for_window(window).is_none());
        assert!(has_window_in_layout(&mut reactor, user, screen, window));
        crate::sys::window_server::set_window_spaces_override(wsid, None);
    }
}

fn two_displays(
    settings: crate::common::config::VirtualWorkspaceSettings,
) -> (Apps, Reactor, SpaceId, SpaceId) {
    let mut reactor = test_reactor_with_workspace_settings(&settings);
    reactor.config.virtual_workspaces = settings;
    let (a, b) = (SpaceId::new(1), SpaceId::new(2));
    reactor.handle_event(space_state_event(vec![shared_left(), shared_right()], vec![
        Some(a),
        Some(b),
    ]));
    let mut apps = Apps::new();
    make_active_app(
        &mut apps,
        &mut reactor,
        1,
        make_windows(1),
        Some(WindowId::new(1, 1)),
    );
    (apps, reactor, a, b)
}

/// Two side-by-side 1000x800 displays with settled tiles: two of app 1 on display A, and
/// `windows_on_b` of app 2 on display B. `dragged` is A's left tile; `on_b` is B's tiles, left
/// to right.
struct TwoDisplays {
    apps: Apps,
    reactor: Reactor,
    dragged: WindowId,
    on_b: Vec<WindowId>,
    screen_b: CGRect,
    space_a: SpaceId,
    space_b: SpaceId,
}

fn two_displays_with_tiles(windows_on_b: u32) -> TwoDisplays {
    let (mut apps, mut reactor) = test_context();
    let screen_a = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let screen_b = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(1000., 800.));
    let (space_a, space_b) = (SpaceId::new(1), SpaceId::new(2));
    reactor.handle_event(space_state_event(vec![screen_a, screen_b], vec![
        Some(space_a),
        Some(space_b),
    ]));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    let windows = (1..=windows_on_b)
        .map(|idx| {
            let frame = CGRect::new(
                CGPoint::new(1000. + 100. * f64::from(idx), 100.),
                CGSize::new(50., 50.),
            );
            make_window_info(
                frame,
                Some(WindowServerId::new(20 + idx)),
                &format!("B{idx}"),
                None,
            )
        })
        .collect();
    apps.make_app_and_settle(&mut reactor, 2, windows);
    apps.simulate_until_quiet(&mut reactor);
    let x = |wid| reactor.windows.window(wid).unwrap().frame_monotonic.origin.x;
    let mut on_a = vec![WindowId::new(1, 1), WindowId::new(1, 2)];
    let mut on_b: Vec<_> = (1..=windows_on_b).map(|idx| WindowId::new(2, idx)).collect();
    on_a.sort_by(|a, b| x(*a).total_cmp(&x(*b)));
    on_b.sort_by(|a, b| x(*a).total_cmp(&x(*b)));
    for (windows, space) in [(&on_a, space_a), (&on_b, space_b)] {
        for wid in windows {
            assert_eq!(reactor.assigned_space_for_window_id(*wid), Some(space));
        }
    }
    let _ = apps.requests();
    TwoDisplays {
        apps,
        reactor,
        dragged: on_a[0],
        on_b,
        screen_b,
        space_a,
        space_b,
    }
}

/// The user grabs the dragged window near the right end of its title bar and moves it until its
/// right edge is 100pt into display B: most of the frame is still on A, while the pointer is on
/// B over the west edge of B's left tile. macOS has put the window on B's Space.
fn drag_onto_display_b_with_the_frame_lagging(f: &mut TwoDisplays) {
    let start = f.apps.windows[&f.dragged].frame;
    f.reactor.handle_event(Event::DragMotion(crate::actor::drag::DragMotion {
        point: CGPoint::new(start.max().x - 10., start.origin.y + 10.),
    }));
    let moved = CGRect::new(
        CGPoint::new(start.origin.x + 1100. - start.max().x, 0.),
        start.size,
    );
    f.reactor.handle_event(Event::WindowFrameChanged(
        f.dragged,
        moved,
        Some(f.apps.windows[&f.dragged].last_seen_txid),
        Requested(false),
        Some(MouseState::Down),
    ));
    f.apps.windows.get_mut(&f.dragged).unwrap().frame = moved;
    assert!(
        moved.max().x - 1000. < 1000. - moved.origin.x,
        "most of the frame is on A"
    );
    let point = CGPoint::new(1040., 400.);
    f.reactor
        .handle_event(Event::DragMotion(crate::actor::drag::DragMotion { point }));
    let wsid = f.reactor.test_window_server_id(f.dragged);
    window_server_appeared(&mut f.reactor, wsid, f.space_b, SpaceEventKind::User);
}

fn tile(reactor: &Reactor, wid: WindowId) -> CGRect {
    reactor.windows.window(wid).unwrap().frame_monotonic
}

#[test]
fn a_native_drag_onto_another_display_previews_a_target_there_while_the_frame_lags() {
    let mut f = two_displays_with_tiles(2);
    drag_onto_display_b_with_the_frame_lagging(&mut f);
    let target = f.reactor.drag_manager.actor.target().expect("a target on display B");
    assert_eq!(target.intent.space, f.space_b, "{target:?}");
    assert_eq!(target.intent.window, f.on_b[0], "{target:?}");
    assert_eq!(
        target.intent.action,
        crate::layout_engine::WindowDropAction::Insert(Direction::Left)
    );
    // Computed against B's layout: the dragged window would take B's leftmost slot.
    let area = target.preview_area;
    assert!(
        f.screen_b.contains(area.origin) && f.screen_b.contains(area.max()),
        "{area:?}"
    );
    assert!(area.origin.x < tile(&f.reactor, f.on_b[0]).mid().x, "{area:?}");
}

#[test]
fn with_the_pointer_on_another_display_no_target_is_on_the_source_display() {
    for windows_on_b in 0..=2 {
        let mut f = two_displays_with_tiles(windows_on_b);
        drag_onto_display_b_with_the_frame_lagging(&mut f);
        let b = f.screen_b;
        for y in (b.origin.y as i32 + 5..b.max().y as i32).step_by(83) {
            for x in (b.origin.x as i32 + 5..b.max().x as i32).step_by(97) {
                let point = CGPoint::new(x.into(), y.into());
                f.reactor
                    .handle_event(Event::DragMotion(crate::actor::drag::DragMotion { point }));
                let intent = f.reactor.drag_manager.actor.intent();
                assert!(
                    intent.is_none_or(|intent| intent.space != f.space_a),
                    "pointer at {point:?} on B with {windows_on_b} tiles: {intent:?}"
                );
            }
        }
    }
}

#[test]
fn a_native_drag_dropped_on_another_display_lands_at_the_previewed_target() {
    let mut f = two_displays_with_tiles(2);
    drag_onto_display_b_with_the_frame_lagging(&mut f);
    let previewed = f.reactor.drag_manager.actor.target().expect("a target on display B");
    f.reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
    f.apps.simulate_until_quiet(&mut f.reactor);

    assert_eq!(
        f.reactor.assigned_space_for_window_id(f.dragged),
        Some(f.space_b)
    );
    // Inserted left of B's left tile.
    let x = |wid| tile(&f.reactor, wid).origin.x;
    assert!(x(f.dragged) < x(f.on_b[0]) && x(f.on_b[0]) < x(f.on_b[1]));
    // Preview and commit come from one prospective layout, so the window lands exactly where
    // the preview showed it.
    assert_eq!(tile(&f.reactor, f.dragged), previewed.preview_area);
}

/// The drag's first frame is already mostly on display B, with the pointer there too: the drag
/// starts on B, so it targets B's tiles, not the origin display's.
#[test]
fn a_native_drag_whose_first_frame_is_on_another_display_targets_that_display() {
    let mut f = two_displays_with_tiles(2);
    let start = f.apps.windows[&f.dragged].frame;
    let moved = CGRect::new(CGPoint::new(1000. - start.size.width / 4., 0.), start.size);
    assert!(
        moved.max().x - 1000. > 1000. - moved.origin.x,
        "most of the frame is on B"
    );
    f.reactor.handle_event(Event::WindowFrameChanged(
        f.dragged,
        moved,
        Some(f.apps.windows[&f.dragged].last_seen_txid),
        Requested(false),
        Some(MouseState::Down),
    ));
    f.apps.windows.get_mut(&f.dragged).unwrap().frame = moved;
    assert_eq!(
        f.reactor.drag_manager.actor.source().and_then(|source| source.current_space),
        Some(f.space_b)
    );
    let point = CGPoint::new(1040., 400.);
    f.reactor
        .handle_event(Event::DragMotion(crate::actor::drag::DragMotion { point }));

    let target = f.reactor.drag_manager.actor.target().expect("a target on display B");
    assert_eq!(target.intent.space, f.space_b, "{target:?}");
    assert_eq!(target.intent.window, f.on_b[0], "{target:?}");
}

/// The pointer decides the display a drop lands on: with the pointer still on A, a frame that is
/// mostly on B does not move the window to B.
#[test]
fn a_native_drag_dropped_with_the_pointer_on_its_own_display_stays_there() {
    let mut f = two_displays_with_tiles(2);
    let start = f.apps.windows[&f.dragged].frame;
    f.reactor.handle_event(Event::DragMotion(crate::actor::drag::DragMotion {
        point: CGPoint::new(start.origin.x + 10., start.origin.y + 10.),
    }));
    let moved = CGRect::new(CGPoint::new(980., 0.), start.size);
    assert!(
        moved.max().x - 1000. > 1000. - moved.origin.x,
        "most of the frame is on B"
    );
    f.reactor.handle_event(Event::WindowFrameChanged(
        f.dragged,
        moved,
        Some(f.apps.windows[&f.dragged].last_seen_txid),
        Requested(false),
        Some(MouseState::Down),
    ));
    f.apps.windows.get_mut(&f.dragged).unwrap().frame = moved;
    f.reactor.handle_event(Event::DragMotion(crate::actor::drag::DragMotion {
        point: CGPoint::new(990., 10.),
    }));
    assert_eq!(
        f.reactor.drag_manager.actor.source().and_then(|source| source.current_space),
        Some(f.space_a)
    );
    f.reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
    f.apps.simulate_until_quiet(&mut f.reactor);

    assert_eq!(
        f.reactor.assigned_space_for_window_id(f.dragged),
        Some(f.space_a)
    );
}

#[test]
fn a_native_drag_dropped_with_no_target_lands_on_the_pointers_display() {
    let mut f = two_displays_with_tiles(0);
    drag_onto_display_b_with_the_frame_lagging(&mut f);
    assert!(f.reactor.drag_manager.actor.target().is_none());
    f.reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
    f.apps.simulate_until_quiet(&mut f.reactor);

    assert_eq!(
        f.reactor.assigned_space_for_window_id(f.dragged),
        Some(f.space_b)
    );
}

fn shared_settings() -> crate::common::config::VirtualWorkspaceSettings {
    crate::common::config::VirtualWorkspaceSettings {
        mode: crate::common::config::WorkspaceMode::Global,
        default_workspace_count: 4,
        ..Default::default()
    }
}

#[test]
fn native_return_waits_for_a_global_destination_without_losing_eviction() {
    use crate::layout_engine::systems::LayoutSystem;
    use crate::model::virtual_workspace::WorkspaceTransferReason;

    let mut settings = shared_settings();
    settings.default_workspace_count = 6;
    let (mut apps, mut reactor, original, landing_space) = two_displays(settings);
    let window = WindowId::new(1, 1);
    let original_workspaces = reactor.test_workspace_ids(original);
    let remembered = original_workspaces[2];
    assert!(reactor.assign_test_window_to_workspace(original, window, remembered));
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(original, window));
    reactor.commit_test(|reactor, changes| {
        reactor.reassign_window_to_authoritative_space(changes, window, landing_space, true)
    });
    let landed = reactor.windows.workspace_for_window(window).unwrap();
    let landing_layout = reactor.layout_manager.layout_engine.workspaces()[landed]
        .active_layout()
        .unwrap();
    assert!(
        reactor.layout_manager.layout_engine.workspaces()[landed]
            .layout_system
            .contains_window(landing_layout, window)
    );
    let dormant = SpaceId::new(99);
    for &workspace in &original_workspaces {
        assert!(
            reactor.layout_manager.layout_engine.workspaces_mut().transfer_workspace(
                workspace,
                dormant,
                None,
                WorkspaceTransferReason::Restoration
            )
        );
    }
    apps.requests();
    let snapshot = [(reactor.test_window_server_id(window), Some(original))];
    for _ in 0..3 {
        reactor.commit_test(|reactor, changes| {
            reactor.reconcile_windows_in_authoritative_active_snapshot(changes, &snapshot, &[])
        });
        assert_eq!(reactor.windows.workspace_for_window(window), Some(landed));
        assert!(
            reactor.layout_manager.layout_engine.workspaces()[landed]
                .layout_system
                .contains_window(landing_layout, window)
        );
        assert_eq!(
            reactor.layout_manager.layout_engine.eviction_ordinal(
                &reactor.windows,
                window,
                original
            ),
            Some(2)
        );
        assert!(reactor.test_workspace_ids(original).is_empty());
        assert!(reactor.windows.record(window).unwrap().pending_transfer().is_none());
        assert!(
            apps.requests().is_empty(),
            "incomplete recovery must not write geometry"
        );
    }
    for &workspace in &original_workspaces {
        assert!(
            reactor.layout_manager.layout_engine.workspaces_mut().transfer_workspace(
                workspace,
                original,
                None,
                WorkspaceTransferReason::Restoration
            )
        );
    }
    assert!(reactor.set_test_active_workspace(original, original_workspaces[0]));
    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_windows_in_authoritative_active_snapshot(changes, &snapshot, &[])
    });
    assert_eq!(reactor.windows.workspace_for_window(window), Some(remembered));
    assert_eq!(
        reactor.layout_manager.layout_engine.take_eviction(window),
        None,
        "successful restoration consumes the record"
    );
}

#[test]
fn native_return_preserves_normal_restoration_and_missing_ordinal_fallback() {
    use crate::common::config::WorkspaceMode;
    use crate::model::virtual_workspace::WorkspaceTransferReason;

    for (mode, missing_ordinal) in [
        (WorkspaceMode::Global, false),
        (WorkspaceMode::PerDisplay, false),
        (WorkspaceMode::Global, true),
    ] {
        let mut settings = shared_settings();
        settings.mode = mode;
        settings.default_workspace_count = 6;
        let (_, mut reactor, original, landing_space) = two_displays(settings);
        let window = WindowId::new(1, 1);
        let workspaces = reactor.test_workspace_ids(original);
        let remembered = workspaces[2];
        assert!(reactor.assign_test_window_to_workspace(original, window, remembered));
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(original, window));
        reactor.commit_test(|reactor, changes| {
            reactor.reassign_window_to_authoritative_space(changes, window, landing_space, true)
        });
        assert_eq!(
            reactor.layout_manager.layout_engine.eviction_ordinal(
                &reactor.windows,
                window,
                original
            ),
            Some(2)
        );
        if missing_ordinal {
            assert!(
                reactor.layout_manager.layout_engine.workspaces_mut().transfer_workspace(
                    remembered,
                    SpaceId::new(99),
                    None,
                    WorkspaceTransferReason::Restoration
                )
            );
        }
        assert!(reactor.set_test_active_workspace(original, workspaces[0]));
        let snapshot = [(reactor.test_window_server_id(window), Some(original))];
        for _ in 0..2 {
            reactor.commit_test(|reactor, changes| {
                reactor.reconcile_windows_in_authoritative_active_snapshot(changes, &snapshot, &[])
            });
            assert_eq!(
                reactor.windows.workspace_for_window(window),
                Some(if missing_ordinal {
                    workspaces[0]
                } else {
                    remembered
                })
            );
            assert_eq!(reactor.layout_manager.layout_engine.take_eviction(window), None);
        }
    }
}

#[test]
fn commands_follow_a_window_move_node_carried_to_another_display() {
    let (mut apps, mut reactor, a, b) = two_displays(Default::default());
    let window = WindowId::new(1, 1);
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Right));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(b));
    reactor.handle_test_layout_command(LayoutCommand::MoveNode(Direction::Left));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(a));
}

#[test]
fn shared_mode_opens_new_windows_on_the_pointer_display() {
    let mut ruled = shared_settings();
    ruled.app_rules = vec![crate::common::config::AppWorkspaceRule {
        app_id: Some("com.testapp1".into()),
        workspace: Some(WorkspaceSelector::Index(1)),
        ..Default::default()
    }];
    for (settings, follows_pointer) in [(shared_settings(), true), (ruled, false)] {
        let (mut apps, mut reactor, a, b) = two_displays(settings);
        let window = WindowId::new(1, 1002);
        let frame = CGRect::new(CGPoint::new(200., 200.), CGSize::new(400., 400.));
        crate::sys::window_server::set_cursor_location_override(Some(CGPoint::new(1500., 500.)));
        reactor.handle_event(Event::WindowCreated(
            window,
            make_window_info(frame, None, "New Window", None),
            None,
            None,
        ));
        apps.simulate_until_quiet(&mut reactor);
        crate::sys::window_server::set_cursor_location_override(None);
        let expected = if follows_pointer { b } else { a };
        assert_eq!(reactor.assigned_space_for_window_id(window), Some(expected));
    }
}

#[test]
fn shared_move_workspace_to_display_moves_a_rule_bound_workspace_and_suspends_the_rule() {
    let mut settings = shared_settings();
    settings.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Index(0),
        layout: None,
        display: Some(vec!["test-display-0".into(), "right".into()]),
    }];
    let (_apps, mut reactor, a, b) = two_displays(settings);
    let pinned = reactor.test_workspace_ids(a)[0];
    for (index, target, overridden) in [(1, b, true), (0, a, false)] {
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWorkspaceToDisplay {
                selector: DisplaySelector::Index(index),
                wrap_around: false,
            },
        )));
        reactor.commit_test(|reactor, changes| {
            reactor.reconcile_workspace_placements(
                changes,
                &reactor.active_spaces.clone(),
                &reactor.space_state.screens.clone(),
                false,
                None,
                &[],
                &[],
            )
        });
        let workspace = &reactor.layout_manager.layout_engine.workspaces()[pinned];
        assert_eq!(
            (workspace.space, workspace.rule_overridden),
            (target, overridden)
        );
    }
}

#[test]
fn shared_destroyed_dormant_desktop_releases_ownership_without_rebuilding_catalog() {
    let (_, mut reactor, a, b) = two_displays(shared_settings());
    let dormant = reactor.test_workspace_ids(b);
    let next = SpaceId::new(3);
    // Switching desktops preserves the old desktop's ownership while it exists.
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(next)],
        |s| {
            s.display_space_ids.insert("test-display-1".into(), vec![b, next]);
            s.membership_complete = true;
        },
    ));
    assert!(
        dormant
            .iter()
            .all(|&id| reactor.layout_manager.layout_engine.workspaces()[id].space == b)
    );
    let catalog: Vec<_> = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
    // Deleting that inactive desktop does not change either visible desktop.
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(next)],
        |s| {
            s.destroyed_spaces.insert(b);
            s.should_force_refresh_layout = true;
            s.membership_complete = true;
        },
    ));
    let store = reactor.layout_manager.layout_engine.workspaces();
    assert!(dormant.iter().all(|&id| store[id].space == next));
    assert_eq!(store.catalog().collect::<Vec<_>>(), catalog);
}

#[test]
fn shared_explicit_move_overrides_an_unavailable_pin_across_reload_and_return() {
    let mut settings = shared_settings();
    settings.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Index(0),
        layout: None,
        display: Some(vec!["offline-pin".into()]),
    }];
    let (_, mut reactor, a, b) = two_displays(settings);
    let id = reactor.test_workspace_ids(a)[0];
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWorkspaceToDisplay {
            selector: DisplaySelector::Index(1),
            wrap_around: false,
        },
    )));
    reactor.handle_event(Event::ConfigUpdated(Box::new(reactor.config.clone())));
    let mut snapshot =
        forwarded_space_state(make_screen_snapshots(vec![shared_left(), shared_right()], vec![
            Some(a),
            Some(b),
        ]));
    snapshot.screens[0].display_uuid = "offline-pin".into();
    snapshot.display_space_ids.remove("test-display-0");
    snapshot.display_space_ids.insert("offline-pin".into(), vec![a]);
    snapshot.display_set_changed = true;
    snapshot.membership_complete = true;
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    let workspace = &reactor.layout_manager.layout_engine.workspaces()[id];
    assert_eq!(
        workspace.space, b,
        "reconnecting a pin must preserve the explicit destination"
    );
    assert!(workspace.rule_overridden);

    let pin = reactor.config.virtual_workspaces.workspace_rules[0].clone();
    let layout = crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Name(workspace.name.clone()),
        layout: Some(LayoutMode::Stack),
        display: None,
    };
    // Layout-only rules and reordering leave the effective pin unchanged.
    // Removing it keeps ownership; adding it back explicitly reactivates it.
    for (rules, target, overridden) in [
        (vec![pin.clone(), layout.clone()], b, true),
        (vec![layout.clone(), pin.clone()], b, true),
        (vec![layout.clone()], b, true),
        (vec![layout, pin], a, false),
    ] {
        let mut config = reactor.config.clone();
        config.virtual_workspaces.workspace_rules = rules;
        reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
        let workspace = &reactor.layout_manager.layout_engine.workspaces()[id];
        assert_eq!(
            (workspace.space, workspace.rule_overridden),
            (target, overridden)
        );
        assert_eq!(workspace.layout_mode(), LayoutMode::Stack);
    }
    // A changed ordered rule explicitly reactivates automatic placement.
    let mut config = reactor.config.clone();
    config.virtual_workspaces.workspace_rules.last_mut().unwrap().display =
        Some(vec!["test-display-1".into(), "offline-pin".into()]);
    reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
    let workspace = &reactor.layout_manager.layout_engine.workspaces()[id];
    assert_eq!((workspace.space, workspace.rule_overridden), (b, false));
}

#[test]
fn connecting_displays_balances_the_existing_global_catalog() {
    let spaces = [1, 2, 3].map(SpaceId::new);
    let frames =
        [0., 1000., 2000.].map(|x| CGRect::new(CGPoint::new(x, 0.), CGSize::new(1000., 900.)));
    let topology = |count| {
        space_state_event_with(
            frames[..count].to_vec(),
            spaces[..count].iter().copied().map(Some).collect(),
            |snapshot| {
                snapshot.display_set_changed = true;
                snapshot.membership_complete = true;
                snapshot.resized_spaces = spaces[..count]
                    .iter()
                    .zip(&frames)
                    .map(|(&space, frame)| (space, frame.size))
                    .collect();
            },
        )
    };
    for (display_rules, app_rules) in [(false, false), (false, true), (true, true)] {
        let mut settings = shared_settings();
        settings.default_workspace_count = 6;
        if display_rules {
            settings.workspace_rules = [0, 1, 0]
                .into_iter()
                .enumerate()
                .map(|(index, display)| crate::common::config::WorkspaceLayoutRule {
                    workspace: WorkspaceSelector::Index(index),
                    layout: None,
                    display: Some(vec![format!("test-display-{display}")]),
                })
                .collect();
        }
        if app_rules {
            settings.app_rules = vec![crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp1".into()),
                workspace: Some(WorkspaceSelector::Index(5)),
                ..Default::default()
            }];
        }
        let mut reactor = test_reactor_with_workspace_settings(&settings);
        reactor.config.virtual_workspaces = settings;
        reactor.handle_event(topology(1));
        let original = reactor.test_workspace_ids(spaces[0]);
        let mut apps = Apps::new();
        let window = WindowId::new(1, 1);
        make_active_app(&mut apps, &mut reactor, 1, make_windows(1), None);
        let workspace = original[if app_rules { 5 } else { 0 }];
        assert_eq!(reactor.windows.workspace_for_window(window), Some(workspace));

        let mut manual = None;
        for count in [2, 2, 3, 3] {
            let before: Vec<_> = {
                let store = reactor.layout_manager.layout_engine.workspaces();
                original.iter().map(|&id| store[id].space).collect()
            };
            reactor.handle_event(topology(count));
            apps.simulate_until_quiet(&mut reactor);
            let store = reactor.layout_manager.layout_engine.workspaces();
            assert_eq!(store.catalog().collect::<Vec<_>>(), original);
            for (index, expected) in original.chunks_exact(6 / count).enumerate() {
                let actual = store.workspace_ids(spaces[index]);
                assert_eq!(actual.len(), expected.len());
            }
            let moved: Vec<_> = original
                .iter()
                .zip(before)
                .filter(|(id, old)| store[**id].space != *old)
                .collect();
            assert!(moved.iter().all(|(id, _)| store[**id].space == spaces[count - 1]
                || (display_rules && **id == original[1] && count == 2)));
            if display_rules {
                for (index, owner) in [0, 1, 0].into_iter().enumerate() {
                    assert_eq!(store[original[index]].space, spaces[owner]);
                }
            }
            assert_eq!(reactor.windows.workspace_for_window(window), Some(workspace));
            assert_eq!(
                reactor.assigned_space_for_window_id(window),
                Some(store[workspace].space)
            );
            if let Some(id) = manual {
                assert_eq!(store[id].space, spaces[1]);
            } else if display_rules && count == 2 {
                let id = *store.workspace_ids(spaces[1]).last().unwrap();
                let store = reactor.layout_manager.layout_engine.workspaces_mut();
                store.transfer_workspace(
                    id,
                    spaces[1],
                    Some("test-display-1"),
                    crate::model::virtual_workspace::WorkspaceTransferReason::Explicit,
                );
                manual = Some(id);
            }
        }
        let owners = {
            let store = reactor.layout_manager.layout_engine.workspaces();
            original.iter().map(|&id| store[id].space).collect::<Vec<_>>()
        };
        for count in [2, 3, 3] {
            reactor.handle_event(topology(count));
            apps.simulate_until_quiet(&mut reactor);
            let store = reactor.layout_manager.layout_engine.workspaces();
            assert_eq!(store.catalog().count(), original.len());
            if count == 3 {
                assert!(original.iter().zip(&owners).all(|(&id, &owner)| store[id].space == owner));
            }
        }
    }
}

#[test]
fn display_rules_balance_an_existing_eight_to_two_split() {
    use crate::common::config::WorkspaceLayoutRule;

    let (lg, other) = (SpaceId::new(1), SpaceId::new(2));
    let mut screens =
        make_screen_snapshots(vec![shared_left(), shared_right()], vec![Some(lg), Some(other)]);
    screens[0].name = Some("LG UltraFine".into());
    let topology = || Event::SpaceStateChanged(forwarded_space_state(screens.clone()));
    let names = ["B", "C", "E", "T", "X", "S", "M", "N", "G", "V"];
    let pinned = |workspace, display: &str| WorkspaceLayoutRule {
        workspace,
        layout: None,
        display: Some(vec![display.into()]),
    };
    let mut initial = shared_settings();
    initial.default_workspace_count = names.len();
    initial.workspace_names = names.map(str::to_owned).to_vec();
    let desired = vec![
        pinned(WorkspaceSelector::Name("N".into()), "LG UltraFine"),
        pinned(WorkspaceSelector::Index(0), &screens[0].display_uuid),
        pinned(WorkspaceSelector::Index(5), &screens[1].display_uuid),
        pinned(WorkspaceSelector::Index(1), &screens[1].display_uuid),
    ];
    initial.workspace_rules = desired.clone();
    initial.workspace_rules.extend(
        [2, 3, 4, 6, 8, 9]
            .map(|index| pinned(WorkspaceSelector::Index(index), &screens[0].display_uuid)),
    );
    for restart in [false, true] {
        let mut reactor = test_reactor_with_workspace_settings(&initial);
        reactor.config.virtual_workspaces = initial.clone();
        reactor.handle_event(topology());
        let engine = &reactor.layout_manager.layout_engine;
        assert_eq!(engine.workspaces().workspace_ids(lg).len(), 8);
        let original: Vec<_> = engine.workspaces().catalog().collect();
        let mut config = reactor.config.clone();
        config.virtual_workspaces.workspace_rules = desired.clone();
        if restart {
            let saved = engine.serialize_to_string(&reactor.windows);
            reactor = test_reactor_with_workspace_settings(&config.virtual_workspaces);
            reactor.layout_manager.layout_engine =
                LayoutEngine::deserialize_from_str(&saved).unwrap();
        }
        reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
        reactor.handle_event(topology());
        let store = reactor.layout_manager.layout_engine.workspaces();
        assert_eq!(store.catalog().collect::<Vec<_>>(), original);
        assert_eq!(store.workspace_ids(lg).len(), 5, "restart: {restart}");
        assert_eq!(store.workspace_ids(other).len(), 5);
        for (index, owner) in [(0, lg), (1, other), (5, other), (7, lg)] {
            assert_eq!(store[original[index]].space, owner);
        }
    }
}

#[test]
fn connecting_display_applies_named_pin_after_disambiguating_native_workspaces() {
    let mut settings = shared_settings();
    settings.default_workspace_count = 1;
    settings.workspace_names = vec!["Code".into()];
    settings.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
        workspace: WorkspaceSelector::Name("Code".into()),
        layout: None,
        display: Some(vec!["test-display-1".into()]),
    }];
    let mut reactor = test_reactor_with_workspace_settings(&settings);
    reactor.config.virtual_workspaces = settings;
    let (a, b, external) = (SpaceId::new(1), SpaceId::new(2), SpaceId::new(3));
    let single = |space| {
        space_state_event_with(vec![shared_left()], vec![Some(space)], |state| {
            state.display_space_ids.insert("test-display-0".into(), vec![a, b]);
        })
    };
    reactor.handle_event(single(a));
    let original = reactor.test_workspace_ids(a)[0];
    reactor.handle_event(single(b));
    let independent = reactor.test_workspace_ids(b)[0];
    reactor.handle_event(single(a));
    assert_eq!(
        reactor.layout_manager.layout_engine.workspaces()[independent].name,
        "Code"
    );
    let connect = || {
        space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(a), Some(external)],
            |state| {
                state.display_space_ids.insert("test-display-0".into(), vec![a, b]);
            },
        )
    };
    // A duplicate snapshot must not move the now-disambiguated workspace later.
    for _ in 0..2 {
        reactor.handle_event(connect());
        let workspaces = reactor.layout_manager.layout_engine.workspaces();
        assert_eq!(
            workspaces[independent].space, b,
            "the other native Space stays isolated"
        );
        assert_eq!(
            workspaces[original].space, external,
            "the named pin still applies"
        );
        assert_ne!(workspaces[independent].name, workspaces[original].name);
        assert_eq!(
            workspaces.catalog().count(),
            2,
            "applying the pin preserves both existing identities"
        );
        assert_eq!(workspaces.active_workspace(a), None);
    }
}

#[test]
fn named_pin_reload_moves_immediately_without_creating_workspaces() {
    for create_scratch in [false, true] {
        let mut settings = shared_settings();
        settings.default_workspace_count = 2;
        settings.workspace_names = vec!["a".into(), "d".into()];
        settings.workspace_rules = vec![crate::common::config::WorkspaceLayoutRule {
            workspace: WorkspaceSelector::Name("d".into()),
            layout: Some(LayoutMode::Bsp),
            display: Some(vec!["test-display-1".into()]),
        }];
        let (mut apps, mut reactor, a, b) = two_displays(settings);
        let window = WindowId::new(1, 1);
        reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
            workspace: WorkspaceSelector::Name("d".into()),
            follow: false,
            window_id: Some(1),
        });
        apps.simulate_until_quiet(&mut reactor);
        let ids: Vec<_> = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
        assert_eq!(reactor.windows.workspace_for_window(window), Some(ids[1]));
        for (display, target) in [("test-display-0", a), ("test-display-1", b)] {
            let mut config = reactor.config.clone();
            config.virtual_workspaces.workspace_rules[0].display = Some(vec![display.into()]);
            reactor.handle_event(Event::ConfigUpdated(Box::new(config)));
            let screen = if target == a {
                shared_left()
            } else {
                shared_right()
            };
            assert!(
                reactor
                    .windows
                    .record(window)
                    .and_then(|record| record.pending_transfer())
                    .and_then(|transfer| transfer.requested_frame)
                    .is_some_and(|frame| screen.contains(frame.mid())),
                "reloading a named pin must place the window before selecting its workspace"
            );
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces()[ids[1]].space,
                target
            );
            // Repeated exposure must retain the workspace moved to balance the displays.
            reactor.handle_event(space_state_event_with(
                vec![shared_left(), shared_right()],
                vec![Some(a), Some(b)],
                |s| s.should_force_refresh_layout = true,
            ));
            if target == a {
                let workspaces = reactor.layout_manager.layout_engine.workspaces_mut();
                assert_eq!(workspaces.active_workspace(b), Some(ids[0]));
                if create_scratch {
                    workspaces.create_workspace(b, Some("scratch".into())).unwrap();
                }
                let snapshot = reactor
                    .layout_manager
                    .layout_engine
                    .serialize_to_string(&reactor.windows)
                    .replace(
                        "rule_overridden:false",
                        "rule_overridden:false,display_fallback:true",
                    );
                reactor.layout_manager.layout_engine =
                    LayoutEngine::deserialize_from_str(&snapshot).unwrap();
                reactor.handle_event(Event::ConfigUpdated(Box::new(reactor.config.clone())));
            }
        }
        let catalog: Vec<_> = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
        assert_eq!(&catalog[..ids.len()], &ids);
        assert_eq!(catalog.len(), ids.len() + usize::from(create_scratch));
    }
}

#[test]
fn floating_frames_follow_same_desktop_display_geometry_through_undock_and_redock() {
    for (mode, width, fitted_width) in [
        (LayoutMode::Bsp, 350., 350.),
        (LayoutMode::Floating, 950., 700.),
    ] {
        let (mut apps, mut reactor, a, b) = two_displays(shared_settings());
        let window = WindowId::new(1, 1);
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode,
        });
        if mode != LayoutMode::Floating {
            reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
        }
        apps.simulate_until_quiet(&mut reactor);
        let workspace = reactor.windows.workspace_for_window(window).unwrap();
        let original = CGRect::new(
            CGPoint::new(if width == 350. { 600. } else { 50. }, 120.),
            CGSize::new(width, 400.),
        );
        reactor.layout_manager.layout_engine.prepare_window_placement(
            &mut reactor.windows,
            window,
            original,
        );
        apps.windows.get_mut(&window).unwrap().frame = original;
        // The surviving native desktop shrinks without a workspace transfer.
        let laptop = CGRect::new(CGPoint::new(0., 0.), CGSize::new(700., 600.));
        for frame in [laptop, shared_left(), laptop, shared_left()] {
            reactor.handle_event(space_state_event_with(vec![], vec![], |s| {
                s.display_set_changed = true;
                s.membership_complete = true;
            }));
            let (frames, spaces) = if frame == laptop {
                (vec![frame], vec![Some(a)])
            } else {
                (vec![frame, shared_right()], vec![Some(a), Some(b)])
            };
            reactor.handle_event(space_state_event_with(frames, spaces, |s| {
                s.display_set_changed = true;
                s.should_force_refresh_layout = true;
                s.membership_complete = true;
                s.active_window_spaces.insert(WindowServerId::new(10_001), a);
            }));
            apps.simulate_until_quiet(&mut reactor);
            let actual = reactor
                .layout_manager
                .layout_engine
                .get_floating_position(workspace, window)
                .unwrap();
            assert!(
                actual.min().x >= frame.min().x && actual.max().x <= frame.max().x,
                "{mode:?}: {actual:?}"
            );
            assert!(actual.min().y >= frame.min().y && actual.max().y <= frame.max().y);
            assert_eq!(
                actual.size,
                CGSize::new(if frame == laptop { fitted_width } else { width }, 400.)
            );
            if mode == LayoutMode::Bsp {
                assert_eq!(actual.origin.x, if frame == laptop { 350. } else { 600. });
            }
        }
    }
}

#[test]
fn floating_display_transfer_round_trip_preserves_user_geometry() {
    for (mode, single_window) in [
        (LayoutMode::Bsp, false),
        (LayoutMode::Bsp, true),
        (LayoutMode::Floating, false),
    ] {
        let (mut apps, mut reactor, _, _) = two_displays(shared_settings());
        let window = WindowId::new(1, 1);
        let frame_changed = |frame, requested| {
            Event::WindowFrameChanged(
                window,
                frame,
                None,
                Requested(requested),
                Some(MouseState::Up),
            )
        };
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode,
        });
        if mode != LayoutMode::Floating {
            reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
        }
        let move_to = |index| {
            Event::Command(Command::Reactor(if single_window {
                ReactorCommand::MoveWindowToDisplay {
                    selector: DisplaySelector::Index(index),
                    window_id: Some(1),
                }
            } else {
                ReactorCommand::MoveWorkspaceToDisplay {
                    selector: DisplaySelector::Index(index),
                    wrap_around: false,
                }
            }))
        };
        reactor.handle_event(move_to(1));
        apps.simulate_until_quiet(&mut reactor);
        reactor.windows.window_mut(window).unwrap().info.min_size = Some(CGSize::new(1100., 450.));
        let mut original = CGRect::new(CGPoint::new(1050., 123.), CGSize::new(1400., 500.));
        apps.windows.get_mut(&window).unwrap().frame = original;
        reactor.handle_event(frame_changed(original, false));
        for target in [0, 1, 0, 1] {
            reactor.handle_event(move_to(target));
            apps.simulate_until_quiet(&mut reactor);
            let frame = reactor
                .layout_manager
                .layout_engine
                .get_floating_position(
                    reactor.windows.workspace_for_window(window).unwrap(),
                    window,
                )
                .unwrap();
            assert_eq!(
                frame.size.width,
                if target == 0 {
                    1100.
                } else {
                    original.size.width
                }
            );
            if target == 1 {
                assert_eq!(frame, original);
                original.size = CGSize::new(1200., 470.);
                apps.windows.get_mut(&window).unwrap().frame = original;
                reactor.handle_event(frame_changed(original, false));
            } else {
                // Native acknowledgements may quantize our fractional projection.
                apps.windows.get_mut(&window).unwrap().frame = frame.round();
                reactor.handle_event(frame_changed(frame.round(), true));
            }
        }
        reactor.handle_event(move_to(0));
        apps.simulate_until_quiet(&mut reactor);
        let projected = reactor.windows.window(window).unwrap().frame_monotonic.round();
        // AX may acknowledge an adjusted frame. A later user move back to the
        // rounded projection is still new intent, even though it matches an old write.
        let mut adjusted = projected;
        adjusted.origin.y += 10.;
        reactor.handle_event(frame_changed(adjusted, true));
        apps.windows.get_mut(&window).unwrap().frame = projected;
        reactor.handle_event(frame_changed(projected, false));
        reactor.handle_event(move_to(1));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(apps.windows[&window].frame.size, projected.size);
    }
}

#[test]
fn window_moves_never_relocate_workspaces_or_strand_layout_members() {
    let (a, b) = (SpaceId::new(1), SpaceId::new(2));
    let windows = [1, 2, 3].map(|idx| WindowId::new(1, idx));
    use crate::common::config::MAX_WORKSPACES;

    for (count, at_capacity) in [(1, false), (2, false), (1, true)] {
        let mut settings = shared_settings();
        settings.default_workspace_count = count;
        let mut reactor = test_reactor_with_workspace_settings(&settings);
        reactor.config.virtual_workspaces = settings;
        reactor.handle_event(space_state_event(vec![shared_left()], vec![Some(a)]));
        let mut apps = Apps::new();
        make_active_app(&mut apps, &mut reactor, 1, make_windows(3), Some(windows[0]));
        reactor.handle_event(space_state_event(vec![shared_left(), shared_right()], vec![
            Some(a),
            Some(b),
        ]));
        let model = |r: &Reactor| {
            let store = r.layout_manager.layout_engine.workspaces();
            let owners: Vec<_> = store.catalog().map(|id| (id, store[id].space)).collect();
            (owners, windows.map(|w| r.windows.workspace_for_window(w)))
        };
        if at_capacity {
            let store = reactor.layout_manager.layout_engine.workspaces_mut();
            for _ in 1..MAX_WORKSPACES {
                store.create_workspace(a, None).unwrap();
            }
        }
        let before = model(&reactor);
        assert_eq!(
            before.0.iter().filter(|&&(_, owner)| owner == b).count(),
            count - 1,
            "display discovery must preserve the configured catalog"
        );
        let move_first = |index| {
            Event::Command(Command::Reactor(ReactorCommand::MoveWindowToDisplay {
                selector: DisplaySelector::Index(index),
                window_id: Some(1),
            }))
        };
        for _ in 0..2 {
            reactor.handle_event(move_first(1));
            apps.simulate_until_quiet(&mut reactor);
        }
        let Some(target) = reactor.layout_manager.layout_engine.workspaces().active_workspace(b)
        else {
            assert!(at_capacity);
            assert_eq!(model(&reactor), before);
            assert!(reactor.windows.record(windows[0]).unwrap().pending_transfer().is_none());
            for window in windows {
                assert!(has_window_in_layout(&mut reactor, a, shared_left(), window));
            }
            continue;
        };
        assert!(!at_capacity);
        // A newly connected display with a workspace accepts commands and pointer placement.
        let opened = WindowId::new(1, 9);
        crate::sys::window_server::set_cursor_location_override(Some(CGPoint::new(1500., 500.)));
        reactor.handle_event(Event::WindowCreated(
            opened,
            make_window_info(shared_left(), None, "New Window", None),
            None,
            None,
        ));
        apps.simulate_until_quiet(&mut reactor);
        crate::sys::window_server::set_cursor_location_override(None);
        assert_eq!(reactor.assigned_space_for_window_id(opened), Some(b));
        let wsids = windows.map(|w| reactor.test_window_server_id(w));
        reactor.handle_event(space_state_event_with(
            vec![shared_left(), shared_right()],
            vec![Some(a), Some(b)],
            |s| {
                s.membership_complete = true;
                s.active_window_spaces.extend([(wsids[0], b), (wsids[1], a), (wsids[2], a)]);
            },
        ));
        apps.simulate_until_quiet(&mut reactor);
        let (owners, members) = model(&reactor);
        assert_eq!(&owners[..before.0.len()], &before.0);
        assert_eq!(owners.len(), before.0.len() + usize::from(count == 1));
        if count == 1 {
            assert_eq!(owners.last(), Some(&(target, b)));
        }
        assert_eq!(members, [Some(target), before.1[1], before.1[2]]);
        assert!(has_window_in_layout(&mut reactor, b, shared_right(), windows[0]));
        assert!(!has_window_in_layout(&mut reactor, a, shared_left(), windows[0]));
        for window in &windows[1..] {
            assert!(has_window_in_layout(&mut reactor, a, shared_left(), *window));
            assert!(shared_left().contains(apps.windows[window].frame.mid()));
        }
        assert!(shared_right().contains(apps.windows[&windows[0]].frame.mid()));
    }
}

#[test]
fn deminiaturized_window_restores_exact_layout_including_restart() {
    for mode in [
        LayoutMode::Traditional,
        LayoutMode::Bsp,
        LayoutMode::Stack,
        LayoutMode::MasterStack,
        LayoutMode::Scrolling,
    ] {
        for (stale_snapshot, native_metadata, native_event_first) in [
            (false, false, true),
            (true, false, true),
            (true, true, true),
            (false, false, false),
        ] {
            let mut apps = Apps::new();
            let mut reactor = test_reactor();
            let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
            let space = SpaceId::new(1);
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
            reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                workspace: None,
                mode,
            });
            apps.make_app_and_settle(&mut reactor, 1, make_windows(3));
            let original = test_layout(&mut reactor, space, screen);
            let native_frames: Vec<_> =
                original.iter().map(|(wid, _)| (*wid, apps.windows[wid].frame)).collect();
            let restored = WindowId::new(1, 2);
            let owner = reactor.windows.workspace_for_window(restored).unwrap();
            if native_event_first {
                reactor.handle_event(Event::WindowServerHidden(
                    reactor.test_window_server_id(restored),
                ));
            }
            reactor.reconcile_test_membership(space, &[WindowId::new(1, 1), WindowId::new(1, 3)]);
            assert_eq!(
                reactor.windows.workspace_for_window(restored),
                Some(owner),
                "native hide preceding AX minimize must preserve the workspace"
            );
            assert!(!reactor.windows.is_temporarily_unavailable(restored));
            assert_eq!(test_layout(&mut reactor, space, screen), original);
            if stale_snapshot && native_metadata {
                let wsid = reactor.test_window_server_id(restored);
                let mut info = reactor.windows.get_window_server_info(wsid).unwrap();
                info.frame = apps.windows[&restored].frame;
                info.layer = 1;
                reactor.commit_test(|reactor, changes| {
                    reactor.update_partial_window_server_info(changes, vec![info])
                });
                assert_eq!(
                    reactor.windows.workspace_for_window(restored),
                    Some(owner),
                    "transitional native metadata while hidden must retain the workspace"
                );
                info.layer = 0;
                reactor.commit_test(|reactor, changes| {
                    reactor.update_partial_window_server_info(changes, vec![info])
                });
            } else if stale_snapshot {
                let mut transitional = reactor.windows.window(restored).unwrap().info.clone();
                transitional.is_standard = false;
                transitional.frame = apps.windows[&restored].frame;
                reactor.commit_test(|reactor, changes| {
                    reactor.on_windows_discovered_with_app_info(
                        changes,
                        restored.pid,
                        vec![(restored, transitional)],
                        vec![WindowId::new(1, 1), WindowId::new(1, 3)],
                        None,
                    )
                });
                assert_eq!(
                    reactor.windows.workspace_for_window(restored),
                    Some(owner),
                    "transitional AX metadata while hidden must retain the workspace"
                );
                reactor.windows.window_mut(restored).unwrap().info.is_standard = true;
            }
            reactor.handle_event(Event::WindowMinimized(restored));
            apps.simulate_until_quiet(&mut reactor);
            if stale_snapshot {
                let snapshot =
                    reactor.layout_manager.layout_engine.serialize_to_string(&reactor.windows);
                reactor.layout_manager.layout_engine =
                    LayoutEngine::deserialize_from_str(&snapshot).unwrap();
                reactor
                    .layout_manager
                    .layout_engine
                    .set_layout_settings(&reactor.config.settings.layout);
                let ids: Vec<_> = (1..=3).map(|idx| WindowId::new(1, idx)).collect();
                let discovered = ids
                    .iter()
                    .map(|&wid| {
                        let mut info = reactor.windows.window(wid).unwrap().info.clone();
                        info.frame = apps.windows[&wid].frame;
                        (wid, info)
                    })
                    .collect();
                for &wid in &ids {
                    reactor.windows.remove_window_assignment(wid);
                }
                reactor.commit_test(|reactor, changes| {
                    reactor.on_windows_discovered_with_app_info(changes, 1, discovered, ids, None)
                });
                apps.simulate_until_quiet(&mut reactor);
                assert!(reactor.windows.workspace_for_window(restored).is_some());
                assert!(!has_window_in_layout(&mut reactor, space, screen, restored));
            }
            let original_workspace = reactor.windows.workspace_for_window(restored).unwrap();
            reactor.reconcile_test_membership(space, &[WindowId::new(1, 1), WindowId::new(1, 3)]);
            assert_eq!(
                reactor.windows.workspace_for_window(restored),
                Some(original_workspace)
            );
            reactor.handle_test_workspace_command(space, &LayoutCommand::CreateWorkspace);
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
            apps.simulate_until_quiet(&mut reactor);
            let active_workspace =
                reactor.layout_manager.layout_engine.workspaces().active_workspace(space);
            let mut fresh = reactor.windows.window(restored).unwrap().info.clone();
            fresh.is_minimized = false;
            if stale_snapshot {
                // Some apps expose a nonstandard AX snapshot while minimized.
                reactor.windows.window_mut(restored).unwrap().info.is_standard = false;
            }

            reactor.handle_event(Event::WindowDeminiaturized(restored));
            apps.simulate_until_quiet(&mut reactor);
            // The requested inventory refresh returns the restored snapshot.
            reactor.commit_test(|reactor, changes| {
                reactor.on_windows_discovered_with_app_info(
                    changes,
                    restored.pid,
                    vec![(restored, fresh)],
                    (1..=3).map(|idx| WindowId::new(1, idx)).collect(),
                    None,
                )
            });
            apps.simulate_until_quiet(&mut reactor);
            // Restoring placement and Rift's quiet activations do not select the
            // workspace. Explicit user activation is covered separately.
            reactor.handle_event(Event::ApplicationMainWindowChanged(
                1,
                Some(restored),
                Quiet::Yes,
            ));
            reactor.handle_event(Event::ApplicationActivated(1, Quiet::Yes));
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                reactor.layout_manager.layout_engine.workspaces().active_workspace(space),
                active_workspace,
                "restoring an inactive window must not follow a quiet activation"
            );
            assert!(!has_window_in_layout(&mut reactor, space, screen, restored));
            assert!(
                !screen.contains(apps.windows[&restored].frame.mid()),
                "the restored window must remain parked outside the active workspace: {mode:?}, stale={stale_snapshot}, native={native_metadata}, frame={:?}",
                apps.windows[&restored].frame
            );

            assert_eq!(
                reactor.windows.workspace_for_window(restored),
                Some(original_workspace),
                "restore must retain the workspace where the window was minimized"
            );
            reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
            apps.simulate_until_quiet(&mut reactor);
            let layout = test_layout(&mut reactor, space, screen);
            assert_eq!(layout, original, "{mode:?} stale={stale_snapshot}");
            for (wid, frame) in native_frames {
                assert!(
                    apps.windows[&wid].frame.same_as(frame),
                    "{mode:?} stale={stale_snapshot} {wid:?}"
                );
            }
        }
    }
}

#[test]
fn restored_window_can_be_explicitly_moved_into_the_active_workspace() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    let space = SpaceId::new(1);
    let window = WindowId::new(1, 1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
    reactor.handle_event(Event::WindowMinimized(window));
    reactor.handle_test_workspace_command(space, &LayoutCommand::CreateWorkspace);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    reactor.handle_event(Event::WindowDeminiaturized(window));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
        workspace: WorkspaceSelector::Index(1),
        follow: false,
        window_id: Some(1),
    });
    apps.simulate_until_quiet(&mut reactor);
    assert!(has_window_in_layout(&mut reactor, space, screen, window));
    assert!(screen.contains(apps.windows[&window].frame.mid()));
}

#[test]
fn overview_activation_arranges_and_focuses_under_cover() {
    for (switch_workspace, restore, fails) in [
        (false, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let target = WindowId::new(1, 3);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
        let mut config = reactor.config.clone();
        config.settings.layout.scrolling.column_width_ratio = 1.;
        config.settings.layout.scrolling.preserve_window_sizes = false;
        reactor
            .layout_manager
            .layout_engine
            .set_layout_settings(&config.settings.layout);
        reactor.config = config;
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode: LayoutMode::Scrolling,
        });
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, WindowId::new(1, 1)));
        reactor.arrange_test(false, Some(space));
        apps.simulate_until_quiet(&mut reactor);
        if switch_workspace {
            reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
                workspace: WorkspaceSelector::Index(1),
                follow: false,
                window_id: Some(3),
            });
            apps.simulate_until_quiet(&mut reactor);
        }
        let workspace = reactor.test_workspace_ids(space)[usize::from(switch_workspace)];
        apps.requests();
        // Deliberately leave the ordinary presenter busy. A covered handoff must
        // dispatch the final native placements without waiting for its next tick.
        let (animation_tx, animation_rx) = super::animation::AnimationSender::channel();
        reactor.animation_tx = Some(animation_tx);
        let (wm_tx, mut wm_rx) = actor::channel();
        reactor.channels.wm_sender = Some(wm_tx);
        let (verify_tx, mut verify_rx) = actor::channel();
        reactor.window_notify_tx = Some(verify_tx);
        reactor.handle_event(Event::ApplicationGloballyDeactivated(target.pid));
        let stamp = Instant::now();
        let display = reactor.space_state.screen_by_space(space).unwrap().display_uuid.clone();
        let (raise_tx, mut raise_rx) = actor::channel();
        reactor.focus_plans = Some(raise_tx);
        reactor.windows.mark_window_hidden(reactor.test_window_server_id(target));
        reactor.handle_event(Event::OverviewSelectWorkspace {
            display: display.clone(),
            workspace,
            window: Some(target),
            transition: Some(stamp),
        });
        let requests = apps.requests();
        assert!(requests.iter().any(|request| matches!(request,
        Request::SetWindowFrames(frames, _, _, _, _) if frames.iter().any(|(id, _)| *id == target)
    )), "workspace must be placed behind the overview, not left on the presentation queue: {requests:?}");
        assert!(
            animation_rx.commands.try_iter().all(|message| !matches!(
                message,
                super::animation::Message::Camera(_) | super::animation::Message::Replace(_)
            )),
            "the overview must own the only visible transition"
        );
        let prepared = std::iter::from_fn(|| wm_rx.try_recv().ok())
            .find_map(|(_, e)| match e {
                WmEvent::OverviewActivationTarget(target) => Some(target),
                _ => None,
            })
            .expect("workspace preparation must reply before revealing native windows");
        assert_eq!(
            (prepared.workspace, prepared.window, prepared.stamp),
            (workspace, Some(target), stamp)
        );
        assert_eq!(prepared.frames.len(), if switch_workspace { 1 } else { 3 });
        let request = next_raise(&mut raise_rx);
        assert_eq!(
            request.focus_window.map(|(window, _)| window),
            Some(target),
            "stale native visibility must not replace the explicitly selected window"
        );
        animation_rx.commands.try_iter().for_each(drop);
        let (authority, mode) = requests
            .iter()
            .find_map(|request| match request {
                Request::Focus(window, authority, mode) if *window == target => {
                    Some((authority, mode))
                }
                _ => None,
            })
            .unwrap();
        assert!(matches!(
            (switch_workspace, mode),
            (true, focus::FocusMode::NativeFirst) | (false, focus::FocusMode::Raise)
        ));
        assert!(authority.try_issue());
        reactor.handle_event(Event::ApplicationGloballyActivated(target.pid));
        let sibling = WindowId::new(target.pid, 1);
        if !fails {
            // The target can be observed while the app is still executing. On
            // activation, macOS may restore a different window in the same app.
            reactor.handle_event(Event::WindowServerFocusChanged(target, space, None));
        }
        reactor.handle_event(Event::ApplicationMainWindowChanged(
            target.pid,
            Some(if restore { sibling } else { target }),
            Quiet::No,
        ));
        reactor.handle_event(Event::ApplicationActivated(target.pid, Quiet::No));
        assert!(authority.is_current());
        assert!(
            !std::iter::from_fn(|| wm_rx.try_recv().ok())
                .any(|(_, event)| matches!(event, WmEvent::OverviewFocusOutcome(_, _)))
        );
        let deadline = reactor.focus.deadline();
        reactor.handle_event(Event::FocusExecuted(
            target,
            authority.generation,
            if fails {
                focus::FocusExecution::Failed
            } else if switch_workspace {
                focus::FocusExecution::NativeOnly
            } else {
                focus::FocusExecution::Issued
            },
        ));

        if restore {
            // The active native Space can differ from the destination. A
            // notification from the active Space cannot authorize the reveal.
            reactor.handle_event(Event::WindowServerFocusChanged(target, SpaceId::new(42), None));
            let (_, VerifyFocus(destination, verification)) = verify_rx.try_recv().unwrap() else {
                panic!("expected destination verification");
            };
            assert_eq!(destination, space);
            assert!(reactor.focus.pending().is_some());
            reactor.handle_event(Event::FocusVerified(
                verification.generation,
                destination,
                Some(sibling),
                Instant::now(),
            ));
            let repair = apps
                .requests()
                .into_iter()
                .find_map(|request| match request {
                    Request::Focus(window, authority, focus::FocusMode::Raise)
                        if window == target =>
                    {
                        Some(authority)
                    }
                    _ => None,
                })
                .expect("restored sibling should cause one corrective execution");
            assert_eq!(reactor.focus.deadline(), deadline);
            assert!(repair.try_issue());
            reactor.handle_event(Event::FocusExecuted(
                target,
                repair.generation,
                focus::FocusExecution::Issued,
            ));
            assert!(
                reactor.focus.pending().is_some(),
                "execution alone cannot authorize reveal"
            );
            reactor.handle_event(Event::WindowServerFocusChanged(target, space, None));
        } else {
            assert!(
                verify_rx.try_recv().is_err(),
                "fresh matching evidence needs no resolver wake"
            );
        }
        assert!(reactor.focus.pending().is_none());
        assert!(std::iter::from_fn(|| wm_rx.try_recv().ok()).any(
            |(_, event)| matches!(event, WmEvent::OverviewFocusOutcome(at, focused) if at == stamp && focused != fails)
        ));
        assert!(
            animation_rx.commands.try_iter().all(|message| !matches!(
                message,
                super::animation::Message::Camera(_) | super::animation::Message::Replace(_)
            )),
            "late focus completion must place the final viewport without another scroll"
        );
        let (reply, mut snapshots) = actor::channel();
        reactor.handle_loop_event(Event::Query(query::QueryRequest::Overview {
            shared: true,
            generation: 7,
            moved: Some(target),
            reply,
        }));
        let (
            _,
            crate::actor::mission_control::Event::Snapshot {
                generation, moved, workspaces, ..
            },
        ) = snapshots.try_recv().unwrap()
        else {
            panic!("overview metadata must arrive through its asynchronous reply");
        };
        assert_eq!((generation, moved), (7, Some(target)));
        let frame = workspaces
            .iter()
            .flat_map(|ws| &ws.windows)
            .find(|w| w.id == target)
            .map(|w| w.layout_frame.unwrap_or(w.info.frame))
            .expect("overview must know the final frame before asynchronous native focus");
        assert!(
            frame.min().x >= screen.min().x && frame.max().x <= screen.max().x,
            "activation target is still in the old scrolling viewport: {frame:?}"
        );
        assert!(
            prepared.frames.iter().any(|&(id, f)| id == target && f.same_as(frame)),
            "prepared native placement and overview destination must agree"
        );
        assert_eq!(
            reactor.layout_manager.layout_engine.focused_window(),
            Some(target)
        );
        // Empty workspaces require the same preparation acknowledgement, even
        // though no selected window can provide one.
        let empty = reactor.test_workspace_ids(space)[2];
        reactor.handle_event(Event::OverviewSelectWorkspace {
            display,
            workspace: empty,
            window: None,
            transition: Some(stamp),
        });
        let empty_target = std::iter::from_fn(|| wm_rx.try_recv().ok())
            .find_map(|(_, e)| match e {
                WmEvent::OverviewActivationTarget(target) => Some(target),
                _ => None,
            })
            .expect("empty workspaces must acknowledge preparation too");
        assert_eq!(empty_target.workspace, empty);
        assert!(empty_target.window.is_none() && empty_target.frames.is_empty());
    }
}

#[test]
fn display_refresh_reapplies_frames_when_macos_resized_windows_without_notification() {
    let (mut apps, mut reactor) = test_context();
    let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1920., 1039.));
    let space = SpaceId::new(1);
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(5));
    reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
        workspace: None,
        mode: LayoutMode::Scrolling,
    });
    apps.simulate_until_quiet(&mut reactor);
    let expected: Vec<_> = apps.windows.iter().map(|(&wid, window)| (wid, window.frame)).collect();
    assert!(expected.iter().any(|(_, frame)| {
        crate::model::hidden_window_placement::HiddenWindowPlacement::is_hidden(screen, *frame, &[])
    }));
    // macOS can resize windows during hotplug without a usable AX notification.
    // Keep both Rift's observed frame and its transaction cache unchanged.
    for window in apps.windows.values_mut() {
        window.frame.size.height = 1065.;
    }
    let mut snapshot =
        forwarded_space_state(make_screen_snapshots(vec![screen], vec![Some(space)]));
    snapshot.display_set_changed = true;
    snapshot.should_force_refresh_layout = true;
    snapshot.membership_complete = false;
    reactor.handle_event(Event::SpaceStateChanged(snapshot));
    apps.simulate_until_quiet(&mut reactor);
    for (wid, frame) in expected {
        assert!(
            apps.windows[&wid].frame.same_as(frame),
            "stale frame for {wid:?}: {:?}",
            apps.windows[&wid].frame
        );
    }
}

mod claims;

#[test]
fn indexed_moves_reject_ambiguous_windows_and_prefer_the_command_space() {
    let mut reactor = test_reactor();
    let [source, target, first_home, second_home] = [1, 2, 3, 4].map(SpaceId::new);
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(source), Some(target)],
        |state| state.command_space = Some(source),
    ));
    let windows = [WindowId::new(1, 1), WindowId::new(2, 1)];
    let homes = [first_home, second_home].map(|space| reactor.test_workspace(space, 0));
    for (i, window) in windows.into_iter().enumerate() {
        reactor.add_test_window(window, WindowServerId::new(100 + i as u32), None, shared_left());
        assert!(reactor.assign_test_window_to_workspace(
            [first_home, second_home][i],
            window,
            homes[i]
        ));
    }

    let move_to_display = || {
        Event::Command(Command::Reactor(ReactorCommand::MoveWindowToDisplay {
            selector: DisplaySelector::Index(1),
            window_id: Some(1),
        }))
    };
    reactor.handle_event(move_to_display());
    assert_eq!(
        windows.map(|window| reactor.windows.workspace_for_window(window)),
        homes.map(Some)
    );

    reactor.handle_event(Event::Command(Command::Layout(
        LayoutCommand::MoveWindowToWorkspace {
            workspace: WorkspaceSelector::Index(1),
            follow: false,
            window_id: Some(1),
        },
    )));
    assert_eq!(
        windows.map(|window| reactor.windows.workspace_for_window(window)),
        homes.map(Some)
    );

    let source_workspace = reactor.test_workspace(source, 0);
    assert!(reactor.assign_test_window_to_workspace(source, windows[0], source_workspace));
    reactor.handle_event(move_to_display());
    assert_eq!(reactor.assigned_space_for_window_id(windows[0]), Some(target));
    assert_eq!(
        reactor.assigned_space_for_window_id(windows[1]),
        Some(second_home)
    );
}

#[test]
fn explicit_move_places_a_minimized_window_on_its_new_display_after_restore() {
    for floating in [false, true] {
        let (mut apps, mut reactor, _, target) = two_displays(shared_settings());
        let window = WindowId::new(1, 1);
        if floating {
            reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
        }
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_event(Event::WindowMinimized(window));
        apps.simulate_until_quiet(&mut reactor);
        let minimized_frame = apps.windows[&window].frame;
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::MoveWindowToDisplay {
                selector: DisplaySelector::Index(1),
                window_id: Some(window.idx.get()),
            },
        )));
        apps.simulate_until_quiet(&mut reactor);

        let destination =
            reactor.layout_manager.layout_engine.workspaces().active_workspace(target);
        assert!(destination.is_some());
        assert_eq!(reactor.windows.workspace_for_window(window), destination);
        assert_eq!(apps.windows[&window].frame, minimized_frame);
        assert!(!has_window_in_layout(
            &mut reactor,
            target,
            shared_right(),
            window
        ));

        reactor.handle_event(Event::WindowDeminiaturized(window));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(reactor.windows.workspace_for_window(window), destination);
        assert_eq!(
            has_window_in_layout(&mut reactor, target, shared_right(), window),
            !floating,
        );
        assert_eq!(
            reactor.layout_manager.layout_engine.is_window_floating(window),
            floating
        );
        assert!(shared_right().contains(apps.windows[&window].frame.mid()));
    }
}

#[test]
fn master_restore_returns_a_window_to_the_display_it_was_saved_on() {
    let (mut apps, mut reactor, a, b) = two_displays(Default::default());
    let window = WindowId::new(1, 1);
    reactor.windows.window_mut(window).unwrap().info.bundle_id = Some("com.example".into());
    let path = std::env::temp_dir().join(format!("rift-displays-{}.ron", std::process::id()));
    let engine = &reactor.layout_manager.layout_engine;
    engine.save_current_layout(path.clone(), &reactor.windows, Some(a)).unwrap();
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWindowToDisplay {
            selector: DisplaySelector::Index(1),
            window_id: Some(1),
        },
    )));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(b));

    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::RestoreLayout {
        path: path.clone(),
        scope: layout::RestoreScope::Displays,
        source: layout::RestoreSource::CurrentSpace,
    })));
    let _ = std::fs::remove_file(path);

    assert_eq!(reactor.assigned_space_for_window_id(window), Some(a));
    let pending = reactor.windows.record(window).unwrap().pending_transfer();
    assert_eq!(pending.map(|transfer| transfer.requested_space), Some(a));
}

#[test]
fn master_restore_returns_a_floating_window_to_its_saved_frame() {
    let (mut apps, mut reactor, a, b) = two_displays(Default::default());
    let window = WindowId::new(1, 1);
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    apps.simulate_until_quiet(&mut reactor);
    let saved = CGRect::new(CGPoint::new(200., 100.), CGSize::new(300., 200.));
    let state = reactor.windows.window_mut(window).unwrap();
    state.info.bundle_id = Some("com.example".into());
    state.frame_monotonic = saved;
    let path = std::env::temp_dir().join(format!("rift-floating-{}.ron", std::process::id()));
    let engine = &reactor.layout_manager.layout_engine;
    engine.save_current_layout(path.clone(), &reactor.windows, Some(a)).unwrap();
    reactor.handle_event(Event::Command(Command::Reactor(
        ReactorCommand::MoveWindowToDisplay {
            selector: DisplaySelector::Index(1),
            window_id: Some(1),
        },
    )));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(b));
    // A projection intent from the session being replaced must not outlive the restore.
    let stale = CGRect::new(CGPoint::new(600., 500.), CGSize::new(300., 200.));
    reactor.windows.clear_floating_display_geometry(window);
    reactor
        .windows
        .project_floating_frame(window, stale, Some(shared_left()), shared_right());

    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::RestoreLayout {
        path: path.clone(),
        scope: layout::RestoreScope::Displays,
        source: layout::RestoreSource::CurrentSpace,
    })));
    let _ = std::fs::remove_file(path);

    let pending = reactor.windows.record(window).unwrap().pending_transfer();
    assert_eq!(
        pending.and_then(|transfer| transfer.requested_frame),
        Some(saved)
    );
}

#[test]
fn ax_dialog_is_unmanaged_and_blocks_mouse_focus_until_hidden() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1512., 982.))],
        vec![Some(space)],
    ));
    reactor.handle_events(apps.make_app(1, make_windows(1)));
    let target = WindowId::new(1, 1);
    let dialog_pid = 1234; // Owner returned by the WindowServer fixture.
    let about = WindowId::new(dialog_pid, 1);
    let mut info = make_windows(1).remove(0);
    info.bundle_id = Some("com.test.dialog".into());
    info.ax_role = Some("AXWindow".into());
    info.ax_subrole = Some("AXDialog".into());
    info.is_resizable = false;
    info.title.clear();
    info.frame = CGRect::new(CGPoint::new(616., 144.), CGSize::new(280., 503.));
    reactor.handle_events(apps.make_app_with_opts(dialog_pid, vec![info], Some(about), true, true));
    reactor.handle_event(Event::ApplicationGloballyActivated(dialog_pid));
    assert!(!reactor.windows.window(about).unwrap().is_admitted());
    assert!(reactor.test_workspace_for_window(space, about).is_none());
    assert!(reactor.transient_blocks_mouse_focus());
    let (raise_tx, mut raise_rx) = actor::channel();
    reactor.focus_plans = Some(raise_tx);
    reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
    assert!(raise_rx.try_recv().is_err());
    let wsid = reactor.test_window_server_id(about);
    reactor.handle_event(Event::WindowServerHidden(wsid));
    assert!(!reactor.transient_blocks_mouse_focus());
    assert!(reactor.should_raise_on_mouse_over(target, Some(space)));
    reactor.handle_event(Event::WindowServerUnhidden(wsid));
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.handle_event(Event::WindowClosed(wsid));
    assert!(!reactor.transient_blocks_mouse_focus());

    let mut dialog = make_windows(1).remove(0);
    dialog.ax_role = Some("AXWindow".into());
    dialog.ax_subrole = Some("AXDialog".into());
    dialog.sys_id = Some(WindowServerId::new(20002));
    let created = WindowId::new(dialog_pid, 2);
    reactor.handle_event(Event::WindowCreated(created, dialog, None, None));
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.handle_event(Event::WindowDestroyed(created));
    assert!(!reactor.transient_blocks_mouse_focus());

    let mut overlay = make_window(2);
    overlay.ax_role = Some("AXWindow".into());
    overlay.ax_subrole = Some("AXSystemDialog".into());
    let overlay_id = WindowServerId::new(20002);
    overlay.sys_id = Some(overlay_id);
    overlay.ignores_mouse_events = true;
    reactor.handle_event(Event::WindowCreated(created, overlay.clone(), None, None));
    assert!(!reactor.windows.is_admitted(created));
    reactor.handle_event(Event::MouseMoved(reactor.test_window_server_id(target)));
    let (_, plan) = raise_rx.try_recv().expect("click-through overlays must allow hover focus");
    assert_eq!(plan.focus_window.map(|(window, _)| window), Some(target));

    // The reappearance snapshot reports that the window now accepts input.
    reactor.handle_event(Event::WindowServerAppeared(
        overlay_id,
        space,
        SpaceEventKind::User,
    ));
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.discover_test_windows(dialog_pid, vec![(created, overlay)], vec![]);
    assert!(!reactor.transient_blocks_mouse_focus());

    let mut report = make_windows(1).remove(0);
    report.bundle_id = Some("com.test.dialog".into());
    report.ax_role = Some("AXWindow".into());
    report.ax_subrole = Some("AXStandardWindow".into());
    report.is_resizable = true;
    let primary = WindowId::new(3, 1);
    reactor.handle_events(apps.make_app_with_opts(3, vec![report], Some(primary), true, true));
    reactor.handle_event(Event::ApplicationGloballyActivated(3));
    assert!(reactor.windows.window(primary).unwrap().is_admitted());
    assert!(reactor.test_workspace_for_window(space, primary).is_some());
    assert!(!reactor.transient_blocks_mouse_focus());
}

#[test]
fn native_only_transient_appearance_preserves_discovery_and_scopes_hover_cancellation() {
    for background in [false, true] {
        let (_apps, mut reactor, space, main, mut info) = pending_activation_context();
        if background {
            info.pid += 1;
        }
        reactor.submit_focus(
            FocusPlan {
                focus_window: Some((main, None)),
                pointer: true,
                ..Default::default()
            },
            None,
        );
        reactor.transient_focus.native(info.id, info.pid, space, true);
        let app = reactor.apps.get(&info.pid).is_some();
        if !app {
            reactor.add_test_app(info.pid);
        }
        reactor.commit_test(|reactor, changes| {
            reactor.reconcile_native_appearance(
                changes,
                info.id,
                space,
                SpaceEventKind::User,
                topology_workflow::WindowServerAppearedObservations {
                    resolved_space: Some(space),

                    last_known_user_space: Some(space),
                    window_server_info: Some(info),
                    tiny_eligible: true,
                },
            )
        });
        assert!(reactor.window_inventory_manager.in_flight.contains_key(&info.pid));
        assert!(reactor.windows.tracked_window_id(info.id).is_none());
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        assert_eq!(reactor.focus.pending().is_none(), !background);
        reactor.discover_test_windows(main.pid, vec![], vec![main]);
        assert!(
            reactor.last_sls_notification_ids.contains(&info.id.as_u32()),
            "native-only transients need lifecycle notifications too"
        );
        reactor.handle_event(Event::ApplicationGloballyActivated(info.pid));
        assert!(reactor.transient_blocks_mouse_focus());
        reactor.handle_event(Event::ApplicationGloballyActivated(main.pid));
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        // Attached sheets/popovers are classified by the appearance query but
        // excluded from the parent-filtered manageable-window Space inventory.
        let main_wsid = reactor.test_window_server_id(main);
        assert!(reactor.windows.is_window_visible(main_wsid));
        reactor.space_state.membership_complete = true;
        reactor.commit_test(|reactor, changes| {
            reactor.reconcile_authoritative_active_window_snapshot(changes, vec![], false, &[])
        });
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        assert!(
            !reactor.windows.is_window_visible(main_wsid),
            "ordinary snapshot absence must still hide normal windows"
        );
        reactor.handle_event(Event::WindowServerHidden(info.id));
        reactor.commit_test(|reactor, changes| {
            reactor.reconcile_authoritative_active_window_snapshot(changes, vec![], false, &[])
        });
        assert!(!reactor.transient_blocks_mouse_focus());
        reactor.handle_event(Event::WindowServerUnhidden(info.id));
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        window_server::set_window_spaces_override(info.id, Some(vec![99]));
        reactor.handle_event(Event::WindowServerDestroyed(
            info.id,
            space,
            SpaceEventKind::User,
        ));
        window_server::set_window_spaces_override(info.id, None);
        assert!(!reactor.transient_blocks_mouse_focus());
        assert!(reactor.transient_focus.windows.contains_key(&info.id));
        // A delayed departure from the old Space must preserve a visible return.
        window_server::set_window_spaces_override(info.id, Some(vec![space.get()]));
        reactor.handle_event(Event::WindowServerDestroyed(
            info.id,
            SpaceId::new(99),
            SpaceEventKind::User,
        ));
        window_server::set_window_spaces_override(info.id, None);
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        reactor.handle_event(Event::WindowServerAppeared(info.id, space, SpaceEventKind::User));
        assert!(!reactor.transient_blocks_mouse_focus());
        reactor.transient_focus.native(info.id, info.pid, space, true);
        assert_eq!(reactor.transient_blocks_mouse_focus(), !background);
        reactor.handle_event(Event::TopologyInvalidated(next_test_topology_revision()));
        assert!(reactor.refreshes_blocked());
        reactor.handle_loop_event(Event::WindowClosed(info.id));
        assert!(!reactor.transient_blocks_mouse_focus());
        assert!(reactor.windows.contains_window(main));
        reactor.transient_focus.native(info.id, info.pid, space, true);
        reactor.handle_event(Event::ApplicationThreadTerminated(info.pid));
        assert!(!reactor.transient_blocks_mouse_focus());
    }
}

#[test]
fn admission_loss_suspends_membership_until_return_or_destruction() {
    for (role, subrole, standard, root, manage) in [
        ("AXWindow", "AXDialog", false, true, None),
        ("AXWindow", "AXSystemDialog", false, true, Some(true)),
        ("AXSheet", "", false, false, Some(true)),
        ("AXPopover", "", false, false, Some(true)),
        ("AXWindow", "AXStandardWindow", false, true, None),
        ("AXWindow", "AXStandardWindow", true, false, None),
    ] {
        let cfg = crate::common::config::VirtualWorkspaceSettings {
            default_workspace_count: 2,
            app_rules: vec![crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp2".into()),
                manage,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut reactor = test_reactor_with_workspace_settings(&cfg);
        let mut apps = Apps::new();
        let space = SpaceId::new(1);
        apps.make_app_and_settle_on_screen(
            &mut reactor,
            CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.)),
            space,
            2,
            make_windows(1),
        );
        let wid = WindowId::new(2, 1);
        let home = reactor.test_workspace_for_window(space, wid).unwrap();
        let other = reactor.test_workspace(space, 1);
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(1));
        let original = reactor.windows.window(wid).unwrap().info.clone();
        let mut info = original.clone();
        info.ax_role = Some(role.into());
        info.ax_subrole = Some(subrole.into());
        info.is_standard = standard;
        info.is_root = root;
        let popup = WindowId::new(2, 2);
        let mut popup_info = info.clone();
        popup_info.sys_id = Some(WindowServerId::new(20002));
        for _ in 0..2 {
            reactor.discover_test_windows(
                2,
                vec![(wid, info.clone()), (popup, popup_info.clone())],
                vec![],
            );
            assert!(!reactor.windows.is_admitted(wid));
            assert_eq!(reactor.test_workspace_for_window(space, wid), Some(home));
            assert!(reactor.test_workspace_for_window(space, popup).is_none());
            assert_eq!(
                reactor.windows.window(wid).unwrap().info.ax_subrole,
                info.ax_subrole
            );
        }
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        // Selecting the owning workspace must not resume an inadmissible window.
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(0));
        assert!(!reactor.windows.is_admitted(wid));
        assert!(!has_window_in_layout(&mut reactor, space, screen, wid));
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(1));
        reactor.discover_test_windows(2, vec![(wid, original)], vec![popup]);
        assert!(reactor.windows.is_admitted(wid));
        assert_eq!(reactor.test_workspace_for_window(space, wid), Some(home));
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace(space),
            Some(other)
        );
        reactor.handle_test_workspace_command(space, &LayoutCommand::SwitchToWorkspace(0));
        assert!(has_window_in_layout(&mut reactor, space, screen, wid));
        // Permanent destruction must still discard retained ownership.
        reactor.discover_test_windows(2, vec![(wid, info)], vec![popup]);
        reactor.handle_event(Event::WindowDestroyed(wid));
        assert!(reactor.test_workspace_for_window(space, wid).is_none());
        assert!(!reactor.windows.contains_window(wid));
    }
}

#[test]
fn ax_reclassification_updates_blocking_and_preserves_native_only_identity() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.))],
        vec![Some(space)],
    ));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    reactor.handle_event(Event::ApplicationGloballyActivated(2));
    let wid = WindowId::new(2, 1);
    let wsid = reactor.test_window_server_id(wid);
    let mut info = reactor.windows.window(wid).unwrap().info.clone();
    info.ax_role = Some("AXWindow".into());
    info.ax_subrole = Some("AXDialog".into());
    reactor.discover_test_windows(2, vec![(wid, info.clone())], vec![]);
    assert!(reactor.transient_blocks_mouse_focus());
    assert!(!reactor.windows.window(wid).unwrap().is_admitted());
    info.ax_subrole = Some("AXStandardWindow".into());
    reactor.discover_test_windows(2, vec![(wid, info.clone())], vec![]);
    assert!(!reactor.transient_blocks_mouse_focus());
    assert!(reactor.windows.window(wid).unwrap().is_admitted());
    let mut native = reactor.windows.get_window_server_info(wsid).unwrap();
    reactor.transient_focus.native(native.id, native.pid, space, true);
    // Missing AX role metadata cannot erase positive native evidence.
    info.ax_role = None;
    info.ax_subrole = None;
    reactor.discover_test_windows(2, vec![(wid, info)], vec![]);
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.windows.reconcile_ax_identity(wid, Some(WindowServerId::new(999)));
    assert!(reactor.windows.tracked_window_id(wsid).is_none());
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.handle_event(Event::WindowClosed(wsid));
    assert!(!reactor.transient_blocks_mouse_focus());
    native.id = WindowServerId::new(999);
    reactor.transient_focus.native(native.id, native.pid, space, true);
    reactor.windows.track_window_server_info(native);
    reactor.windows.observe_native_space(native.id, space, true);
    assert!(reactor.transient_blocks_mouse_focus());
    window_server::set_window_spaces_override(native.id, Some(vec![]));
    window_server::set_window_ordered_in_override(native.id, Some(false));
    reactor.handle_event(Event::WindowServerDestroyed(
        native.id,
        space,
        SpaceEventKind::User,
    ));
    window_server::set_window_spaces_override(native.id, None);
    window_server::set_window_ordered_in_override(native.id, None);
    assert!(!reactor.transient_blocks_mouse_focus());
    assert!(!reactor.windows.contains_window(wid));
}

#[test]
fn native_admission_veto_survives_manage_rule() {
    let (mut apps, mut reactor, space, main, _) = pending_activation_context();
    let id = WindowServerId::new(20003);
    reactor.transient_focus.native(id, main.pid, space, true);
    let wid = WindowId::new(main.pid, 3);
    let mut info = make_windows(1).remove(0);
    info.sys_id = Some(id);
    info.ax_role = Some("AXWindow".into());
    info.ax_subrole = Some("AXStandardWindow".into());
    reactor.handle_event(Event::WindowCreated(wid, info, None, None));
    let window = reactor.windows.window_mut(wid).unwrap();
    window.manage_override = Some(true);
    assert!(!window.is_admitted());
    assert!(reactor.test_workspace_for_window(space, wid).is_none());
    reactor.handle_event(Event::WindowServerHidden(id));
    assert!(reactor.test_workspace_for_window(space, wid).is_none());
    reactor.handle_event(Event::WindowServerAppeared(id, space, SpaceEventKind::User));
    assert!(reactor.test_workspace_for_window(space, wid).is_none());
    reactor.transient_focus.native(id, main.pid, space, false);
    reactor.handle_event(Event::WindowServerAppeared(id, space, SpaceEventKind::User));
    assert!(reactor.test_active_workspace_windows(space).contains(&wid));
    let layouts = reactor.layout_calculations.len();
    reactor.handle_event(Event::WindowServerAppeared(id, space, SpaceEventKind::User));
    assert_eq!(reactor.layout_calculations.len(), layouts);
    apps.simulate_until_quiet(&mut reactor);
}

#[test]
fn manage_rule_admits_a_window_ax_reports_as_a_dialog() {
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    for (manage, admitted) in [(Some(true), true), (None, false)] {
        let cfg = crate::common::config::VirtualWorkspaceSettings {
            app_rules: vec![crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp1".into()),
                manage,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut reactor = test_reactor_with_workspace_settings(&cfg);
        let mut apps = Apps::new();
        let mut info = make_window(1);
        info.ax_role = Some("AXWindow".into());
        info.ax_subrole = Some("AXDialog".into());
        info.is_standard = false;
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, vec![info]);
        let wid = WindowId::new(1, 1);
        assert_eq!(
            reactor.windows.is_admitted(wid),
            admitted,
            "manage = {manage:?} must decide admission for an AX dialog window"
        );
        // The focus guard only blocks while the app is globally frontmost.
        reactor.handle_event(Event::ApplicationGloballyActivated(1));
        assert_eq!(
            reactor.transient_blocks_mouse_focus(),
            !admitted,
            "manage = {manage:?} must decide whether the AX dialog blocks mouse focus"
        );
    }
}

#[test]
fn only_current_actor_exit_clears_native_blockers() {
    let (_, mut reactor, space, main, info) = pending_activation_context();
    let active = reactor.apps[&main.pid].handle.clone();
    let (stale, _) = AppThreadHandle::channel();
    reactor.transient_focus.native(info.id, main.pid, space, true);
    reactor.handle_event(Event::AppActorExited(main.pid, stale));
    assert!(reactor.transient_blocks_mouse_focus());
    reactor.handle_event(Event::AppActorExited(main.pid, active));
    assert!(!reactor.transient_blocks_mouse_focus());
}

#[test]
fn rule_owned_window_survives_late_cross_display_notifications() {
    use crate::layout_engine::systems::LayoutSystem;
    let mut settings = shared_settings();
    settings.app_rules = vec![crate::common::config::AppWorkspaceRule {
        app_id: Some("com.testapp1".into()),
        workspace: Some(WorkspaceSelector::Index(1)),
        ..Default::default()
    }];
    let (mut apps, mut reactor, a, b) = two_displays(settings);
    let window = WindowId::new(1, 1002);
    let wsid = WindowServerId::new(1002);
    let frame = CGRect::new(CGPoint::new(1500., 200.), CGSize::new(400., 400.));
    reactor.handle_event(Event::WindowCreated(
        window,
        make_window_info(frame, Some(wsid), "Ghostty", None),
        None,
        None,
    ));
    assert_eq!(
        reactor.assigned_space_for_window_id(window),
        Some(a),
        "creation finalization"
    );
    let owner = reactor.windows.workspace_for_window(window).unwrap();
    for _ in 0..2 {
        reactor.handle_event(Event::WindowServerAppeared(wsid, b, SpaceEventKind::User));
        assert_eq!(
            reactor.windows.workspace_for_window(window),
            Some(owner),
            "late appearance"
        );
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(b, window));
        assert_eq!(
            reactor.windows.workspace_for_window(window),
            Some(owner),
            "duplicate add"
        );
        reactor.commit_test(|reactor, changes| {
            reactor.reconcile_windows_in_authoritative_active_snapshot(
                changes,
                &[(wsid, Some(b))],
                &[],
            )
        });
        assert_eq!(
            reactor.windows.workspace_for_window(window),
            Some(owner),
            "pending snapshot"
        );
    }
    apps.simulate_until_quiet(&mut reactor);
    let workspace = &reactor.layout_manager.layout_engine.workspaces()[owner];
    assert!(
        workspace
            .layout_system
            .contains_window(workspace.active_layout().unwrap(), window)
    );
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(a));
    assert!(shared_left().contains(apps.windows[&window].frame.mid()));
    reactor.handle_event(space_state_event_with(
        vec![shared_left(), shared_right()],
        vec![Some(a), Some(b)],
        |s| {
            s.membership_complete = true;
            s.active_window_spaces.insert(wsid, a);
        },
    ));
    assert!(reactor.windows.record(window).unwrap().pending_transfer().is_none());
    let before = test_layout(&mut reactor, a, shared_left());
    let focused = reactor.layout_manager.layout_engine.focused_window();
    apps.requests();
    for _ in 0..2 {
        reactor.handle_event(Event::WindowServerAppeared(wsid, b, SpaceEventKind::User));
        reactor.handle_test_layout_event(LayoutEvent::WindowAdded(b, window));
    }
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), focused);
    assert!(reactor.windows.record(window).unwrap().pending_transfer().is_none());
    assert!(apps.requests().is_empty(), "duplicates must not write geometry");
    assert_eq!(reactor.windows.workspace_for_window(window), Some(owner));
    assert_eq!(test_layout(&mut reactor, a, shared_left()), before);
}

#[test]
fn native_fullscreen_restores_middle_window_exactly_across_notification_orderings() {
    use crate::model::window_store::InventoryWindowObservation;
    for mode in [
        LayoutMode::Bsp,
        LayoutMode::Traditional,
        LayoutMode::Stack,
        LayoutMode::MasterStack,
        LayoutMode::Scrolling,
    ] {
        for early in 0..8 {
            let mut apps = Apps::new();
            let mut reactor = test_reactor();
            let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
            let space = SpaceId::new(1);
            let fullscreen = SpaceId::new(0x400000001);
            reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
            reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                workspace: None,
                mode,
            });
            apps.make_app_and_settle(&mut reactor, 1, make_windows(3));
            let window = WindowId::new(1, 2);
            let wsid = reactor.test_window_server_id(window);
            let original = test_layout(&mut reactor, space, screen);
            let native_frames: Vec<_> =
                original.iter().map(|(wid, _)| (*wid, apps.windows[wid].frame)).collect();
            reactor
                .handle_test_layout_event(LayoutEvent::WindowFocused(space, WindowId::new(1, 1)));
            let topology =
                reactor.layout_manager.layout_engine.serialize_to_string(&reactor.windows);
            if early >= 6 {
                reactor.mark_test_window_visible_in_space(wsid, space);
            }
            if early == 1 || early >= 6 {
                reactor.commit_test(|reactor, changes| {
                    reactor.reconcile_native_departure(
                        changes,
                        wsid,
                        space,
                        SpaceEventKind::User,
                        topology_workflow::WindowServerDestroyedObservations {
                            resolved_space: Some(space),

                            ordered_in: Some(false),
                            suitable: Some(true),
                        },
                    )
                });
            } else if early == 2 {
                let retired = reactor.windows.inventory_retirements(
                    1,
                    [WindowId::new(1, 1), WindowId::new(1, 3)],
                    |_| false,
                    |_, info| InventoryWindowObservation {
                        info,
                        suitable: Some(true),
                        ordered_in: Some(false),
                    },
                );
                assert!(retired.is_empty(), "ordered out is not closed");
            }
            if early >= 6 {
                // The log reports native departure, then an ordered-out resize
                // to the fullscreen content rect before fullscreen membership.
                reactor.handle_event(Event::WindowServerHidden(wsid));
                reactor.handle_event(Event::WindowFrameChanged(
                    window,
                    CGRect::new(CGPoint::new(0., 1.), CGSize::new(1000., 999.)),
                    Some(
                        reactor
                            .window_tx_store
                            .get(&wsid)
                            .map_or_else(TransactionId::default, |write| write.txid),
                    ),
                    Requested(false),
                    Some(if early == 7 {
                        MouseState::Down
                    } else {
                        MouseState::Up
                    }),
                ));
                if early == 7 {
                    reactor.handle_event(Event::MouseUp(crate::actor::drag::MouseButton::Left));
                }
            }
            if early == 3 || early == 4 {
                reactor.space_state.fullscreen_spaces.insert(fullscreen);
                if early == 4 {
                    crate::sys::window_server::set_window_spaces_override(
                        wsid,
                        Some(vec![fullscreen.get()]),
                    );
                }
                // Native membership can lose the window before fullscreen entry
                // or an ordered-out notification identifies the transition.
                reactor
                    .reconcile_test_membership(space, &[WindowId::new(1, 1), WindowId::new(1, 3)]);
                if early == 3 {
                    assert!(
                        !reactor.windows.is_temporarily_unavailable(window),
                        "fullscreen topology alone does not identify this window as fullscreen"
                    );
                }
                if early == 4 {
                    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
                    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
                    assert!(
                        !has_window_in_layout(&mut reactor, space, screen, window),
                        "fullscreen must not leave an empty tile after workspace activation: {mode:?}"
                    );
                    crate::sys::window_server::set_window_spaces_override(wsid, None);
                }
            }
            window_server_appeared(&mut reactor, wsid, fullscreen, SpaceEventKind::Fullscreen);
            window_server_appeared(&mut reactor, wsid, space, SpaceEventKind::User);
            if early == 5 {
                // Exit is visible to the live query before the Space inventory catches up.
                reactor.space_state.fullscreen_spaces.clear();
                crate::sys::window_server::set_window_spaces_override(
                    wsid,
                    Some(vec![space.get()]),
                );
                reactor
                    .reconcile_test_membership(space, &[WindowId::new(1, 1), WindowId::new(1, 3)]);
                window_server_appeared(&mut reactor, wsid, space, SpaceEventKind::User);
                let windows = (1..=3)
                    .map(|idx| {
                        let wid = WindowId::new(1, idx);
                        (wid, reactor.windows.window(wid).unwrap().info.clone())
                    })
                    .collect();
                reactor.discover_test_windows(1, windows, vec![]);
                crate::sys::window_server::set_window_spaces_override(wsid, None);
            }
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(
                test_layout(&mut reactor, space, screen),
                original,
                "{mode:?}, order={early}"
            );
            // Workspace switches and hiding during a stale snapshot can change focus.
            // The geometry assertions still require the exact original arrangement.
            if early < 4 {
                assert_eq!(
                    reactor.layout_manager.layout_engine.serialize_to_string(&reactor.windows),
                    topology
                );
            }
            for (wid, frame) in native_frames {
                assert!(
                    apps.windows[&wid].frame.same_as(frame),
                    "native frame {mode:?} {wid:?}"
                );
            }
            // AX replacement must rekey the retained middle node in place.
            let replacement = WindowId::new(1, 99);
            let info = reactor.windows.window(window).unwrap().info.clone();
            reactor.discover_test_windows(1, vec![(replacement, info)], vec![
                WindowId::new(1, 1),
                WindowId::new(1, 3),
            ]);
            let rekeyed: Vec<_> = original
                .iter()
                .map(|&(wid, frame)| (if wid == window { replacement } else { wid }, frame))
                .collect();
            assert_eq!(test_layout(&mut reactor, space, screen), rekeyed);
            reactor.handle_event(Event::WindowClosed(wsid));
            assert!(!reactor.windows.contains_window(replacement));
            assert!(!has_window_in_layout(&mut reactor, space, screen, window));
        }
    }
}

#[test]
fn presentation_inventory_tracks_visibility_without_forgetting_layout() {
    // Application hiding uses the same AX suspension events as minimization.
    for native in [false, true] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::new(0., 0.), CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        let wid = WindowId::new(1, 1);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
        let wsid = reactor.test_window_server_id(wid);
        let assignment = reactor.windows.workspace_for_window(wid);
        let positions = reactor
            .query_windows(Some(space))
            .iter()
            .map(|w| (w.id, w.layout_position))
            .collect::<Vec<_>>();
        assert!(reactor.query_window_info(wid).is_some());
        reactor.config.settings.ui.mission_control.enabled = true;
        let (wm_tx, mut wm_rx) = actor::channel();
        reactor.channels.wm_sender = Some(wm_tx);
        for duplicate in [false, true] {
            if native {
                reactor.handle_event(Event::WindowServerHidden(wsid));
                if !duplicate {
                    assert!(!reactor.windows.is_temporarily_unavailable(wid));
                }
            }
            reactor.handle_event(Event::WindowMinimized(wid));
            assert_eq!(
                std::iter::from_fn(|| wm_rx.try_recv().ok())
                    .filter(|(_, e)| matches!(e, WmEvent::OverviewChanged))
                    .count(),
                usize::from(!duplicate),
            );
            assert!(reactor.query_window_info(wid).is_none());
            assert!(
                reactor
                    .query_workspaces(Some(space))
                    .iter()
                    .all(|ws| ws.windows.iter().all(|w| w.id != wid))
            );
            assert_eq!(reactor.windows.workspace_for_window(wid), assignment);
        }
        if native {
            reactor.handle_event(Event::WindowServerUnhidden(wsid));
            assert!(reactor.windows.is_temporarily_unavailable(wid));
        }
        reactor.handle_event(Event::WindowDeminiaturized(wid));
        apps.simulate_until_quiet(&mut reactor);
        assert!(reactor.query_window_info(wid).is_some());
        assert_eq!(reactor.windows.workspace_for_window(wid), assignment);
        assert_eq!(
            reactor
                .query_windows(Some(space))
                .iter()
                .map(|w| (w.id, w.layout_position))
                .collect::<Vec<_>>(),
            positions
        );
        reactor.handle_event(Event::WindowDestroyed(wid));
        assert!(reactor.query_window_info(wid).is_none());
        assert!(!reactor.windows.contains_window(wid));
    }
}

/// Upstream #647 keeps an away window's tile so it returns to the same slot. In
/// master-stack that kept tile also kept the master quota: the master area
/// projected empty and the stack filled the whole screen as full-width rows.
#[test]
fn master_stack_master_area_survives_its_window_going_away() {
    // An app hide reaches the reactor as WindowMinimized for each window (app.rs).
    #[derive(Clone, Copy, Debug)]
    enum Away {
        Minimized,
        AxInvalidated,
    }
    for away in [Away::Minimized, Away::AxInvalidated] {
        let (mut apps, mut reactor) = test_context();
        let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
        let space = SpaceId::new(1);
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode: LayoutMode::MasterStack,
        });
        apps.make_app_and_settle(&mut reactor, 1, make_windows(3));
        // The newest window takes the master slot.
        apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
        let master = WindowId::new(2, 1);
        let original = test_layout(&mut reactor, space, screen);
        let master_frame = original.iter().find(|(wid, _)| *wid == master).unwrap().1;
        assert_eq!(
            master_frame.origin.x, 0.0,
            "{away:?}: fixture puts pid 2 in master"
        );
        assert!(master_frame.size.width < screen.size.width);

        let mut info = reactor.windows.window(master).unwrap().info.clone();
        reactor.handle_event(match away {
            Away::Minimized => Event::WindowMinimized(master),
            Away::AxInvalidated => {
                Event::WindowInvalidated(master, super::WindowInvalidationSource::InvalidUiElement)
            }
        });
        let layout = test_layout(&mut reactor, space, screen);
        assert!(layout.iter().all(|(wid, _)| *wid != master), "{away:?}");
        assert_eq!(layout.len(), 3, "{away:?}");
        let in_master: Vec<_> =
            layout.iter().filter(|(_, frame)| frame.same_as(master_frame)).collect();
        assert_eq!(
            in_master.len(),
            1,
            "{away:?}: a stack window must take the empty master area, got {layout:?}"
        );
        assert!(
            layout.iter().all(|(_, frame)| frame.size.width < screen.size.width),
            "{away:?}: the stack must not fill the screen, got {layout:?}"
        );

        if let Away::Minimized = away {
            reactor.handle_event(Event::WindowDeminiaturized(master));
            info.is_minimized = false;
        }
        reactor.discover_test_windows(2, vec![(master, info)], vec![master]);
        assert_eq!(
            test_layout(&mut reactor, space, screen),
            original,
            "{away:?}: the returning window gets its master slot back"
        );
    }
}

#[test]
fn is_resizable_percentage_size_ffm_and_dialog_guard_behave_together() {
    let settings: crate::common::config::VirtualWorkspaceSettings = toml::from_str(
        r#"
        default_workspace_count = 2
        app_rules = [
            { is_resizable = false, manage = true, floating = true, position = { x = 0.5, y = 0.5 }, size = { w = "50%", h = 0.4 }, disable_focus_follows_mouse = true },
            { app_id = "com.testapp1", workspace = 1 },
        ]
    "#,
    )
    .unwrap();
    let (mut apps, mut reactor) = (Apps::new(), test_reactor_with_workspace_settings(&settings));
    reactor.config.settings.focus_follows_mouse = true;
    reactor.config.virtual_workspaces = settings;
    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    let last_ffm = |rx: &mut crate::actor::Receiver<crate::actor::input::Request>| {
        std::iter::from_fn(|| rx.try_recv().ok())
            .filter_map(|(_, req)| match req {
                crate::actor::input::Request::SetFocusFollowsMouseEnabled(v) => Some(v),
                _ => None,
            })
            .last()
    };

    // Generic is_resizable manage=true must not admit AXDialog or break transient FFM blocking.
    let mut dialog = make_window(1);
    dialog.ax_role = Some("AXWindow".into());
    dialog.ax_subrole = Some("AXDialog".into());
    dialog.is_standard = false;
    dialog.is_resizable = false;
    let dialog_wid = WindowId::new(2, 1);
    make_active_app(&mut apps, &mut reactor, 2, vec![dialog], Some(dialog_wid));
    assert!(!reactor.windows.is_admitted(dialog_wid));
    assert!(reactor.transient_blocks_mouse_focus());

    // Standard non-resizable window composes with app_id workspace, floats/places, and pauses FFM.
    let mut fixed = make_window(1);
    fixed.is_resizable = false;
    let (fixed_wid, resizable_wid) = (WindowId::new(1, 1), WindowId::new(1, 2));
    make_active_app(
        &mut apps,
        &mut reactor,
        1,
        vec![fixed, make_window(2)],
        Some(fixed_wid),
    );
    let target_ws = reactor.test_workspace(space, 1);
    assert_eq!(
        reactor.test_workspace_for_window(space, fixed_wid),
        Some(target_ws)
    );
    assert_eq!(
        reactor.test_workspace_for_window(space, resizable_wid),
        Some(target_ws)
    );
    assert!(reactor.layout_manager.layout_engine.is_window_floating(fixed_wid));
    assert!(!reactor.layout_manager.layout_engine.is_window_floating(resizable_wid));
    let frame = reactor.windows.window(fixed_wid).unwrap().frame_monotonic;
    assert_eq!(
        (frame.origin, frame.size),
        (CGPoint::new(250., 300.), CGSize::new(500., 400.))
    );
    assert_eq!(last_ffm(&mut input_rx), Some(false));
    assert!(reactor.blocks_mouse_focus());

    reactor.handle_event(Event::WindowServerFocusChanged(resizable_wid, space, None));
    assert!(!reactor.blocks_mouse_focus());
    assert_eq!(last_ffm(&mut input_rx), Some(true));
}

fn empty_display_focus_fixture(mouse_follows_focus: bool) -> (Reactor, SpaceId, SpaceId, WindowId) {
    let (mut reactor, left, right) = display_focus_context();
    reactor.config.settings.mouse_follows_focus = mouse_follows_focus;
    reactor.add_test_app(1);
    reactor.handle_event(Event::ApplicationGloballyActivated(1));
    let window = WindowId::new(1, 1);
    let frame = CGRect::new(CGPoint::new(100., 100.), CGSize::new(400., 300.));
    reactor.add_test_window(window, WindowServerId::new(101), Some(left), frame);
    let workspace = reactor.test_workspace(left, 0);
    assert!(reactor.assign_test_window_to_workspace(left, window, workspace));
    reactor.handle_test_layout_event(LayoutEvent::WindowAdded(left, window));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(left, window));
    (reactor, left, right, window)
}

#[test]
fn move_focus_toward_empty_display_activates_it_and_respects_mouse_follows_focus() {
    let _guard = DesktopFocusTestGuard::new(true);
    for mouse_follows_focus in [false, true] {
        let (mut reactor, _left, right, _window) = empty_display_focus_fixture(mouse_follows_focus);
        let (input_tx, mut input_rx) = actor::channel();
        reactor.channels.input_tx = Some(input_tx);

        reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));

        assert_eq!(reactor.raw_command_space(), Some(right));
        assert_eq!(reactor.space_state.menu_bar_space, Some(right));
        assert_eq!(reactor.layout_manager.layout_engine.focused_window(), None);
        let warps: Vec<CGPoint> = std::iter::from_fn(|| input_rx.try_recv().ok())
            .filter_map(|(_, req)| match req {
                input::Request::Warp(point, _) => Some(point),
                _ => None,
            })
            .collect();
        let expected: Vec<_> =
            mouse_follows_focus.then_some(CGPoint::new(1500., 500.)).into_iter().collect();
        assert_eq!(warps, expected, "mouse_follows_focus={mouse_follows_focus}");
    }
}

#[test]
fn empty_display_round_trip_clears_and_restores_focus_when_desktop_focus_fails() {
    let _guard = DesktopFocusTestGuard::new(false);
    for use_focus_display in [false, true] {
        let (mut reactor, left, right, window) = empty_display_focus_fixture(false);

        for _ in 0..2 {
            if use_focus_display {
                reactor.handle_event(focus_display_command(DisplaySelector::Direction(
                    Direction::Right,
                )));
            } else {
                reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
            }
            assert_eq!(reactor.raw_command_space(), Some(right));
            assert_eq!(reactor.layout_manager.layout_engine.focused_window(), None);

            reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Left));
            assert_eq!(reactor.raw_command_space(), Some(left));
            assert_eq!(
                reactor.layout_manager.layout_engine.focused_window(),
                Some(window)
            );
        }
    }
}

#[test]
fn parked_membership_requires_a_matching_external_move() {
    for add_third in [false, true] {
        let (mut apps, mut reactor) = test_context_with_workspace_count(2);
        let (home, other, third) = (SpaceId::new(1), SpaceId::new(2), SpaceId::new(3));
        let laptop = CGRect::new(CGPoint::new(-1728., 34.), CGSize::new(1728., 1083.));
        let monitor = CGRect::new(CGPoint::new(0., 31.), CGSize::new(1920., 1049.));
        let mut frames = vec![laptop, monitor];
        let mut spaces = vec![Some(home), Some(other)];
        if add_third {
            frames.push(CGRect::new(CGPoint::new(1920., 31.), monitor.size));
            spaces.push(Some(third));
        }
        reactor.handle_event(space_state_event(frames, spaces));
        let wid = WindowId::new(1, 1);
        let mut info = make_windows(1);
        info[0].frame = CGRect::new(CGPoint::new(-1500., 100.), CGSize::new(800., 600.));
        apps.make_app_and_settle(&mut reactor, 1, info);
        let wsid = reactor.test_window_server_id(wid);
        let original = reactor.windows.workspace_for_window(wid).unwrap();
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
        assert!(reactor.window_in_non_active_workspace(home, wid));
        let write = reactor.window_tx_store.get(&wsid).unwrap();
        let parked = write.target().unwrap();
        let clamped =
            CGRect::new(CGPoint::new(parked.origin.x, parked.origin.y - 41.), parked.size);
        reactor.handle_event(Event::WindowFrameChanged(
            wid,
            clamped,
            Some(write.txid),
            Requested(true),
            Some(MouseState::Up),
        ));
        let report = |reactor: &mut Reactor, space: SpaceId| {
            let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
            snapshot.membership_complete = true;
            snapshot.active_window_spaces.insert(wsid, space);
            window_server::set_window_spaces_override(wsid, Some(vec![space.get()]));
            reactor.handle_event(Event::SpaceStateChanged(snapshot));
            window_server::set_window_spaces_override(wsid, None);
        };
        report(&mut reactor, other);
        assert_eq!(reactor.windows.workspace_for_window(wid), Some(original));
        assert_eq!(reactor.windows.window_server_space(wsid), Some(home));

        let moved = CGRect::new(CGPoint::new(100., 100.), CGSize::new(800., 600.));
        let move_elsewhere = |reactor: &mut Reactor| {
            reactor.handle_event(Event::WindowFrameChanged(
                wid,
                moved,
                None,
                Requested(false),
                Some(MouseState::Up),
            ));
            reactor.arrange_test(true, Some(home));
            assert_ne!(reactor.windows.window(wid).unwrap().frame_monotonic, moved);
        };
        move_elsewhere(&mut reactor);
        report(&mut reactor, if add_third { third } else { home });
        assert_eq!(reactor.windows.workspace_for_window(wid), Some(original));
        report(&mut reactor, other);
        assert_eq!(reactor.windows.workspace_for_window(wid), Some(original));

        move_elsewhere(&mut reactor);
        report(&mut reactor, other);
        assert_eq!(reactor.assigned_space_for_window_id(wid), Some(other));
        assert_eq!(
            reactor.windows.workspace_for_window(wid),
            reactor.layout_manager.layout_engine.workspaces().active_workspace(other)
        );
    }
}

#[test]
fn shared_workspace_switch_does_not_undo_a_confirmed_cross_display_move() {
    let mut settings = shared_settings();
    settings.default_workspace_count = 10;
    settings.workspace_rules = (0..10)
        .map(|i| crate::common::config::WorkspaceLayoutRule {
            workspace: WorkspaceSelector::Index(i),
            layout: None,
            display: Some(vec![format!("test-display-{}", usize::from(i >= 3))]),
        })
        .collect();
    let (mut apps, mut reactor, laptop, external) = two_displays(settings);
    let window = WindowId::new(1, 1);
    let wsid = reactor.test_window_server_id(window);
    let catalog: Vec<_> = reactor.layout_manager.layout_engine.workspaces().catalog().collect();
    let report = |reactor: &mut Reactor, space: SpaceId| {
        let mut snapshot = forwarded_space_state(reactor.space_state.screens.clone());
        snapshot.membership_complete = true;
        snapshot.active_window_spaces.insert(wsid, space);
        window_server::set_window_spaces_override(wsid, Some(vec![space.get()]));
        reactor.handle_event(Event::SpaceStateChanged(snapshot));
        window_server::set_window_spaces_override(wsid, None);
    };
    for (index, space) in [(3, external), (0, laptop)] {
        reactor.handle_test_layout_command(LayoutCommand::MoveWindowToWorkspace {
            workspace: WorkspaceSelector::Index(index),
            follow: true,
            window_id: Some(1),
        });
        report(&mut reactor, space);
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(
            reactor.windows.workspace_for_window(window),
            Some(catalog[index])
        );
        assert!(reactor.windows.record(window).unwrap().pending_transfer().is_none());
    }
    for index in [3, 1] {
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(index));
        apps.simulate_until_quiet(&mut reactor);
    }
    assert!(reactor.window_in_non_active_workspace(laptop, window));
    report(&mut reactor, external);
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.windows.workspace_for_window(window), Some(catalog[0]));
    assert_eq!(reactor.assigned_space_for_window_id(window), Some(laptop));
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    assert!(shared_left().contains(apps.windows[&window].frame.mid()));
}

#[test]
fn new_window_of_running_app_follows_pointer_to_empty_display_even_if_discovered_first() {
    let _guard = DesktopFocusTestGuard::new(true);
    for (inventory_first, early_focus) in [(false, false), (true, false), (true, true)] {
        let mut settings = shared_settings();
        settings.auto_assign_windows = false;
        let (_apps, mut reactor, source, target) = two_displays(settings);
        let (original, incoming) = (WindowId::new(1, 1), WindowId::new(1, 2));
        let wsid = WindowServerId::new(10_002);
        let destination =
            reactor.layout_manager.layout_engine.workspaces().active_workspace(target);
        assert!(destination.is_some());
        reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
        assert_eq!(reactor.raw_command_space(), Some(target));
        let info = make_window_info(shared_left(), Some(wsid), "New Window", None);
        window_server::set_cursor_location_override(Some(shared_right().mid()));
        window_server::set_window_spaces_override(wsid, Some(vec![source.get()]));
        reactor.mark_test_window_visible_in_space(wsid, source);
        if early_focus {
            reactor.handle_event(Event::ApplicationGloballyDeactivated(1));
            reactor.handle_event(Event::WindowServerFocusChanged(incoming, source, None));
        }
        if inventory_first {
            reactor
                .discover_test_windows(1, vec![(incoming, info.clone())], vec![original, incoming]);
        }
        let discovered = reactor.windows.workspace_for_window(incoming);
        let discovered_focus = reactor.layout_manager.layout_engine.focused_window();
        reactor.handle_event(Event::WindowCreated(incoming, info, None, None));
        window_server::set_window_spaces_override(wsid, None);
        window_server::set_cursor_location_override(None);
        if inventory_first {
            assert_eq!(discovered, destination);
            if early_focus {
                assert_eq!(discovered_focus, Some(incoming));
            }
        }
        assert_eq!(reactor.assigned_space_for_window_id(original), Some(source));
        assert_eq!(reactor.windows.workspace_for_window(incoming), destination);
    }
}

#[test]
fn discovery_preserves_background_windows_and_explicit_workspace_rules() {
    let _guard = DesktopFocusTestGuard::new(true);
    for pinned in [false, true] {
        let mut settings = shared_settings();
        if pinned {
            settings.app_rules = vec![crate::common::config::AppWorkspaceRule {
                app_id: Some("com.testapp1".into()),
                workspace: Some(WorkspaceSelector::Index(0)),
                ..Default::default()
            }];
        }
        let (_apps, mut reactor, source, target) = two_displays(settings);
        reactor.handle_test_layout_command(LayoutCommand::MoveFocus(Direction::Right));
        assert_eq!(reactor.raw_command_space(), Some(target));
        if !pinned {
            reactor.handle_event(Event::ApplicationGloballyDeactivated(1));
        }
        let window = WindowId::new(1, 2);
        let wsid = WindowServerId::new(10_002);
        let info = make_window_info(shared_left(), Some(wsid), "New Window", None);
        window_server::set_cursor_location_override(Some(shared_right().mid()));
        window_server::set_window_spaces_override(wsid, Some(vec![source.get()]));
        reactor.mark_test_window_visible_in_space(wsid, source);
        reactor.discover_test_windows(1, vec![(window, info)], vec![WindowId::new(1, 1), window]);
        window_server::set_window_spaces_override(wsid, None);
        window_server::set_cursor_location_override(None);
        assert_eq!(
            reactor.assigned_space_for_window_id(window),
            Some(source),
            "pinned={pinned}"
        );
    }
}

#[test]
fn appearance_without_window_server_info_does_not_block_later_discovery() {
    let (mut apps, mut reactor, space, main, info) = pending_activation_context();
    apps.requests();

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_native_appearance(
            changes,
            info.id,
            space,
            SpaceEventKind::User,
            topology_workflow::WindowServerAppearedObservations {
                resolved_space: Some(space),
                last_known_user_space: Some(space),
                window_server_info: None,
                tiny_eligible: false,
            },
        )
    });
    assert!(!reactor.windows.is_window_server_observed(info.id));

    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_native_appearance(
            changes,
            info.id,
            space,
            SpaceEventKind::User,
            topology_workflow::WindowServerAppearedObservations {
                resolved_space: Some(space),
                last_known_user_space: Some(space),
                window_server_info: Some(info),
                tiny_eligible: false,
            },
        )
    });
    assert!(reactor.windows.is_window_server_observed(info.id));
    assert!(reactor.windows.has_pending_window_for_pid(main.pid));
    assert!(
        apps.requests()
            .into_iter()
            .any(|req| matches!(req, Request::RefreshWindowInventory(_)))
    );
}

#[test]
fn application_launched_requests_inventory_for_pre_observed_native_window() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    let frame = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 1000.));
    reactor.handle_event(space_state_event(vec![frame], vec![Some(space)]));

    let info = WindowServerInfo {
        id: WindowServerId::new(77102),
        pid: 9,
        layer: 0,
        frame: CGRect::new(CGPoint::new(10., 10.), CGSize::new(800., 600.)),
        min_frame: CGSize::ZERO,
        max_frame: CGSize::ZERO,
        attributes: Default::default(),
    };
    reactor.commit_test(|reactor, changes| {
        reactor.reconcile_native_appearance(
            changes,
            info.id,
            space,
            SpaceEventKind::User,
            topology_workflow::WindowServerAppearedObservations {
                resolved_space: Some(space),
                last_known_user_space: Some(space),
                window_server_info: Some(info),
                tiny_eligible: false,
            },
        )
    });
    assert!(reactor.windows.has_pending_window_for_pid(9));

    reactor.handle_events(apps.make_app(9, make_windows(0)));
    assert!(
        apps.requests()
            .into_iter()
            .any(|req| matches!(req, Request::RefreshWindowInventory(_)))
    );
}

#[test]
fn bsp_focusing_parked_joined_window_restores_tile_and_warps_mouse() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let space = SpaceId::new(1);
    let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1000., 800.));
    let right_tile = CGRect::new(CGPoint::new(500., 0.), CGSize::new(500., 800.));

    reactor.config.settings.animate = false;
    reactor.config.settings.mouse_follows_focus = true;
    apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(3));
    set_layout_mode(&mut reactor, LayoutMode::Bsp);
    apps.simulate_until_quiet(&mut reactor);

    let mut windows = [
        WindowId::new(1, 1),
        WindowId::new(1, 2),
        WindowId::new(1, 3),
    ];
    windows.sort_by(|a, b| {
        let (fa, fb) = (apps.windows[a].frame, apps.windows[b].frame);
        fa.origin
            .x
            .total_cmp(&fb.origin.x)
            .then_with(|| fa.origin.y.total_cmp(&fb.origin.y))
    });
    let [left, top, bottom] = windows;

    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, bottom));
    reactor.handle_test_layout_command(LayoutCommand::JoinWindow(Direction::Up));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(apps.windows[&bottom].frame, right_tile);

    // Switch away and back so the inactive stack member stays parked offscreen.
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(apps.windows[&bottom].frame, right_tile);
    assert!(apps.windows[&top].frame.intersection(&screen).size.width <= 1.);

    // Focusing between already-active BSP leaves should not trigger a layout pass.
    let before = reactor.layout_calculations.len();
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, left));
    reactor.handle_test_layout_event(LayoutEvent::WindowFocused(space, bottom));
    assert_eq!(reactor.layout_calculations.len(), before);

    // Direct window focus must promote and unpark the hidden joined member.
    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
        window_id: top.into(),
        window_server_id: None,
    })));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(top));
    assert_eq!(
        reactor.layout_manager.layout_engine.selected_window(space),
        Some(top)
    );
    assert_eq!(apps.windows[&top].frame, right_tile);

    // Switch away and back so `bottom` is parked, then cycle to it and verify mouse warp.
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    assert!(apps.windows[&bottom].frame.intersection(&screen).size.width <= 1.);

    let (input_tx, mut input_rx) = actor::channel();
    reactor.channels.input_tx = Some(input_tx);
    for _ in 0..3 {
        if reactor.layout_manager.layout_engine.focused_window() == Some(bottom) {
            break;
        }
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::CycleWorkspaceWindows { backwards: false },
        )));
        apps.simulate_until_quiet(&mut reactor);
    }
    assert_eq!(
        reactor.layout_manager.layout_engine.focused_window(),
        Some(bottom)
    );
    assert_eq!(
        reactor.layout_manager.layout_engine.selected_window(space),
        Some(bottom)
    );
    assert_eq!(apps.windows[&bottom].frame, right_tile);

    let mut warps = Vec::new();
    while let Ok((_, request)) = input_rx.try_recv() {
        if let crate::actor::input::Request::Warp(point, _) = request {
            warps.push(point);
        }
    }
    assert_eq!(warps.last(), Some(&right_tile.mid()));
}

#[test]
fn toggle_focus_floating_recovers_after_workspace_switch() {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let space = SpaceId::new(1);
    reactor.config.settings.layout.mode = LayoutMode::Scrolling;
    reactor.config.settings.layout.scrolling.animate = Some(false);
    reactor
        .layout_manager
        .layout_engine
        .set_layout_settings(&reactor.config.settings.layout);
    reactor.handle_event(space_state_event(
        vec![CGRect::new(CGPoint::ZERO, CGSize::new(1440., 900.))],
        vec![Some(space)],
    ));
    apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
    apps.make_app_and_settle(&mut reactor, 2, make_windows(1));
    let [t1, f1, f2] = [
        WindowId::new(1, 1),
        WindowId::new(1, 2),
        WindowId::new(2, 1),
    ];
    let ws2 = reactor.test_workspace(space, 1);
    assert!(reactor.assign_test_window_to_workspace(space, f2, ws2));
    reactor.handle_event(Event::WindowServerFocusChanged(f1, space, None));
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(1));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::WindowServerFocusChanged(f2, space, None));
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(0));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::WindowServerFocusChanged(t1, space, None));

    // Ignores stale last_floating_focus from ws2 and toggles between f1 and t1.
    for expected in [f1, t1] {
        reactor.handle_test_layout_command(LayoutCommand::ToggleFocusFloating);
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(reactor.main_window(), Some(expected));
    }

    // No-ops cleanly without corrupting focus when ws1 has no available floating windows.
    reactor.handle_event(Event::WindowMinimized(f1));
    let _ = apps.requests();
    reactor.handle_test_layout_command(LayoutCommand::ToggleFocusFloating);
    assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(t1));
    assert!(apps.requests().is_empty());
}
