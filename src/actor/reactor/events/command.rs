use tracing::{info, warn};

use super::super::*;
use crate::actor::wm_controller::{WmCmd, WmCommand};
use crate::common::config::LayoutMode;
use crate::layout_engine::LayoutCommand;
use crate::layout_engine::systems::{LayoutSystem, WindowQuery};
use crate::model::space_activation::ToggleSpaceContext;

impl Reactor {
    pub(in crate::actor::reactor) fn dispatch_layout_command(
        &mut self,
        changes: &mut Changes,
        cmd: LayoutCommand,
        command_space: Option<SpaceId>,
        swipe: bool,
    ) -> bool {
        let single;
        let multiple;
        let visible_space_frames;
        let visible_spaces = if self.active_spaces.len() <= 1 {
            let space_frame = self.iter_active_spaces().next().and_then(|space| {
                self.space_state.screen_by_space(space).map(|screen| (space, screen.frame))
            });
            single = space_frame.map(|(space, _)| space);
            visible_space_frames =
                if matches!(cmd, LayoutCommand::ToggleWindowFloatingWithOptions(_)) {
                    space_frame.into_iter().collect()
                } else {
                    HashMap::default()
                };
            single.as_slice()
        } else {
            (multiple, visible_space_frames) = self.visible_spaces_for_layout();
            &multiple
        };
        let is_move_node = matches!(cmd, LayoutCommand::MoveNode(_));
        let is_resize = matches!(
            cmd,
            LayoutCommand::ResizeWindowGrow(_)
                | LayoutCommand::ResizeWindowShrink(_)
                | LayoutCommand::ResizeWindowBy { .. }
                | LayoutCommand::SwitchPresetColumnWidth { .. }
                | LayoutCommand::Balance
        );
        let post_arrange_mouse_warp = (is_move_node && self.config.settings.mouse_follows_focus)
            .then(|| self.main_window())
            .flatten();
        let edit_space = match cmd {
            LayoutCommand::MoveStackTab { window, .. } => {
                self.assigned_space_for_window_id(WindowId::new(window.pid, window.idx))
            }
            LayoutCommand::ToggleWindowFloating
            | LayoutCommand::ToggleWindowFloatingWithOptions(_)
            | LayoutCommand::ToggleFullscreen
            | LayoutCommand::ToggleFullscreenWithinGaps => self
                .layout_manager
                .layout_engine
                .focused_window()
                .and_then(|window| self.assigned_space_for_window_id(window))
                .or(command_space),
            _ => command_space,
        };
        let workspace_layout = matches!(cmd, LayoutCommand::SetWorkspaceLayout { .. });
        let workspace_create = matches!(cmd, LayoutCommand::CreateWorkspace);
        info!(?cmd);
        let moves_workspace_membership = matches!(cmd, LayoutCommand::MoveWindowToWorkspace { .. });
        let is_selection_command = matches!(cmd, LayoutCommand::Ascend | LayoutCommand::Descend);
        let is_focus_command = matches!(
            cmd,
            LayoutCommand::NextWindow
                | LayoutCommand::PrevWindow
                | LayoutCommand::MoveFocus(_)
                | LayoutCommand::ToggleFocusFloating
        );
        let (is_virtual_workspace_command, is_workspace_switch, requires_workspace_space) =
            match cmd {
                LayoutCommand::NextWorkspace(_)
                | LayoutCommand::PrevWorkspace(_)
                | LayoutCommand::SwitchToWorkspace(_)
                | LayoutCommand::SwitchToLastWorkspace => (true, true, true),
                LayoutCommand::MoveWindowToWorkspace { follow, .. } => (true, follow, follow),
                LayoutCommand::SetWorkspaceLayout { .. } | LayoutCommand::CreateWorkspace => {
                    (true, false, true)
                }
                _ => (false, false, false),
            };
        if matches!(
            cmd,
            LayoutCommand::JoinWindow(_)
                | LayoutCommand::ToggleStack
                | LayoutCommand::ConsumeOrExpelWindow(_)
        ) && let Some(space) = command_space
            && self.layout_manager.layout_engine.active_layout_mode_at(space)
                == LayoutMode::Floating
        {
            self.store_current_floating_positions(space);
        }
        let workspace_space = if requires_workspace_space {
            if let Some(space) = command_space {
                self.store_current_floating_positions(space);
            }
            command_space
        } else {
            None
        };
        if !is_workspace_switch {
            self.workspace_switch_manager.mark_workspace_switch_inactive();
        }

        let response = if is_virtual_workspace_command {
            command_space
                .map(|space| {
                    self.layout_manager.layout_engine.handle_virtual_workspace_command(
                        &mut self.windows,
                        crate::model::virtual_workspace::WorkspaceContext {
                            space,
                            visible: visible_spaces,
                        },
                        &cmd,
                    )
                })
                .unwrap_or_default()
        } else {
            if visible_spaces.is_empty() {
                warn!("Layout command ignored: no active spaces");
                return false;
            }
            self.layout_manager.layout_engine.handle_command(
                &mut self.windows,
                command_space,
                visible_spaces,
                &visible_space_frames,
                cmd,
            )
        };

        if let Some(space) = response.focus_empty_space {
            self.focus_empty_display(changes, space, self.config.settings.mouse_follows_focus);
            return true;
        }

        if is_virtual_workspace_command && !response.changed && response.workspace_space.is_none() {
            if is_workspace_switch {
                self.workspace_switch_manager.mark_workspace_switch_inactive();
                self.workspace_switch_manager.active_workspace_switch = None;
            }
            return false;
        }

        // Only begin the switch lifecycle once a real transition has been produced.
        let destination = response.workspace_space.or(workspace_space);
        if is_workspace_switch
            && let Some(space) = destination
            && (response.changed || Some(space) != command_space)
        {
            self.cancel_focus();
            self.workspace_switch_manager
                .start_workspace_switch(space, WorkspaceSwitchOrigin::Manual);
        }

        let transitioned = response.changed
            || response.workspace_space.is_some_and(|space| Some(space) != command_space);
        if swipe && transitioned {
            // Retire the old viewport before the workspace switch parks its windows.
            self.finish_gesture(changes, None, true);
        }
        let source = response.layout_space.or(edit_space);
        let target = response.workspace_space.or(response.layout_space).or(edit_space);
        let policy = if is_workspace_switch && response.changed {
            Presentation::WorkspaceSwitch
        } else if is_resize
            && target.is_some_and(|space| {
                self.layout_manager.layout_engine.active_layout_mode_at(space)
                    == LayoutMode::Scrolling
            })
        {
            // The viewport applies sizes up front. Place neighbors on the same
            // sample so they don't leave a gap while easing to their new positions.
            Presentation::Resize
        } else {
            Presentation::Animated
        };
        let focus_space = response
            .focus_window
            .and_then(|window| self.assigned_space_for_window_id(window));
        if is_focus_command
            && let Some(space) = focus_space
            && Some(space) != command_space
            && self.is_space_active(space)
        {
            self.activate_display_context(changes, space);
        }
        if is_focus_command {
            if let Some(space) = response.layout_space {
                changes.arrange(Some(space), Presentation::Animated).layout_changed = true;
            }
            if let Some(space) = focus_space.or(edit_space)
                && response.changed
            {
                if self.layout_manager.layout_engine.focus_changes_geometry(space) {
                    changes.arrange(Some(space), Presentation::Animated).layout_changed = true;
                } else {
                    changes.space(space).tabs_changed = true;
                }
            }
        } else if response.changed || (!is_selection_command && !is_virtual_workspace_command) {
            changes.arrange(target, policy);
        }
        if response.changed
            && let Some(space) = target
        {
            if !is_focus_command && !is_selection_command {
                changes.space(space).layout_changed = true;
            }
            if workspace_layout || is_workspace_switch {
                changes.workspace_changed(space);
            } else if workspace_create {
                changes.space(space).workspace_changed = true;
            }
        }
        for &window in &response.transferred_windows {
            if let Some(target) = self.assigned_space_for_window_id(window) {
                if let Some(source) = source {
                    changes.move_between(source, target, policy);
                }
                let source_frame =
                    source.and_then(|space| visible_space_frames.get(&space).copied());
                self.request_window_transfer(changes, window, target, source_frame);
            }
        }
        if moves_workspace_membership && response.changed {
            changes.membership_for(source);
        }
        if let Some(space) = destination
            && is_workspace_switch
            && command_space != Some(space)
            && visible_space_frames.contains_key(&space)
        {
            changes.display_warp = Some(space);
        }
        if is_selection_command && response.changed {
            changes.selection_changed = edit_space;
            changes.overview_changed = true;
        }
        let fallback = (is_workspace_switch && !moves_workspace_membership)
            .then_some(destination)
            .flatten();
        self.reconcile_layout_response(changes, response, fallback);
        if is_move_node {
            changes.post_arrange_mouse_warp = post_arrange_mouse_warp;
            self.follow_focused_window_to_its_display(changes, command_space);
        }
        transitioned
    }

