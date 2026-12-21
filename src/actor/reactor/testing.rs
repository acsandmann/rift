use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use tracing::debug;

use super::{Changes, Event, Presentation, Reactor, Record, Requested, ScreenInfo, TransactionId};
use crate::actor;
use crate::actor::app::{AppThreadHandle, Quiet, Request, WindowId};
use crate::actor::spaces::ForwardedSpaceState;
use crate::common::collections::BTreeMap;
use crate::common::config::Config;
use crate::layout_engine::{LayoutCommand, LayoutEngine, LayoutEvent};
use crate::sys::app::{AppInfo, WindowInfo, pid_t};
use crate::sys::geometry::SameAs;
use crate::sys::screen::SpaceId;
use crate::sys::window_server::{WindowServerId, WindowServerInfo};

impl Reactor {
    pub fn new_for_test(layout: LayoutEngine) -> Reactor {
        // Simulated reactors must not query the live WindowServer session.
        crate::sys::event::TEST_MOUSE_STATE
            .with(|state| state.set(Some(crate::sys::event::MouseState::Up)));
        crate::sys::screen::TEST_SEPARATE_SPACES.with(|separate| separate.set(Some(true)));
        let mut config = Config::default();
        config.settings.default_disable = false;
        config.settings.animate = false;
        let record = Record::new_for_test(tempfile::NamedTempFile::new().unwrap());
        let (broadcast_tx, _) = actor::channel();
        Reactor::new(config, layout, record, broadcast_tx, None, false)
    }

    pub fn handle_events(&mut self, events: Vec<Event>) {
        for event in events {
            self.handle_event(event);
        }
    }

    pub fn test_workspace_ids(
        &mut self,
        space: crate::sys::screen::SpaceId,
    ) -> Vec<crate::model::virtual_workspace::VirtualWorkspaceId> {
        let workspaces = self.layout_manager.layout_engine.workspaces_mut();
        workspaces.ensure_space_initialized(space);
        workspaces.workspace_ids(space)
    }

    pub fn test_workspace(
        &mut self,
        space: crate::sys::screen::SpaceId,
        index: usize,
    ) -> crate::model::virtual_workspace::VirtualWorkspaceId {
        self.layout_manager
            .layout_engine
            .workspaces_mut()
            .workspace_id_at(space, Some(index))
            .expect("test workspace should exist")
    }

    pub fn test_workspace_for_window(
        &self,
        space: crate::sys::screen::SpaceId,
        wid: WindowId,
    ) -> Option<crate::model::virtual_workspace::VirtualWorkspaceId> {
        self.layout_manager.layout_engine.workspaces().workspace_for_window(
            &self.windows,
            space,
            wid,
        )
    }

    pub fn test_window_server_id(&self, wid: WindowId) -> WindowServerId {
        self.windows
            .window(wid)
            .and_then(|window| window.info.sys_id)
            .expect("test window should have a WindowServer identity")
    }

    pub fn test_active_workspace_windows(&self, space: SpaceId) -> Vec<WindowId> {
        self.layout_manager
            .layout_engine
            .workspaces()
            .windows_in_active_workspace(&self.windows, space)
    }

    pub fn test_workspace_windows(
        &self,
        space: SpaceId,
        workspace: crate::model::virtual_workspace::VirtualWorkspaceId,
    ) -> Vec<WindowId> {
        if self.layout_manager.layout_engine.workspaces()[workspace].space == space {
            self.windows.workspace_windows(workspace)
        } else {
            Vec::new()
        }
    }

    pub fn assign_test_window_to_workspace(
        &mut self,
        space: SpaceId,
        wid: WindowId,
        workspace: crate::model::virtual_workspace::VirtualWorkspaceId,
    ) -> bool {
        self.layout_manager.layout_engine.workspaces_mut().assign_window_to_workspace(
            &mut self.windows,
            space,
            wid,
            workspace,
        )
    }

    pub(super) fn assign_test_window_to_active_workspace(&mut self, space: SpaceId, wid: WindowId) {
        let workspace =
            self.layout_manager.layout_engine.workspaces().active_workspace(space).unwrap();
        assert!(self.assign_test_window_to_workspace(space, wid, workspace));
    }

