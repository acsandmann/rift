use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use objc2_core_foundation::CGRect;
use rift_protocol::StackInfo;
use tracing::trace;

use super::changes::SpaceChange;
use super::parking_occluders::ParkingOccluders;
use super::{Changes, Event, Presentation, TransactionId, WorkspaceSwitchOrigin};
use crate::actor;
use crate::actor::app::{WindowId, WindowInventoryToken, pid_t};
use crate::actor::reactor::Reactor;
use crate::actor::reactor::animation::AnimationManager;
use crate::actor::{input, stack_line, wm_controller};
use crate::common::collections::{HashMap, HashSet};
use crate::common::config::{DragDropSettings, LayoutMode};
use crate::layout_engine::LayoutEngine;
use crate::layout_engine::engine::GroupContainerInfo;
use crate::model::broadcast::{BroadcastEvent, BroadcastSender};
use crate::model::virtual_workspace::VirtualWorkspaceId;
use crate::sys::geometry::Round;
use crate::sys::screen::SpaceId;
use crate::sys::window_server::WindowServerId;

pub struct DragManager {
    pub actor: crate::actor::drag::DragActor,
    pub native_motion_active: Arc<AtomicBool>,
    pub(super) preview: Option<crate::ui::drag_preview::DragPreview>,
    pub(super) preview_enabled: bool,
    pub(super) haptics_enabled: bool,
}

impl DragManager {
    pub fn sync_motion_gate(&self) {
        let active = self.actor.drop_enabled()
            && self.actor.kind() == Some(crate::actor::drag::DragKind::NativeMove);
        if self.native_motion_active.load(Ordering::Relaxed) != active {
            self.native_motion_active.store(active, Ordering::Release);
        }
    }

    /// A window leaving Rift's control can no longer be dragged by it.
    pub fn forget_window(&mut self, wid: WindowId) {
        self.actor.window_removed(wid);
        self.sync_motion_gate();
        self.sync_preview();
    }

    pub fn reset(&mut self) {
        self.actor.cancel();
        self.sync_motion_gate();
        self.release_preview();
    }

    pub fn update_config(&mut self, config: DragDropSettings) {
        self.haptics_enabled = config.haptics_enabled;
        self.actor.update_config(config);
        self.preview_enabled = config.enabled && config.preview;
        if !config.enabled || !config.preview {
            self.release_preview();
        }
        self.sync_preview();
    }

    pub fn sync_preview(&mut self) {
        if cfg!(test) {
            return;
        }
        let Some(target) = self.actor.preview_target().filter(|_| self.preview_enabled) else {
            self.hide_preview();
            return;
        };
        let result = if let Some(preview) = &mut self.preview {
            preview.show(target)
        } else {
            crate::ui::drag_preview::DragPreview::new(target).and_then(|mut preview| {
                preview.show(target)?;
                self.preview = Some(preview);
                Ok(())
            })
        };
        if let Err(error) = result {
            tracing::warn!(?error, "failed to update drag preview");
            self.release_preview();
        }
    }

    pub fn hide_preview(&mut self) {
        if let Some(preview) = &mut self.preview {
            preview.hide();
        }
    }

    pub fn release_preview(&mut self) { drop(self.preview.take()); }
}

/// Owns ordering and coalescing for asynchronous AX window inventories.
pub struct WindowInventoryManager {
    pub next_request_id: u64,
    pub in_flight: HashMap<pid_t, WindowInventoryToken>,
    pub pending: HashSet<pid_t>,
}

const AUTO_SWITCH_ROLLBACK_WINDOW: Duration = Duration::from_millis(350);

#[derive(Clone, Copy, Debug)]
pub(super) struct AutoSwitchRollback {
    pub switched_space: SpaceId,
    pub from_workspace: VirtualWorkspaceId,
    pub to_workspace: VirtualWorkspaceId,
    pub previous_workspace: Option<VirtualWorkspaceId>,
    pub departing_window: WindowId,
    pub departing_space: SpaceId,
    pub at: Instant,
}

#[derive(Default)]
pub struct WorkspaceSwitchManager {
    pub active_workspace_switch: Option<SpaceId>,
    pub pending_workspace_switch_origin: Option<WorkspaceSwitchOrigin>,
    auto_rollback: Option<AutoSwitchRollback>,
    pub(super) held_parks: Vec<(SpaceId, HeldParks)>,
}

