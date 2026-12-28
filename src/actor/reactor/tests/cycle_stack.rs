use test_log::test;

use super::*;
use crate::layout_engine::{WindowDropAction, WindowDropRequest};

fn cycle_stack(backwards: bool) -> Event {
    Event::Command(Command::Reactor(ReactorCommand::CycleStackWindows { backwards }))
}

fn bsp_stack_fixture(direction: Direction) -> (Apps, Reactor, SpaceId, [WindowId; 4]) {
    let (mut apps, mut reactor) = test_context_with_workspace_count(2);
    let space = SpaceId::new(1);
    let screen = shared_left();
    reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
    set_layout_mode(&mut reactor, LayoutMode::Bsp);
    let windows = [
        WindowId::new(81, 10),
        WindowId::new(32, 20),
        WindowId::new(11, 30),
        WindowId::new(99, 15),
    ];
    for window in windows {
        apps.make_app_and_settle(&mut reactor, window.pid, Vec::new());
        let id = WindowServerId::new(window.idx.get());
        let info = make_window_info(screen, Some(id), "Test", None);
        reactor.handle_event(Event::WindowCreated(window, info, None, None));
        apps.simulate_until_quiet(&mut reactor);
    }
    let [a, b, c, d] = windows;
    for (source, action) in [
        (b, WindowDropAction::Stack),
        (c, WindowDropAction::Stack),
        (d, WindowDropAction::Insert(direction)),
    ] {
        assert!(
            reactor.layout_manager.layout_engine.apply_window_drop(WindowDropRequest {
                space,
                source,
                target: a,
                action,
            })
        );
    }
    reactor.arrange_test(false, Some(space));
    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
        window_id: a.into(),
        window_server_id: None,
    })));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.main_window(), Some(a));
    (apps, reactor, space, windows)
}

#[test]
fn cycle_stack_wraps_and_reveals_only_the_joined_tile_after_workspace_return() {
    use crate::actor::wm_controller::WmCommand;

    let config = Config::parse(
        r#"
        [settings]
        [keys]
        "Alt + Quote" = { cycle_stack_windows = {} }
    "#,
    )
    .unwrap();
    let hotkey = "Alt + Quote".parse::<crate::sys::hotkey::Hotkey>().unwrap();
    let (_, WmCommand::ReactorCommand(next)) =
        config.keys.iter().find(|(k, _)| *k == hotkey).unwrap()
    else {
        panic!("expected reactor command");
    };
    let prev = Command::Reactor(ReactorCommand::CycleStackWindows { backwards: true });
    for direction in [Direction::Right, Direction::Down] {
        let (mut apps, mut reactor, space, [a, b, c, d]) = bsp_stack_fixture(direction);
        let tile = apps.windows[&a].frame;
        let neighbor = apps.windows[&d].frame;
        assert!(shared_left().contains(tile.mid()));
        assert!(!neighbor.contains(tile.mid()));
        for switch_away in [false, true] {
            if switch_away {
                for index in [1, 0] {
                    reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(index));
                    apps.simulate_until_quiet(&mut reactor);
                }
                for parked in [b, c] {
                    assert!(
                        apps.windows[&parked].frame.intersection(&shared_left()).size.width <= 1.
                    );
                }
            }
            for (command, order) in [(next, [b, c, a]), (&prev, [c, b, a])] {
                for target in order {
                    reactor.handle_event(Event::Command(command.clone()));
                    apps.simulate_until_quiet(&mut reactor);
                    assert_eq!(reactor.main_window(), Some(target));
                    assert_eq!(
                        reactor.layout_manager.layout_engine.focused_window(),
                        Some(target)
                    );
                    assert_eq!(
                        reactor.layout_manager.layout_engine.selected_window(space),
                        Some(target)
                    );
                    assert_eq!(apps.windows[&target].frame, tile);
                    assert_eq!(apps.windows[&d].frame, neighbor);
                }
            }
        }
        // Workspace cycling still reaches the adjacent tile (last app in name order).
        reactor.handle_event(Event::Command(Command::Reactor(
            ReactorCommand::CycleWorkspaceWindows { backwards: false },
        )));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(reactor.main_window(), Some(d));
        reactor.handle_event(cycle_stack(false));
        assert!(apps.requests().is_empty());
    }
}