    pub fn set_test_active_workspace(
        &mut self,
        space: SpaceId,
        workspace: crate::model::virtual_workspace::VirtualWorkspaceId,
    ) -> bool {
        self.layout_manager
            .layout_engine
            .workspaces_mut()
            .set_active_workspace(space, workspace)
    }

    pub fn handle_test_workspace_command(&mut self, space: SpaceId, command: &LayoutCommand) {
        let _ = self.layout_manager.layout_engine.handle_virtual_workspace_command(
            &mut self.windows,
            space,
            command,
        );
    }

    pub fn handle_test_layout_command(&mut self, command: LayoutCommand) {
        self.handle_event(Event::Command(crate::model::reactor::Command::Layout(command)));
    }

    pub(super) fn commit_test(&mut self, reconcile: impl FnOnce(&mut Self, &mut Changes)) {
        let mut changes = Changes::default();
        reconcile(self, &mut changes);
        self.finish(changes, None, None);
    }

    pub(super) fn reconcile_test_membership(&mut self, space: SpaceId, windows: &[WindowId]) {
        let visible = windows
            .iter()
            .map(|&id| (self.test_window_server_id(id), Some(space)))
            .collect();
        self.commit_test(|reactor, changes| {
            reactor.reconcile_authoritative_active_window_snapshot(changes, visible, false, &[])
        });
    }

    pub(super) fn handle_test_layout_event(&mut self, event: LayoutEvent) {
        self.commit_test(|reactor, changes| reactor.reconcile_layout_event(changes, event));
    }

    pub(super) fn arrange_test(&mut self, workspace_switch: bool, space: Option<SpaceId>) -> bool {
        let mut changes = Changes::default();
        let policy = if workspace_switch {
            Presentation::WorkspaceSwitch
        } else {
            Presentation::Animated
        };
        changes.arrange(space, policy);
        self.commit_layouts(&mut changes)
    }

    pub fn mark_test_window_visible_in_space(&mut self, wsid: WindowServerId, space: SpaceId) {
        self.windows.set_window_server_space(wsid, Some(space));
        self.windows.mark_window_visible(wsid);
    }

    pub fn discover_test_windows(
        &mut self,
        pid: pid_t,
        new: Vec<(WindowId, WindowInfo)>,
        known_visible: Vec<WindowId>,
    ) {
        let token = if let Some(token) = self.window_inventory_manager.in_flight.get(&pid).copied()
        {
            token
        } else {
            self.window_inventory_manager.next_request_id += 1;
            let token = crate::actor::app::WindowInventoryToken {
                request_id: self.window_inventory_manager.next_request_id,
                topology_revision: self.space_state.revision,
            };
            self.window_inventory_manager.in_flight.insert(pid, token);
            token
        };
        self.handle_event(Event::WindowsDiscovered {
            pid,
            token,
            successful: true,
            new,
            known_visible,
        });
    }

    pub fn add_test_app(&mut self, pid: pid_t) {
        self.add_test_app_with_info(pid, "com.test.app", "Test App");
    }

    pub fn add_test_app_with_info(&mut self, pid: pid_t, bundle_id: &str, name: &str) {
        let (app_tx, _app_rx) = actor::channel();
        self.apps.insert(pid, super::AppState {
            info: AppInfo {
                bundle_id: Some(bundle_id.to_string()),
                localized_name: Some(name.to_string()),
            },
            handle: AppThreadHandle::new_for_test(app_tx),
        });
    }

    pub fn add_test_window(
        &mut self,
        wid: WindowId,
        wsid: WindowServerId,
        space: Option<SpaceId>,
        frame: CGRect,
    ) {
        self.add_test_window_with_manageability(wid, wsid, space, frame, true);
    }

    pub fn add_test_window_with_manageability(
        &mut self,
        wid: WindowId,
        wsid: WindowServerId,
        space: Option<SpaceId>,
        frame: CGRect,
        is_manageable: bool,
    ) {
        self.track_test_window_server_info(wsid, wid.pid, frame);
        self.windows.mark_window_visible(wsid);
        self.insert_test_window(wid, wsid, space, frame, is_manageable);
    }

    pub fn track_test_window_server_info(
        &mut self,
        wsid: WindowServerId,
        pid: pid_t,
        frame: CGRect,
    ) {
        self.windows.track_window_server_info(WindowServerInfo {
            id: wsid,
            pid,
            layer: 0,
            frame,
            min_frame: frame.size,
            max_frame: frame.size,
            attributes: Default::default(),
        });
    }