    pub(in crate::actor::reactor) fn apply_config(
        &mut self,
        changes: &mut Changes,
        new_config: Config,
    ) -> anyhow::Result<()> {
        let issues = new_config.validate();
        anyhow::ensure!(
            issues.is_empty(),
            "configuration reload rejected: {}",
            issues.join("; ")
        );
        for warning in new_config.warnings() {
            warn!("{warning}");
        }
        let migration = self
            .layout_manager
            .layout_engine
            .workspaces()
            .plan_settings(&new_config.virtual_workspaces)
            .map_err(|error| {
                anyhow::anyhow!("configuration reload retained previous workspace graph: {error}")
            })?;
        if self.config.settings.drag_drop != new_config.settings.drag_drop {
            self.cancel_drag(changes);
        }
        let rules_changed =
            self.config.virtual_workspaces.app_rules != new_config.virtual_workspaces.app_rules;
        changes.refresh_ffm |=
            self.config.settings.focus_follows_mouse != new_config.settings.focus_follows_mouse;
        self.config = new_config;
        self.layout_manager
            .layout_engine
            .set_layout_settings(&self.config.settings.layout);
        self.layout_manager.layout_engine.update_virtual_workspace_settings(
            &self.windows,
            &self.config.virtual_workspaces,
            migration,
        );
        if rules_changed {
            let apps: Vec<_> =
                self.apps.iter().map(|(&pid, app)| (pid, app.info.clone())).collect();
            for (pid, info) in apps {
                let windows: Vec<_> = self.windows.window_ids_for_pid(pid).collect();
                self.process_windows_for_app_rules(changes, windows, info, false);
            }
        }
        self.drag_manager.update_config(self.config.settings.drag_drop);
        self.update_service_config();
        changes.arrange(None, Presentation::Animated);
        Ok(())
    }