#[test]
fn cycle_stack_uses_latest_focus_and_revokes_a_closing_target() {
    let (mut apps, mut reactor, space, [a, b, c, _]) = bsp_stack_fixture(Direction::Right);
    for target in [b, c, a, b] {
        reactor.handle_event(cycle_stack(false));
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(target)
        );
    }
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.main_window(), Some(b));
    reactor.handle_event(cycle_stack(false));
    let authority = apps
        .requests()
        .into_iter()
        .find_map(|request| match request {
            Request::Focus(id, authority, _) if id == c => Some(authority),
            _ => None,
        })
        .unwrap();
    assert!(authority.is_current());
    reactor.handle_event(Event::WindowDestroyed(c));
    assert!(!authority.is_current());
}

#[test]
fn cycle_stack_keeps_separate_stacks_local_and_breaks_index_ties_by_pid() {
    let (mut apps, mut reactor) = test_context();
    let space = SpaceId::new(1);
    reactor.handle_event(space_state_event(vec![shared_left()], vec![Some(space)]));
    set_layout_mode(&mut reactor, LayoutMode::Bsp);
    for pid in 1..=5 {
        apps.make_app_and_settle(&mut reactor, pid, make_windows(1));
    }
    let [a, b, c, d, e] = [1, 2, 3, 4, 5].map(|pid| WindowId::new(pid, 1));
    for (source, target) in [(e, a), (c, a), (b, d)] {
        assert!(
            reactor.layout_manager.layout_engine.apply_window_drop(WindowDropRequest {
                space,
                source,
                target,
                action: WindowDropAction::Stack,
            })
        );
    }
    reactor.arrange_test(false, Some(space));
    for (start, order) in [(a, [c, e]), (d, [b, d])] {
        reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
            window_id: start.into(),
            window_server_id: None,
        })));
        apps.simulate_until_quiet(&mut reactor);
        for target in order {
            reactor.handle_event(cycle_stack(false));
            apps.simulate_until_quiet(&mut reactor);
            assert_eq!(reactor.main_window(), Some(target));
        }
    }
}

#[test]
fn cycle_stack_rejects_ambiguous_context_drag_and_stale_members() {
    let (mut apps, mut reactor, space, [a, b, c, _]) = bsp_stack_fixture(Direction::Right);
    let mut ignored = |reactor: &mut Reactor| {
        reactor.handle_event(cycle_stack(false));
        assert!(apps.requests().is_empty());
        assert_eq!(reactor.layout_manager.layout_engine.focused_window(), Some(a));
    };
    reactor.space_state.command_space = None;
    ignored(&mut reactor);
    reactor.space_state.command_space = Some(space);

    reactor.space_state.authoritative = false;
    ignored(&mut reactor);
    reactor.space_state.authoritative = true;
    reactor.mission_control_state = MissionControlState::Active;
    ignored(&mut reactor);
    reactor.mission_control_state = MissionControlState::Inactive;

    let other = reactor.test_workspace(space, 1);
    let original = reactor.windows.assign_window_to_workspace(c, other).unwrap();
    ignored(&mut reactor);
    reactor.windows.assign_window_to_workspace(c, original);

    let frame = reactor.windows.window(a).unwrap().frame_monotonic;
    reactor.drag_manager.actor.begin_native(
        crate::actor::drag::DragSource {
            window: a,
            origin_frame: frame,
            last_frame: frame,
            origin_space: Some(space),
            current_space: Some(space),
            tiled: true,
        },
        Default::default(),
    );
    ignored(&mut reactor);
    reactor.drag_manager.reset();

    // Refuse a stale leaf even when the next target itself is valid.
    assert!(reactor.windows.invalidate_ax_identity(c));
    ignored(&mut reactor);
    assert!(reactor.windows.validate_ax_identity(c));
    let server = reactor.test_window_server_id(b);
    reactor.windows.set_window_server_space(server, Some(SpaceId::new(2)));
    ignored(&mut reactor);
    reactor.windows.set_window_server_space(server, Some(space));
    reactor.windows.mark_window_hidden(server);
    reactor.handle_event(cycle_stack(false));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.main_window(), Some(b));
    assert_eq!(apps.windows[&b].frame, frame);
}