    pub fn insert_test_window(
        &mut self,
        wid: WindowId,
        wsid: WindowServerId,
        space: Option<SpaceId>,
        frame: CGRect,
        is_manageable: bool,
    ) {
        self.windows.track_window_server_id(wsid, wid);
        self.windows.set_window_server_space(wsid, space);
        self.insert_test_window_state(wid, frame, Some(wsid), is_manageable);
    }

    pub fn insert_test_window_state(
        &mut self,
        wid: WindowId,
        frame: CGRect,
        sys_id: Option<WindowServerId>,
        is_manageable: bool,
    ) {
        self.windows.insert_window(wid, super::WindowState {
            native_transient: false,
            info: WindowInfo {
                has_native_tabs: false,
                is_standard: true,
                is_root: true,
                is_minimized: false,
                is_resizable: true,
                min_size: None,
                max_size: None,
                title: format!("Window {wid:?}"),
                frame,
                sys_id,
                bundle_id: None,
                path: None,
                ax_role: None,
                ax_subrole: None,
                ignores_mouse_events: false,
            },
            frame_monotonic: frame,
            is_manageable,
            manage_override: None,
        });
    }
}

/// The default reactor used by the tests. Keep the individual tests focused on
/// the behavior they exercise instead of repeating the production wiring.
pub fn test_reactor() -> Reactor {
    test_reactor_with_workspace_settings(&crate::common::config::VirtualWorkspaceSettings::default())
}

pub fn test_reactor_with_workspace_settings(
    workspace_settings: &crate::common::config::VirtualWorkspaceSettings,
) -> Reactor {
    Reactor::new_for_test(LayoutEngine::new(
        workspace_settings,
        &crate::common::config::LayoutSettings::default(),
    ))
}

pub fn test_reactor_with_workspace_count(count: usize) -> Reactor {
    let mut settings = crate::common::config::VirtualWorkspaceSettings::default();
    settings.default_workspace_count = count;
    test_reactor_with_workspace_settings(&settings)
}

pub fn make_screen_snapshots(frames: Vec<CGRect>, spaces: Vec<Option<SpaceId>>) -> Vec<ScreenInfo> {
    assert_eq!(frames.len(), spaces.len());
    frames
        .into_iter()
        .zip(spaces.into_iter())
        .enumerate()
        .map(|(idx, (frame, space))| ScreenInfo {
            is_builtin: false,
            backing_scale: 1.0,
            id: crate::sys::screen::ScreenId::new(idx as u32),
            frame,
            space,
            display_uuid: format!("test-display-{idx}"),
            name: None,
        })
        .collect()
}

pub fn space_state_event(frames: Vec<CGRect>, spaces: Vec<Option<SpaceId>>) -> Event {
    space_state_event_from_screens(make_screen_snapshots(frames, spaces))
}

pub fn space_state_event_with(
    frames: Vec<CGRect>,
    spaces: Vec<Option<SpaceId>>,
    update: impl FnOnce(&mut ForwardedSpaceState),
) -> Event {
    let mut state = forwarded_space_state(make_screen_snapshots(frames, spaces));
    update(&mut state);
    Event::SpaceStateChanged(state)
}

pub fn space_state_event_from_screens(screens: Vec<ScreenInfo>) -> Event {
    Event::SpaceStateChanged(forwarded_space_state(screens))
}

pub fn forwarded_space_state(screens: Vec<ScreenInfo>) -> ForwardedSpaceState {
    let command_space = screens.iter().find_map(|screen| screen.space);
    let active_spaces = screens.iter().filter_map(|screen| screen.space).collect();
    ForwardedSpaceState {
        revision: next_test_topology_revision(),
        authoritative: true,
        // Synthetic screen fixtures do not enumerate the fake AX windows. Tests
        // supplying authoritative native membership opt in explicitly.
        membership_complete: false,
        active_window_spaces: screens
            .iter()
            .filter_map(|s| s.space)
            .flat_map(|space| {
                crate::sys::window_server::space_window_list_for_connection(
                    &[space.get()],
                    0,
                    false,
                )
                .into_iter()
                .map(move |id| (WindowServerId::new(id), space))
            })
            .collect(),
        screens: screens.clone(),
        fullscreen_spaces: Default::default(),
        destroyed_spaces: Default::default(),
        active_spaces,
        menu_bar_space: command_space,
        command_space,
        display_space_ids: screens
            .iter()
            .filter_map(|screen| Some((screen.display_uuid.clone(), vec![screen.space?])))
            .collect(),
        space_remaps: Vec::new(),
        display_set_changed: false,
        should_force_refresh_layout: false,
        // Set on every coherent snapshot the spaces actor forwards.
        resized_spaces: Vec::new(),
    }
}