/// Writes hiding the workspace a switch left, held until its replacement has
/// landed so the wallpaper never shows between the two.
pub(super) struct HeldParks {
    pub(super) reveals: Vec<(WindowServerId, TransactionId)>,
    pub(super) parks: Vec<(WindowId, CGRect)>,
    pub(super) deadline: Instant,
}

impl WorkspaceSwitchManager {
    pub fn start_workspace_switch(&mut self, space: SpaceId, origin: WorkspaceSwitchOrigin) {
        self.active_workspace_switch = Some(space);
        self.pending_workspace_switch_origin = Some(origin);
        self.auto_rollback = None;
    }

    pub fn manual_switch_in_progress(&self) -> bool {
        self.pending_workspace_switch_origin == Some(WorkspaceSwitchOrigin::Manual)
    }

    pub fn mark_workspace_switch_inactive(&mut self) {
        self.pending_workspace_switch_origin = None;
    }

    pub(super) fn record_auto_rollback(&mut self, rollback: AutoSwitchRollback) {
        self.auto_rollback = Some(rollback);
    }

    pub(super) fn clear_auto_rollback(&mut self) { self.auto_rollback = None; }

    pub(super) fn take_matching_rollback(
        &mut self,
        window: Option<WindowId>,
        pid: Option<pid_t>,
    ) -> Option<AutoSwitchRollback> {
        let record = self.auto_rollback?;
        if record.at.elapsed() > AUTO_SWITCH_ROLLBACK_WINDOW {
            self.auto_rollback = None;
            return None;
        }
        let matches = window.is_some_and(|wid| wid == record.departing_window)
            || pid.is_some_and(|pid| pid == record.departing_window.pid);
        matches.then(|| self.auto_rollback.take()).flatten()
    }

    #[cfg(test)]
    pub(super) fn expire_auto_rollback(&mut self) {
        if let Some(record) = self.auto_rollback.as_mut() {
            record.at -= AUTO_SWITCH_ROLLBACK_WINDOW + Duration::from_millis(50);
        }
    }
}

pub(super) struct Channels {
    pub input_tx: Option<input::Sender>,
    pub stack_line_tx: Option<stack_line::Sender>,
    pub event_broadcaster: BroadcastSender,
    pub wm_sender: Option<wm_controller::Sender>,
    pub events_tx: Option<actor::Sender<Event>>,
}

pub struct LayoutManager {
    pub layout_engine: LayoutEngine,
    pub(super) parking_occluders: ParkingOccluders,
    pub(super) deferred_layouts: Vec<(Option<SpaceId>, Presentation, bool)>,
}

impl LayoutManager {
    pub(super) fn defer_layout(
        &mut self,
        space: Option<SpaceId>,
        policy: Presentation,
        changed: bool,
    ) {
        if let Some((_, current, layout_changed)) =
            self.deferred_layouts.iter_mut().find(|(id, ..)| *id == space)
        {
            *current = (*current).max(policy);
            *layout_changed |= changed;
        } else {
            self.deferred_layouts.push((space, policy, changed));
        }
    }
}

pub(super) use crate::model::hidden_window_placement::ScrollingDisplayBounds;

struct CalculatedLayout {
    space: SpaceId,
    presentation: Presentation,
    bounds: Option<ScrollingDisplayBounds>,
    frames: Vec<(WindowId, CGRect)>,
    groups: Vec<GroupContainerInfo>,
    change: SpaceChange,
    placed: usize,
}

impl Reactor {
    fn publish_stack_tabs(
        &self,
        tx: &stack_line::Sender,
        space: SpaceId,
        group_infos: &[GroupContainerInfo],
        active_workspace_for_space_has_fullscreen: bool,
        reorder: bool,
    ) {
        let groups: Vec<stack_line::GroupInfo> = group_infos
            .iter()
            .map(|g| stack_line::GroupInfo {
                node_id: g.node_id,
                space_id: space,
                frame: g.frame,
                horizontal: g.container_kind != crate::layout_engine::LayoutKind::VerticalStack,
                focused: self
                    .main_window()
                    .is_some_and(|id| g.window_ids.get(g.selected_index) == Some(&id)),
                selected_index: g.selected_index,
                tabs: g
                    .window_ids
                    .iter()
                    .map(|&window_id| {
                        let info = self.windows.window(window_id).map(|w| &w.info);
                        stack_line::TabInfo {
                            window_id,
                            title: info.map(|i| i.title.clone()).unwrap_or_default(),
                            bundle_id: info.and_then(|i| i.bundle_id.clone()),
                            window_server_id: self
                                .windows
                                .record(window_id)
                                .and_then(|record| record.window_server_id()),
                        }
                    })
                    .collect(),
            })
            .collect();
        trace!(?space, count = groups.len(), "Publishing stack tabs");
        if let Err(e) = tx.try_send(stack_line::Event::GroupsUpdated {
            active_space_ids: self.iter_active_spaces().collect(),
            space_id: space,
            groups,
            active_workspace_for_space_has_fullscreen,
            reorder,
        }) {
            tracing::warn!("Failed to send groups update to stack_line: {}", e);
        }
    }