    pub(in crate::actor::reactor) fn toggle_space(&mut self, changes: &mut Changes) {
        let Some(space) = self.active_display_space() else {
            return;
        };
        let display_uuid = self.display_uuid_for_space(space);
        self.space_activation_policy.toggle_space_activated(
            self.activation_cfg(),
            ToggleSpaceContext { space, display_uuid },
        );
        self.recompute_and_set_active_spaces_from_current_screens(changes);
        changes.arrange(Some(space), Presentation::Animated);
        changes.refresh_menu = true;
    }

    pub(in crate::actor::reactor) fn mission_control_command(&mut self, command: WmCmd) {
        if let Some(wm) = &self.channels.wm_sender {
            wm.send(WmEvent::Command(WmCommand::Wm(command)));
        } else if matches!(command, WmCmd::DismissMissionControl) {
            self.set_mission_control_active(false);
        }
    }

    pub(in crate::actor::reactor) fn cycle_workspace_windows(
        &mut self,
        changes: &mut Changes,
        backwards: bool,
    ) {
        if self.is_in_drag() {
            return;
        }
        let Some(space) = self.workspace_command_space() else {
            return;
        };
        let engine = &self.layout_manager.layout_engine;
        let Some((workspace, layout)) = engine.workspaces().active_layout_for_space(space) else {
            return;
        };
        let layout_system = &engine.workspaces()[workspace].layout_system;

        let mut windows: Vec<_> = self
            .windows
            .workspace_windows(workspace)
            .into_iter()
            .filter(|&window| {
                self.layout_focus_space(window) == Some(space)
                    && self.windows.native_space(window).is_none_or(|native| native == space)
                    && (engine.is_window_floating(window)
                        || layout_system.contains_window(layout, window))
            })
            .filter_map(|window| {
                Some((
                    self.apps.get(&window.pid)?.info.localized_name.as_deref(),
                    window,
                ))
            })
            .collect();
        if windows.is_empty() {
            return;
        }

        windows.sort_by(|&(a, _), &(b, _)| {
            a.unwrap_or("")
                .bytes()
                .map(|byte| byte.to_ascii_lowercase())
                .cmp(b.unwrap_or("").bytes().map(|byte| byte.to_ascii_lowercase()))
                .then_with(|| a.cmp(&b))
        });

        // WindowServer can lag behind repeated keypresses.
        let focused = engine.focused_window().or_else(|| self.main_window());
        let len = windows.len();
        let next = match windows.iter().position(|&(_, window)| Some(window) == focused) {
            Some(index) if backwards => (index + len - 1) % len,
            Some(index) => (index + 1) % len,
            None if backwards => len - 1,
            None => 0,
        };
        let target = windows[next].1;
        if Some(target) == focused {
            return;
        }

        let target_is_floating = engine.is_window_floating(target);
        self.workspace_switch_manager.mark_workspace_switch_inactive();
        self.cancel_focus();
        self.reconcile_layout_event(changes, LayoutEvent::WindowFocused(space, target));
        if !target_is_floating && self.layout_manager.layout_engine.focus_changes_geometry(space) {
            changes.arrange(Some(space), Presentation::Animated).layout_changed = true;
        }
        self.stage_layout_focus(changes, Vec::new(), target, Quiet::No);
    }