#[test]
fn cycle_stack_ignores_floating_focus_and_other_layouts() {
    let (mut apps, mut reactor, _, [a, ..]) = bsp_stack_fixture(Direction::Right);
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    apps.simulate_until_quiet(&mut reactor);
    assert!(reactor.layout_manager.layout_engine.is_window_floating(a));
    reactor.handle_event(cycle_stack(true));
    assert!(apps.requests().is_empty());
    reactor.handle_test_layout_command(LayoutCommand::ToggleWindowFloating);
    for mode in [
        LayoutMode::Stack,
        LayoutMode::MasterStack,
        LayoutMode::Scrolling,
        LayoutMode::Traditional,
        LayoutMode::Floating,
    ] {
        set_layout_mode(&mut reactor, mode);
        apps.simulate_until_quiet(&mut reactor);
        reactor.handle_event(cycle_stack(false));
        assert!(apps.requests().is_empty(), "{mode:?}");
    }
}

#[test]
fn cycle_stack_skips_a_minimized_sibling_in_both_directions() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = bsp_stack_fixture(Direction::Right);
    let tile = apps.windows[&a].frame;
    let neighbor = apps.windows[&d].frame;
    reactor.handle_event(Event::WindowMinimized(b));
    apps.simulate_until_quiet(&mut reactor);

    // A and C form a two-member cycle while B is minimized.
    for (backwards, target) in [(false, c), (false, a), (true, c), (true, a)] {
        reactor.handle_event(cycle_stack(backwards));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(reactor.main_window(), Some(target));
        assert_eq!(
            reactor.layout_manager.layout_engine.selected_window(space),
            Some(target)
        );
        assert_eq!(apps.windows[&target].frame, tile);
        assert!(reactor.windows.window(b).unwrap().info.is_minimized);
        assert_eq!(apps.windows[&d].frame, neighbor);
    }

    // A minimized sibling must still have a valid identity and retained ownership.
    assert!(reactor.windows.invalidate_ax_identity(b));
    reactor.handle_event(cycle_stack(true));
    assert!(apps.requests().is_empty());
    assert_eq!(reactor.main_window(), Some(a));

    assert!(reactor.windows.validate_ax_identity(b));
    reactor.windows.suspend_window_to_native_fullscreen(
        b,
        Some(reactor.test_window_server_id(b)),
        Some(space),
        SpaceId::new(2),
        NativeFullscreenTransition::Suspended,
    );
    reactor.handle_event(cycle_stack(true));
    assert!(apps.requests().is_empty());
    assert_eq!(reactor.main_window(), Some(a));
}

#[test]
fn cycle_stack_skips_consecutive_hidden_members_and_stops_at_one() {
    let (mut apps, mut reactor, space, [a, b, c, d]) = bsp_stack_fixture(Direction::Right);
    assert!(
        reactor.layout_manager.layout_engine.apply_window_drop(WindowDropRequest {
            space,
            source: d,
            target: a,
            action: WindowDropAction::Stack,
        })
    );
    reactor.arrange_test(false, Some(space));
    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
        window_id: a.into(),
        window_server_id: None,
    })));
    apps.simulate_until_quiet(&mut reactor);
    // Sorted order is A, D, B, C. The app actor sends WindowMinimized for
    // every member of a hidden app, even when it was already parked.
    for hidden in [d, b] {
        reactor.handle_event(Event::WindowMinimized(hidden));
    }
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.main_window(), Some(a));
    for (backwards, target) in [(false, c), (true, a), (false, c), (false, a)] {
        reactor.handle_event(cycle_stack(backwards));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(reactor.main_window(), Some(target));
    }
    reactor.handle_event(Event::WindowMinimized(c));
    apps.simulate_until_quiet(&mut reactor);
    for backwards in [false, true] {
        reactor.handle_event(cycle_stack(backwards));
        assert!(apps.requests().is_empty());
        assert_eq!(reactor.main_window(), Some(a));
    }
}