    pub(super) fn refresh_stack_tabs(&mut self, space: SpaceId) {
        if !self.config.settings.ui.stack_line.enabled || !self.is_space_active(space) {
            return;
        }
        let Some(tx) = &self.channels.stack_line_tx else {
            return;
        };
        let Some(screen) = self.space_state.screen_by_space(space) else {
            return;
        };
        let gaps = self
            .config
            .settings
            .layout
            .gaps
            .effective_for_screen(screen.display_uuid_opt(), screen.is_builtin);
        let groups = self.layout_manager.layout_engine.collect_group_containers(
            space,
            screen.frame,
            &gaps,
            self.config.settings.ui.stack_line.reserve(),
        );
        let fullscreen = self
            .layout_manager
            .layout_engine
            .active_workspace_for_space_has_fullscreen(space);
        self.publish_stack_tabs(tx, space, &groups, fullscreen, true);
    }

    pub(super) fn commit_layouts(&mut self, changes: &mut Changes) -> Option<bool> {
        if self.refreshes_blocked() || self.is_mission_control_active() {
            return None;
        }
        let dragging = self.is_in_drag();
        if dragging && changes.has_layouts() {
            // A permitted commit covers earlier work for this space at the same
            // or a weaker presentation policy. Keep global requests deferred.
            self.layout_manager.deferred_layouts.retain(|&(scope, policy, changed)| {
                let Some(space) = scope else { return true };
                if changes.for_space(space).presentation < Some(policy)
                    || !self.active_spaces.contains(&space)
                    || self.space_state.screen_by_space(space).is_none()
                {
                    return true;
                }
                changes.space(space).layout_changed |= changed;
                false
            });
        } else if !dragging && self.pending_space_change.is_none() {
            for (space, policy, changed) in self.layout_manager.deferred_layouts.drain(..) {
                changes.arrange(space, policy).layout_changed |= changed;
            }
        }
        let publish_stacks = !self.channels.event_broadcaster.is_closed();
        let tabs_enabled = self.config.settings.ui.stack_line.enabled;
        let collect_groups =
            publish_stacks || (tabs_enabled && self.channels.stack_line_tx.is_some());
        let screens = &self.space_state.screens;
        let physical_bounds =
            |screen| self.layout_manager.parking_occluders.physical_bounds(screen);
        let inline_frames;
        let extra_frames;
        let all_screen_frames = match screens.as_slice() {
            [] => &[],
            [screen] => {
                inline_frames = [physical_bounds(screen), CGRect::ZERO];
                &inline_frames[..1]
            }
            [left, right] => {
                inline_frames = [physical_bounds(left), physical_bounds(right)];
                &inline_frames[..]
            }
            _ => {
                extra_frames = screens.iter().map(physical_bounds).collect::<Vec<_>>();
                &extra_frames[..]
            }
        };
        let has_windows = self.windows.tracked_window_count() != 0;
        let mut any_frame_changed = false;
        let skip_wid = self.drag_manager.actor.source().map(|source| source.window);
        let mut inline = [None, None];
        let mut rest = Vec::new();

        for (screen, &physical) in screens.iter().zip(all_screen_frames) {
            let (Some(space), frame) = (screen.space, screen.frame) else {
                continue;
            };
            let change = changes.for_space(space);
            let Some(mut presentation) = change.presentation else {
                continue;
            };
            if !self.is_space_active(space) {
                continue;
            }
            if self.workspace_switch_manager.active_workspace_switch == Some(space)
                && matches!(presentation, Presentation::Animated | Presentation::Resize)
            {
                presentation = Presentation::Instant;
            }
            if self.focus.covers(space)
                || changes
                    .overview_activation
                    .is_some_and(|(destination, ..)| destination == space)
            {
                presentation = presentation.max(Presentation::Instant);
            }
            // Fullscreen is a resize. Keep scrolling pans animated independently
            // without rewriting the global config or replaying a stale frame.
            if presentation == Presentation::Animated
                && !self.config.settings.animate
                && self.layout_manager.layout_engine.scrolling_fullscreen_transition(space)
            {
                presentation = Presentation::Instant;
            }
            let mut update = CalculatedLayout {
                space,
                presentation,
                bounds: None,
                frames: Vec::new(),
                groups: Vec::new(),
                change,
                placed: 0,
            };
            let mut parked = Vec::new();
            if has_windows {
                let finish_scrolling = presentation != Presentation::Animated
                    || !AnimationManager::should_animate(self, space);
                let layout = &mut self.layout_manager;
                let windows = &self.windows;
                let display_uuid = screen.display_uuid_opt();
                let gaps = self
                    .config
                    .settings
                    .layout
                    .gaps
                    .effective_for_screen(display_uuid, screen.is_builtin);
                // Accepted topology owns display information. Geometry uses it without
                // refreshing the engine's display mapping on every frame commit.
                #[cfg(test)]
                self.layout_calculations.push(space);
                trace!(?space, ?presentation, "Calculating reactor layout");
                let parking = crate::model::HiddenWindowPlacement::parking_bounds(physical, frame);
                let mut frames = layout.layout_engine.calculate_layout_with_groups(
                    &self.windows,
                    space,
                    frame,
                    &gaps,
                    self.config.settings.ui.stack_line.reserve(),
                    |wid| self.windows.window(wid).map(|w| w.frame_monotonic),
                    parking,
                    all_screen_frames,
                    collect_groups.then_some(&mut update.groups),
                    finish_scrolling,
                    |wid, location, target| {
                        if Some(wid) == skip_wid
                            || !windows.can_place_window(wid)
                            || !windows
                                .record(wid)
                                .is_some_and(|record| record.pending_transfer().is_none())
                        {
                            return;
                        }
                        parked.push((wid, location, target.round()));
                    },
                );
                let engine = &layout.layout_engine;
                let bounds =
                    (engine.active_layout_mode_at(space) == LayoutMode::Scrolling).then(|| {
                        ScrollingDisplayBounds::for_screen(frame, screens.iter().map(|s| s.frame))
                    });
                if let Some(bounds) = bounds
                    && let Some(workspace) = engine.workspaces().active_workspace(space)
                {
                    for (window, frame) in &mut frames {
                        if self.windows.workspace_for_window(*window) == Some(workspace)
                            && !engine.is_window_floating(*window)
                        {
                            *frame = bounds.apply(*frame);
                        }
                    }
                }
                update.frames = frames;
                update.bounds = bounds;
            }
            self.layout_manager
                .parking_occluders
                .reconcile(screen, space, parked, &self.windows);
            if let Some(slot) = inline.iter_mut().find(|slot| slot.is_none()) {
                *slot = Some(update);
            } else {
                rest.push(update);
            }
        }

        // All spaces have sampled the same reconciled frames. Install native
        // placements before delivering any ordinary layout, including on the source.
        for (window, target, fallback) in changes.tiled_transfers() {
            let Some(update) = inline
                .iter_mut()
                .flatten()
                .chain(&mut rest)
                .find(|layout| layout.space == target)
            else {
                continue;
            };
            if !self
                .windows
                .record(window)
                .and_then(|record| record.pending_transfer())
                .is_some_and(|operation| operation.requested_space == target)
                || self.assigned_space_for_window_id(window) != Some(target)
            {
                continue;
            }
            // An intervening switch may have parked this window. Place it on
            // its physical display first, then apply its separate parking frame.
            let active = self
                .layout_manager
                .layout_engine
                .workspaces()
                .is_window_in_active_workspace(&self.windows, target, window);
            let tile = active
                .then(|| update.frames.iter().position(|(wid, _)| *wid == window))
                .flatten();
            let frame = tile.map(|idx| update.frames[idx].1.round()).or(fallback);
            let bounds = tile.and(update.bounds);
            if self.send_transfer_frame(window, target, frame, true, bounds) {
                any_frame_changed = true;
                if let Some(idx) = tile {
                    // Keep the complete projection for IPC while excluding the
                    // already submitted tile even from a forced frame pass.
                    update.frames.swap(update.placed, idx);
                    update.placed += 1;
                }
            }
        }
        let mut occluded = Vec::new();
        for update in inline.iter_mut().flatten().chain(&mut rest) {
            if update.frames.is_empty() {
                continue;
            }
            let changed = AnimationManager::apply_layout_with_occluded(
                self,
                update.space,
                &update.frames[update.placed..],
                update.presentation,
                skip_wid,
                update.bounds,
                &mut occluded,
            );
            any_frame_changed |= changed;
            update.change.layout_changed |= changed && update.presentation != Presentation::Force;
        }
        // Raising a window hidden behind the focused one would flash it in front.
        if !occluded.is_empty()
            && let Some(focus) = &mut changes.focus
            && let Some((focused, _)) = focus.focus_window
        {
            for batch in &mut focus.raise_windows {
                batch.retain(|wid| !occluded.contains(&(focused, *wid)));
            }
            focus.raise_windows.retain(|batch| !batch.is_empty());
        }

        let active_space = publish_stacks.then(|| self.workspace_command_space()).flatten();
        for CalculatedLayout {
            space,
            frames: layout,
            groups,
            change,
            ..
        } in inline.into_iter().flatten().chain(rest)
        {
            self.publish_space_changes(space, change);
            let stack_line = self.channels.stack_line_tx.as_ref().filter(|_| tabs_enabled);
            let stack_has_fullscreen = (stack_line.is_some() || !groups.is_empty())
                && self
                    .layout_manager
                    .layout_engine
                    .active_workspace_for_space_has_fullscreen(space);
            let active_workspace_for_space_has_fullscreen =
                active_space == Some(space) && stack_has_fullscreen;
            if let Some(tx) = stack_line {
                self.publish_stack_tabs(tx, space, &groups, stack_has_fullscreen, false);
            }

            if !groups.is_empty()
                && !self.channels.event_broadcaster.is_closed()
                && let Some(workspace_id) =
                    self.layout_manager.layout_engine.workspaces().active_workspace(space)
            {
                let workspace_index =
                    self.layout_manager.layout_engine.workspaces().active_workspace_idx(space);
                let workspace_name = self
                    .layout_manager
                    .layout_engine
                    .workspace_name(space, workspace_id)
                    .unwrap_or_else(|| format!("Workspace {:?}", workspace_id));

                let stacks: Vec<StackInfo> = groups
                    .iter()
                    .map(|g| {
                        // Clients have always received vertical stacks bottom to top.
                        let mut windows: Vec<_> =
                            g.window_ids.iter().map(WindowId::to_debug_string).collect();
                        let mut selected_index = g.selected_index;
                        if g.container_kind == crate::layout_engine::LayoutKind::VerticalStack {
                            windows.reverse();
                            selected_index =
                                windows.len().saturating_sub(1).saturating_sub(selected_index);
                        }
                        StackInfo {
                            total_count: g.total_count,
                            container_kind: g.container_kind,
                            selected_index,
                            windows,
                        }
                    })
                    .collect();

                let event = BroadcastEvent::StacksChanged {
                    workspace_id: workspace_id.protocol_id(),
                    workspace_index,
                    workspace_name,
                    stacks,
                    active_workspace_has_fullscreen: active_workspace_for_space_has_fullscreen,
                    space_id: space.get(),
                    display_uuid: self.display_uuid_for_space(space),
                };
                self.publish(event);
            }

            if change.layout_changed {
                self.broadcast_layout_state_changed(
                    space,
                    rift_protocol::EventKind::LayoutChanged,
                    Some(&layout),
                );
            }
            if changes.selection_changed == Some(space) {
                self.broadcast_layout_state_changed(
                    space,
                    rift_protocol::EventKind::SelectionChanged,
                    Some(&layout),
                );
                changes.selection_changed = None;
            }
            if let Some(window) = changes.focus_warp
                && changes.display_warp.is_none()
                && let Some((target, warp)) =
                    changes.focus.as_mut().and_then(|plan| plan.focus_window.as_mut())
                && *target == window
                && let Some((_, frame)) = layout.iter().find(|(wid, _)| *wid == window)
            {
                changes.focus_warp = None;
                if self.screen_for_point(frame.mid()).is_some() {
                    *warp = Some(frame.mid());
                }
            }
        }

        Some(any_frame_changed)
    }
}