    pub(in crate::actor::reactor) fn cycle_stack_windows(
        &mut self,
        changes: &mut Changes,
        backwards: bool,
    ) {
        if self.is_in_drag() || self.refreshes_blocked() || self.is_mission_control_active() {
            return;
        }
        let Some(space) = self.workspace_command_space() else {
            return;
        };
        let engine = &self.layout_manager.layout_engine;
        let Some((workspace, layout)) = engine.workspaces().active_layout_for_space(space) else {
            return;
        };
        let active = &engine.workspaces()[workspace];
        if self.raw_command_space() != Some(space) || active.layout_mode() != LayoutMode::Bsp {
            return;
        }

        // Repeated presses can arrive before WindowServer confirms the last focus request.
        let Some(focused) = engine.focused_window() else { return };
        let focus_matches = match self.focus.pending() {
            Some(intent) => intent.window == focused && intent.space == Some(space),
            None => self.main_window() == Some(focused),
        };
        let system = &active.layout_system;
        if !focus_matches || system.selected_window(layout) != Some(focused) {
            return;
        }

        // The BSP leaf can reorder on focus. Sort only the query's snapshot and
        // allow parked members whose native visibility has not caught up.
        let mut members = system.windows(layout, WindowQuery::Stack(focused));
        if members.len() < 2
            || members.iter().any(|&window| {
                window.pid <= 0
                    || !self.apps.contains_key(&window.pid)
                    || self.windows.workspace_for_window(window) != Some(workspace)
                    || self.windows.native_space(window).is_some_and(|native| native != space)
                    || engine.is_window_floating(window)
            })
        {
            return;
        }
        members.sort_by_key(|w| (w.idx, w.pid));
        if members.windows(2).any(|pair| pair[0] == pair[1]) {
            return;
        }
        // App hiding (Cmd-H) and minimization both suspend participation. Validate
        // the complete leaf before skipping those entries, including their identities.
        let valid = members.iter().all(|&window| {
            if system.window_participates(window) {
                return self.can_select_window(space, window);
            }
            window != focused
                && self.windows.window(window).is_some_and(|w| w.info.is_minimized)
                && self.windows.can_move_assigned_window(window)
                && !self.windows.is_window_native_fullscreen_suspended(window)
        });
        if !valid {
            return;
        }

        members.retain(|&window| system.window_participates(window));
        let len = members.len();
        if len < 2 {
            return;
        }
        let Some(index) = members.iter().position(|&w| w == focused) else {
            return;
        };
        let next = if backwards {
            (index + len - 1) % len
        } else {
            (index + 1) % len
        };
        self.focus_window_in_space(changes, space, members[next]);
    }

