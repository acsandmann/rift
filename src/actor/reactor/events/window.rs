use objc2_core_foundation::CGRect;

use super::super::*;
use crate::sys::event::MouseState;

#[derive(Debug)]
pub(in crate::actor::reactor) struct FrameChange {
    pub window: WindowId,
    pub new_frame: CGRect,
    pub old_space: Option<SpaceId>,
    pub new_space: Option<SpaceId>,
    pub active_resize_space: Option<SpaceId>,
    pub assigned_space: Option<SpaceId>,
}

pub fn frame_change_needs_layout(
    windows: &mut WindowStore,
    transactions: &WindowTxStore,
    wid: WindowId,
    new_frame: CGRect,
    last_seen: Option<TransactionId>,
    requested: bool,
    mouse_state: &mut Option<MouseState>,
) -> bool {
    let Some(window) = windows.window_mut(wid) else {
        return false;
    };
    let server = window.info.sys_id;
    let record = server.and_then(|server| transactions.get(&server));

    if requested {
        if let (Some(seen), Some(record)) = (last_seen, record)
            && seen != record.txid
        {
            return false;
        }
        if let Some(server) = server {
            if let Some(seen) = last_seen {
                transactions.acknowledge(server, seen, new_frame);
            } else {
                transactions.clear_target(&server);
            }
        }
        window.frame_monotonic = new_frame;
        return false;
    }

    if window.frame_monotonic.same_as(new_frame) {
        return false;
    }
    mouse_state.get_or_insert_with(crate::sys::event::get_mouse_state);
    if let Some(record) = record
        && let Some(target) = record.target()
    {
        if new_frame.same_as(target) {
            window.frame_monotonic = new_frame;
            return false;
        }
        if *mouse_state != Some(MouseState::Down) && last_seen.is_some() {
            // Native notifications can describe an intermediate AX frame. Only
            // the app's readback completes a write.
            if last_seen == Some(record.txid) {
                window.frame_monotonic = new_frame;
            }
            return false;
        }
    }
    if let Some(server) = server {
        transactions.clear_target(&server);
    }
    true
}

impl Reactor {
    pub(in crate::actor::reactor) fn observe_parked_frame(
        &mut self,
        wid: WindowId,
        frame: CGRect,
        last_seen: Option<TransactionId>,
        requested: bool,
    ) -> bool {
        let Some(server) = self.windows.window(wid).and_then(|w| w.info.sys_id) else {
            return false;
        };
        let Some(space) = self.hidden_assigned_space_for_server_id(server) else {
            return false;
        };
        let Some(screen) = self.space_state.screen_by_space(space) else {
            return false;
        };
        if !self.windows.can_place_window(wid)
            || self.windows.record(wid).is_some_and(|r| r.pending_transfer().is_some())
            || self.window_tx_store.get(&server).is_some_and(|write| match last_seen {
                Some(seen) => seen != write.txid,
                None => !requested && write.target().is_some(),
            })
        {
            return false;
        }
        self.layout_manager.parking_occluders.observe(
            screen,
            space,
            wid,
            server,
            frame,
            &self.windows,
        )
    }

    /// Writes a park once more when the app's readback leaves the window
    /// visible. Some apps accept only part of a park, and a settled readback
    /// would otherwise keep every later layout from writing the same target. A second refusal stays settled, so an app cannot drive
    /// a loop.
    pub(in crate::actor::reactor) fn retry_refused_park(
        &mut self,
        changes: &mut Changes,
        wid: WindowId,
        frame: CGRect,
        last_seen: Option<TransactionId>,
    ) {
        let Some(server) = self.windows.window(wid).and_then(|w| w.info.sys_id) else {
            return;
        };
        let Some(write) = self.window_tx_store.get(&server) else {
            return;
        };
        let Some(target) = write.target().filter(|_| last_seen == Some(write.txid)) else {
            return;
        };
        let Some(space) = self.hidden_assigned_space_for_server_id(server) else {
            return;
        };
        let Some(screen) = self.space_state.screen_by_space(space) else {
            return;
        };
        let occluders = &self.layout_manager.parking_occluders;
        // The bounds the layout engine parked against.
        let parking = crate::model::HiddenWindowPlacement::parking_bounds(
            occluders.physical_bounds(screen),
            screen.frame,
        );
        let screens = self
            .space_state
            .screens
            .iter()
            .map(|screen| occluders.physical_bounds(screen))
            .collect::<Vec<_>>();
        // AppKit and WindowServer can disagree after AX moves a window beyond a display edge.
        let frame = crate::sys::window_server::get_window_frame(server).unwrap_or(frame);
        if crate::model::HiddenWindowPlacement::is_hidden(parking, frame, &screens)
            || !self.layout_manager.parking_occluders.claim_retry(screen, space, wid, target)
        {
            return;
        }
        debug!(
            ?wid,
            ?frame,
            ?target,
            "Parked window left visible; writing it again"
        );
        self.window_tx_store.fail(server, write.txid);
        changes.arrange(Some(space), Presentation::Animated);
    }