#[test]
fn cycle_stack_reaches_a_restored_member_in_its_original_slot() {
    let (mut apps, mut reactor, _, [a, b, ..]) = bsp_stack_fixture(Direction::Right);
    reactor.handle_event(Event::WindowMinimized(b));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::WindowDeminiaturized(b));
    apps.simulate_until_quiet(&mut reactor);
    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
        window_id: a.into(),
        window_server_id: None,
    })));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.main_window(), Some(a));
    reactor.handle_event(cycle_stack(false));
    apps.simulate_until_quiet(&mut reactor);
    assert_eq!(reactor.main_window(), Some(b));
}

#[test]
fn cycle_stack_after_workspace_return_leaves_same_app_on_other_display_alone() {
    let (mut apps, mut reactor, left, [a, b, c, d]) = bsp_stack_fixture(Direction::Right);
    let right = SpaceId::new(2);
    reactor.handle_event(space_state_event(vec![shared_left(), shared_right()], vec![
        Some(left),
        Some(right),
    ]));
    // Finish the display change's inventory refresh before creating another window.
    apps.simulate_until_quiet(&mut reactor);
    let other = WindowId::new(a.pid, 50);
    let frame = CGRect::new(CGPoint::new(1200., 100.), CGSize::new(600., 400.));
    let server = WindowServerId::new(50);
    reactor.mark_test_window_visible_in_space(server, right);
    let info = make_window_info(frame, Some(server), "Other", None);
    reactor.handle_event(Event::WindowCreated(other, info, None, None));
    apps.simulate_until_quiet(&mut reactor);
    let workspace = reactor.test_workspace(right, 0);
    assert_eq!(reactor.windows.workspace_for_window(other), Some(workspace));
    let other_frame = apps.windows[&other].frame;
    assert!(shared_right().contains(other_frame.mid()));

    reactor.handle_event(Event::Command(Command::Reactor(ReactorCommand::FocusWindow {
        window_id: a.into(),
        window_server_id: None,
    })));
    apps.simulate_until_quiet(&mut reactor);
    let tile = apps.windows[&a].frame;
    let neighbor = apps.windows[&d].frame;
    reactor.handle_event(Event::WindowMinimized(b));
    apps.simulate_until_quiet(&mut reactor);
    for index in [1, 0] {
        reactor.handle_test_layout_command(LayoutCommand::SwitchToWorkspace(index));
        apps.simulate_until_quiet(&mut reactor);
    }
    assert_eq!(reactor.main_window(), Some(a));
    assert!(apps.windows[&c].frame.intersection(&shared_left()).size.width <= 1.);
    for target in [c, a, c, a] {
        reactor.handle_event(cycle_stack(false));
        apps.simulate_until_quiet(&mut reactor);
        assert_eq!(reactor.main_window(), Some(target));
        assert_eq!(apps.windows[&target].frame, tile);
        assert!(reactor.windows.window(b).unwrap().info.is_minimized);
        assert_eq!(apps.windows[&d].frame, neighbor);
        assert_eq!(
            reactor.layout_manager.layout_engine.workspaces().active_workspace(right),
            Some(workspace)
        );
        assert_eq!(reactor.windows.workspace_for_window(other), Some(workspace));
        assert_eq!(apps.windows[&other].frame, other_frame);
    }
}

#[test]
fn cycle_stack_ignores_missing_focus() {
    let (mut apps, mut reactor, _, [a, ..]) = bsp_stack_fixture(Direction::Right);
    reactor.handle_event(Event::ApplicationGloballyDeactivated(a.pid));
    assert_eq!(reactor.main_window(), None);
    reactor.handle_event(cycle_stack(true));
    assert!(apps.requests().is_empty());
}