pub fn fullscreen_startup_space_state(
    screen: CGRect,
    display_uuid: String,
    user_space: SpaceId,
    fullscreen_space: SpaceId,
) -> Event {
    let mut state = forwarded_space_state(vec![ScreenInfo {
        is_builtin: false,
        backing_scale: 1.0,
        id: crate::sys::screen::ScreenId::new(0),
        frame: screen,
        space: None,
        display_uuid,
        name: None,
    }]);
    state.fullscreen_spaces.insert(fullscreen_space);
    state
        .display_space_ids
        .insert(state.screens[0].display_uuid.clone(), vec![user_space]);
    state.active_spaces.clear();
    state.menu_bar_space = None;
    state.command_space = None;
    Event::SpaceStateChanged(state)
}

/*impl Drop for Reactor {
    fn drop(&mut self) {
        if std::thread::panicking() {
            return;
        }

        if let Some(temp) = self.record.temp() {
            temp.as_file().flush().unwrap();
            // Attempt to run the replay tool if available; ignore if it's not present
            let replay_attempt = std::panic::catch_unwind(|| {
                let mut cmd = test_bin::get_test_bin("examples/devtool");
                cmd.arg("replay").arg(temp.path());
                println!("Replaying recorded data:\n{cmd:?}");
                cmd.spawn().unwrap().wait().unwrap().success()
            });
            if let Ok(false) = replay_attempt {
                // Tool executed but returned error; still ignore in tests
            }
        }
    }
}*/

pub fn make_window(idx: usize) -> WindowInfo {
    let window = make_window_info(
        CGRect::new(
            CGPoint::new(100.0 * f64::from(idx as u32), 100.0),
            CGSize::new(50.0, 50.0),
        ),
        Some(WindowServerId::new(idx as u32)),
        &format!("Window{idx}"),
        None,
    );
    window
}

pub fn make_window_info(
    frame: CGRect,
    sys_id: Option<WindowServerId>,
    title: &str,
    bundle_id: Option<&str>,
) -> WindowInfo {
    WindowInfo {
        has_native_tabs: false,
        is_standard: true,
        is_root: true,
        is_minimized: false,
        is_resizable: true,
        min_size: None,
        max_size: None,
        title: title.to_string(),
        frame,
        sys_id,
        bundle_id: bundle_id.map(str::to_string),
        path: None,
        ax_role: None,
        ax_subrole: None,
        ignores_mouse_events: false,
    }
}

pub fn make_windows(count: usize) -> Vec<WindowInfo> { (1..=count).map(make_window).collect() }

pub struct Apps {
    tx: actor::Sender<Request>,
    rx: actor::Receiver<Request>,
    pub windows: BTreeMap<WindowId, TestWindowState>,
}

#[derive(Default, PartialEq, Debug, Clone)]
pub struct TestWindowState {
    pub last_seen_txid: TransactionId,
    pub last_sent_txid: TransactionId,
    pub animating: bool,
    pub frame: CGRect,
}

impl Apps {
    pub fn new() -> Apps {
        let (tx, rx) = actor::channel();
        Apps {
            tx,
            rx,
            windows: BTreeMap::new(),
        }
    }

    pub fn make_app(&mut self, pid: pid_t, windows: Vec<WindowInfo>) -> Vec<Event> {
        let frontmost = windows.first().map(|_| WindowId::new(pid, 1));
        self.make_app_with_opts(pid, windows, frontmost, false, true)
    }