    pub(in crate::actor::reactor) fn reconcile_drag_resize(
        &mut self,
        changes: &mut Changes,
        wid: WindowId,
        old_frame: CGRect,
        new_frame: CGRect,
    ) {
        let screens = self
            .space_state
            .screens
            .iter()
            .filter_map(|screen| Some((screen.space?, screen.frame, screen.display_uuid_owned())))
            .collect::<Vec<_>>();
        self.reconcile_layout_event(changes, LayoutEvent::WindowResized {
            wid,
            old_frame,
            new_frame,
            screens: screens.into(),
        });
    }

    pub(in crate::actor::reactor) fn handle_window_frame_changed(
        &mut self,
        changes: &mut Changes,
        change: FrameChange,
    ) {
        let FrameChange {
            window: wid,
            new_frame,
            old_space,
            new_space,
            active_resize_space,
            assigned_space,
        } = change;
        let Some(window) = self.windows.window(wid) else {
            return;
        };
        let server_id = window.info.sys_id;
        let old_frame = window.frame_monotonic;

        let active_space = new_space.filter(|space| self.is_space_active(*space));
        if active_space.is_none() && !old_space.is_some_and(|space| self.is_space_active(space)) {
            return;
        }
        if old_frame.same_as(new_frame) {
            return;
        }
        if let Some(window) = self.windows.window_mut(wid) {
            window.frame_monotonic = new_frame;
        }
        let update_native_space = |windows: &mut WindowStore| {
            if let Some(server) = server_id {
                match new_space {
                    Some(space) => _ = windows.observe_native_space(server, space, true),
                    None => windows.set_window_server_space(server, None),
                }
            }
        };
        // The external owner has geometry authority; keep only native facts current.
        if self.windows.is_claimed(wid) {
            if old_space != new_space {
                update_native_space(&mut self.windows);
            }
            return;
        }
        // An adjusted acknowledgement of our own frame write is not a new native drag.
        if self.drag_manager.actor.kind().is_some_and(DragKind::is_modifier)
            && self.is_dragging_window(wid)
        {
            return;
        }
        self.windows.clear_floating_display_geometry(wid);
        // External moves as well as resizes are authoritative for floating layouts.
        // Requested frame acknowledgements have already been filtered by the classifier.
        if let Some(space) = assigned_space.or(old_space)
            && Some(space) == new_space
            && let Some(workspace) = self
                .layout_manager
                .layout_engine
                .workspaces()
                .workspace_for_window(&self.windows, space, wid)
            && self.layout_manager.layout_engine.is_window_floating(wid)
        {
            self.layout_manager
                .layout_engine
                .store_floating_position(workspace, wid, new_frame);
        }

        if self.drag_manager.actor.update_native(wid, new_frame) {
            self.drag_manager.sync_preview();
            if !old_frame.size.same_as(new_frame.size) && active_resize_space.is_some() {
                self.reconcile_drag_resize(changes, wid, old_frame, new_frame);
            }
        } else {
            for space in [assigned_space.or(old_space), new_space].into_iter().flatten() {
                changes.arrange(Some(space), Presentation::Animated);
            }

            if old_space == new_space {
                return;
            }
            update_native_space(&mut self.windows);
            if let Some(space) = active_space {
                self.reassign_window_to_authoritative_space(changes, wid, space, false);
            }
        }
    }
}