    pub(in crate::actor::reactor) fn focus_window(
        &mut self,
        changes: &mut Changes,
        window: WindowId,
        server: Option<WindowServerId>,
        space: Option<SpaceId>,
    ) {
        if self.windows.contains_window(window) {
            if let Some(space) = space.filter(|space| self.is_space_active(*space)) {
                self.focus_window_in_space(changes, space, window);
            }
        } else if let Some(server) = server {
            self.focus_input();
            if let Err(error) = window_server::make_key_window(window.pid, server) {
                warn!(?error, "failed to make key window");
            }
        }
    }

    fn focus_window_in_space(&mut self, changes: &mut Changes, space: SpaceId, window: WindowId) {
        if !self.windows.is_admitted(window)
            || self.windows.is_temporarily_unavailable(window)
            || self.window_in_non_active_workspace(space, window)
        {
            return;
        }
        self.cancel_focus();
        self.reconcile_layout_event(changes, LayoutEvent::WindowFocused(space, window));
        self.stage_focus(changes, window);
    }

    pub(in crate::actor::reactor) fn focus_empty_display(
        &mut self,
        changes: &mut Changes,
        space: SpaceId,
        warp_mouse: bool,
    ) {
        if !self.is_space_active(space) {
            return;
        }
        let Some(center) = self.space_state.screen_by_space(space).map(|screen| screen.frame.mid())
        else {
            return;
        };
        self.activate_display_context(changes, space);
        self.cancel_focus();
        // Clear focus immediately even if macOS declines desktop focus, so returning
        // to the previous window still counts as a focus change.
        self.layout_manager
            .layout_engine
            .commit_workspace_focus(&mut self.windows, space, None);
        changes.desktop_focus = Some(space);
        if warp_mouse {
            changes.mouse_warp = Some(center);
        }
    }

    pub(in crate::actor::reactor) fn focus_display(
        &mut self,
        changes: &mut Changes,
        selector: DisplaySelector,
        move_mouse: bool,
    ) {
        let Some(screen) = self.screen_for_selector(&selector, None) else {
            return;
        };
        let center = screen.frame.mid();
        let Some(space) = screen.space else {
            changes.mouse_warp = Some(center);
            return;
        };
        if !self.is_space_active(space) {
            return;
        }
        let target = self.last_focused_window_in_space(space).or_else(|| {
            self.layout_manager
                .layout_engine
                .workspaces()
                .windows_in_active_workspace(&self.windows, space)
                .into_iter()
                .next()
        });
        if let Some(window) = target {
            self.activate_display_context(changes, space);
            self.cancel_focus();
            let warp = if move_mouse {
                center
            } else {
                self.windows.window(window).map_or(center, |w| w.frame_monotonic.mid())
            };
            self.focus_window_in_space(changes, space, window);
            changes.mouse_warp = Some(warp);
        } else {
            self.focus_empty_display(changes, space, true);
        }
    }
}