    pub fn make_app_with_opts(
        &mut self,
        pid: pid_t,
        windows: Vec<WindowInfo>,
        main_window: Option<WindowId>,
        is_frontmost: bool,
        with_ws_info: bool,
    ) -> Vec<Event> {
        let windows: Vec<WindowInfo> = windows
            .into_iter()
            .enumerate()
            .map(|(idx, mut info)| {
                // Keep synthetic window-server ids unique across apps so tests
                // exercise the same invariants as production.
                info.sys_id = Some(WindowServerId::new(
                    (pid as u32).saturating_mul(10_000) + idx as u32 + 1,
                ));
                info
            })
            .collect();

        for (id, info) in (1..).map(|idx| WindowId::new(pid, idx)).zip(&windows) {
            self.windows.insert(id, TestWindowState {
                frame: info.frame,
                ..Default::default()
            });
        }
        let handle = AppThreadHandle::new_for_test(self.tx.clone());
        vec![Event::ApplicationLaunched {
            pid,
            info: AppInfo {
                bundle_id: Some(format!("com.testapp{pid}")),
                localized_name: Some(format!("TestApp{pid}")),
            },
            handle,
            is_frontmost,
            main_window,
            window_server_info: if with_ws_info {
                windows
                    .iter()
                    .map(|info| WindowServerInfo {
                        pid,
                        id: info.sys_id.unwrap(),
                        layer: 0,
                        frame: info.frame,
                        min_frame: CGSize::ZERO,
                        max_frame: CGSize::ZERO,
                        attributes: Default::default(),
                    })
                    .collect()
            } else {
                Default::default()
            },
            visible_windows: (1..).map(|idx| WindowId::new(pid, idx)).zip(windows).collect(),
        }]
    }

    pub fn requests(&mut self) -> Vec<Request> {
        let mut requests = Vec::new();
        while let Ok((_, req)) = self.rx.try_recv() {
            requests.push(req);
        }
        requests
    }

    pub fn simulate_until_quiet(&mut self, reactor: &mut Reactor) {
        let mut requests = self.requests();
        while !requests.is_empty() {
            let focus = requests.iter().find_map(|request| match request {
                Request::Focus(window, authority, _) if authority.is_current() => {
                    Some((*window, authority.clone()))
                }
                _ => None,
            });
            for event in self.simulate_events_for_requests(requests) {
                reactor.handle_event(event);
            }
            if let Some((window, authority)) = focus
                && authority.try_issue()
                && let Some(space) = reactor.focus.pending().and_then(|intent| intent.space)
            {
                if !reactor.main_window_tracker.is_globally_frontmost(window.pid) {
                    reactor.handle_event(Event::ApplicationGloballyActivated(window.pid));
                    reactor.handle_event(Event::ApplicationMainWindowChanged(
                        window.pid,
                        Some(window),
                        Quiet::No,
                    ));
                    reactor.handle_event(Event::ApplicationActivated(window.pid, Quiet::No));
                }
                reactor.handle_event(Event::WindowServerFocusChanged(window, space, None));
                reactor.handle_event(Event::FocusExecuted(
                    window,
                    authority.generation,
                    super::focus::FocusExecution::Issued,
                ));
            }
            requests = self.requests();
        }
    }

    pub fn make_app_and_settle(
        &mut self,
        reactor: &mut Reactor,
        pid: pid_t,
        windows: Vec<WindowInfo>,
    ) {
        reactor.handle_events(self.make_app(pid, windows));
        self.simulate_until_quiet(reactor);
    }

    pub fn make_app_and_settle_on_screen(
        &mut self,
        reactor: &mut Reactor,
        screen: CGRect,
        space: SpaceId,
        pid: pid_t,
        windows: Vec<WindowInfo>,
    ) {
        reactor.handle_event(space_state_event(vec![screen], vec![Some(space)]));
        self.make_app_and_settle(reactor, pid, windows);
    }

    pub fn simulate_events(&mut self) -> Vec<Event> {
        let requests = self.requests();
        self.simulate_events_for_requests(requests)
    }

    pub fn simulate_events_for_requests(&mut self, requests: Vec<Request>) -> Vec<Event> {
        let mut events = vec![];
        let mut got_visible_windows = false;
        for request in requests {
            let Some((request, _)) = request.authorized() else {
                continue;
            };
            debug!(?request);
            match request {
                Request::Terminate => break,
                Request::RefreshWindowInventory(token) => {
                    if got_visible_windows {
                        continue;
                    }
                    got_visible_windows = true;
                    let mut app_windows = BTreeMap::<pid_t, Vec<WindowId>>::new();
                    for &wid in self.windows.keys() {
                        app_windows.entry(wid.pid).or_default().push(wid);
                    }
                    for (pid, windows) in app_windows {
                        events.push(Event::WindowsDiscovered {
                            pid,
                            token,
                            successful: true,
                            new: vec![],
                            known_visible: windows,
                        });
                    }
                }
                Request::ApplicationGloballyActivated(pid) => {
                    events.push(Event::ApplicationActivated(pid, Quiet::No));
                }
                Request::SetWindowFrames(frames, txid, mode, _, _) => {
                    for (wid, frame) in frames {
                        let window = self.windows.entry(wid).or_default();
                        window.last_seen_txid = txid;
                        let old_frame = window.frame;
                        if mode == crate::actor::app::FrameMode::Position {
                            window.frame.origin = frame.origin;
                        } else {
                            window.frame = frame;
                        }
                        if !window.animating && !old_frame.same_as(window.frame) {
                            events.push(Event::WindowFrameChanged(
                                wid,
                                window.frame,
                                Some(txid),
                                Requested(true),
                                None,
                            ));
                        }
                    }
                }
                Request::SetCoveredWindowFrame {
                    wid,
                    frame,
                    txid,
                    cover,
                    cover_txid,
                    expected_cover,
                    ..
                } => {
                    let cover_ok = self.windows.get(&cover).is_some_and(|w| {
                        !w.animating
                            && w.last_seen_txid == cover_txid
                            && w.frame.same_as(expected_cover)
                    });
                    if !cover_ok {
                        events.push(Event::WindowFrameWriteFailed(wid, txid));
                    } else {
                        let window = self.windows.entry(wid).or_default();
                        window.last_seen_txid = txid;
                        let old_frame = window.frame;
                        window.frame = frame;
                        if !window.animating && !old_frame.same_as(window.frame) {
                            events.push(Event::WindowFrameChanged(
                                wid,
                                window.frame,
                                Some(txid),
                                Requested(true),
                                None,
                            ));
                        }
                    }
                }
                Request::InteractiveFramesPending(frames) => {
                    frames.drain_with(|wid, frame, set_size, txid, _, _, _| {
                        let window = self.windows.entry(wid).or_default();
                        window.last_seen_txid = txid;
                        let old_frame = window.frame;
                        if set_size {
                            window.frame = frame;
                        } else {
                            window.frame.origin = frame.origin;
                        }
                        if !window.animating && !old_frame.same_as(window.frame) {
                            events.push(Event::WindowFrameChanged(
                                wid,
                                window.frame,
                                Some(txid),
                                Requested(true),
                                None,
                            ));
                        }
                    });
                }
                Request::BeginWindowAnimation(wid, _, _) => {
                    self.windows.entry(wid).or_default().animating = true;
                }
                Request::CancelWindowAnimation(wid, _, _) => {
                    self.windows.entry(wid).or_default().animating = false;
                }
                Request::EndWindowAnimation(wid, _) => {
                    let window = self.windows.entry(wid).or_default();
                    window.animating = false;
                    events.push(Event::WindowFrameChanged(
                        wid,
                        window.frame,
                        Some(window.last_seen_txid),
                        Requested(true),
                        None,
                    ));
                }
                Request::Stack(_, authority) if authority.is_current() => {
                    events.push(Event::StackFinished(authority.generation));
                }
                Request::Focus(..) | Request::Stack(..) => {}
                Request::CloseWindow(..) => todo!(),
            }
        }
        debug!(?events);
        events
    }
}

pub fn test_context() -> (Apps, Reactor) { (Apps::new(), test_reactor()) }

pub fn test_context_with_workspace_count(count: usize) -> (Apps, Reactor) {
    let mut settings = crate::common::config::VirtualWorkspaceSettings::default();
    settings.default_workspace_count = count;
    (Apps::new(), test_reactor_with_workspace_settings(&settings))
}

// Fixtures represent observations produced upstream, including their revision.
thread_local! { static TEST_TOPOLOGY_REVISION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) }; }
pub fn next_test_topology_revision() -> u64 {
    TEST_TOPOLOGY_REVISION.with(|revision| {
        let next = revision.get() + 1;
        revision.set(next);
        next
    })
}
