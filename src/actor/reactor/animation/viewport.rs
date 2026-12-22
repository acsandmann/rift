//! Scrolling layout viewport presentation.
//!
//! Kept isolated from tiling transitions so scrolling gestures, camera springs,
//! and multi-display bounds retain their own lifecycle and window state.

use std::sync::Arc;
use std::time::{Duration, Instant};

use objc2_core_foundation::{CGPoint, CGRect};
use parking_lot::Mutex;

use super::{
    Frame, FrameBatch, Message, PresenterControl, animation_interval, stage_viewport_windows,
};
use crate::actor::app::{AppThreadHandle, FrameSource, Request, WindowId};
use crate::actor::gesture::{Context, Control};
use crate::actor::reactor::managers::ScrollingDisplayBounds;
use crate::actor::reactor::{Reactor, TransactionId};
use crate::common::collections::HashSet;
use crate::layout_engine::systems::scrolling::{
    CameraSpring, PresentedViewport, ViewportPresentation,
};
use crate::layout_engine::{LayoutId, LayoutSystem, LayoutSystemKind, VirtualWorkspaceId};
use crate::model::tx_store::WindowTxStore;
use crate::sys::geometry::SameAs;
use crate::sys::screen::SpaceId;
use crate::sys::window_server::WindowServerId;

#[derive(Clone, Debug)]
pub(in crate::actor::reactor) struct CameraIdentity {
    pub space: SpaceId,
    pub workspace: VirtualWorkspaceId,
    pub layout: LayoutId,
}

#[derive(Debug)]
pub(in crate::actor::reactor) struct ViewportHandle {
    pub identity: CameraIdentity,
    // Headless execution uses the same renderer without a presenter thread.
    pub state: Arc<Mutex<PresentedCamera>>,
    windows: Vec<WindowId>,
    pub headless: Option<CameraAnimation>,
}

#[derive(Debug)]
pub(in crate::actor::reactor) struct PresentedCamera {
    pub(super) viewport: PresentedViewport,
    pub(super) gesture: Option<(f64, Duration)>,
    pub(super) active: bool,
    pub(super) stopped: bool,
}

#[derive(Debug)]
pub struct CameraAnimation {
    pub(in crate::actor::reactor) presentation: ViewportPresentation,
    pub(super) windows: Vec<ViewportWindow>,
    // The scale converts normalized spring tolerance to the largest pixel offset.
    pub(super) movement: Option<(CameraSpring, f64)>,
    pub(in crate::actor::reactor) gesture: Option<(Context, Control, f64, Duration)>,
    pub(in crate::actor::reactor) active: bool,
    pub(super) identity: CameraIdentity,
    pub(super) events: Option<crate::actor::reactor::Sender>,
    pub(super) state: Arc<Mutex<PresentedCamera>>,
    pub(super) display: u32,
    pub(super) animate: bool,
    pub(super) scale: f64,
    pub(super) store: WindowTxStore,
    pub(super) interval: Duration,
    pub(super) next_sample: Option<Instant>,
    pub(super) bound: Option<ScrollingDisplayBounds>,
}

#[derive(Debug)]
pub(super) struct ViewportWindow {
    pub(super) handle: AppThreadHandle,
    pub(super) wid: WindowId,
    pub(super) wsid: Option<WindowServerId>,
    // Viewport motion translates the prepared world frame in `to`; `frame` is
    // always the last publication.
    pub(super) from: CGRect,
    pub(super) to: CGRect,
    pub(super) frame: CGRect,
    pub(super) move_from: CGPoint,
    pub(super) txid: TransactionId,
    pub(super) fixed: bool,
    pub(super) leased: bool,
    pub(super) announced: bool,
}

#[derive(Clone, Copy)]
pub(super) struct ViewportSample<'a> {
    presentation: &'a ViewportPresentation,
    offset: f64,
    scale: f64,
    bound: Option<ScrollingDisplayBounds>,
    movement: f64,
}

impl ViewportWindow {
    fn begin(&mut self, immediate_target: Option<CGRect>) {
        // Reconcile size at the semantic boundary. Subsequent scrolling samples
        // move the accepted AX size without reading or resizing on display ticks.
        if self.handle.constrains_scrolling() && !self.from.size.same_as(self.to.size) {
            let _ = self.handle.send(Request::set_window_frame(
                self.wid,
                immediate_target.unwrap_or_else(|| CGRect::new(self.from.origin, self.to.size)),
                self.txid,
                true,
            ));
        }
        if !std::mem::replace(&mut self.leased, true) {
            let _ = self.handle.send(Request::BeginWindowAnimation(
                self.wid,
                FrameSource::Viewport,
                Default::default(),
            ));
        }
    }

    fn end(&mut self) {
        if std::mem::replace(&mut self.leased, false) {
            let _ = self.handle.send(Request::EndWindowAnimation(self.wid, Default::default()));
        }
    }

    pub(super) fn cancel(&mut self, store: Option<&WindowTxStore>) {
        self.leased = false;
        self.handle.cancel_window_animation(self.wid);
        if let Some(store) = store
            && let Some(wsid) = self.wsid
        {
            store.clear_target_if_current(&wsid, self.txid);
        }
    }

    pub(super) fn sample(&mut self, sample: ViewportSample<'_>) -> Option<Frame> {
        if self.fixed && self.announced {
            return None;
        }
        let frame =
            sample
                .presentation
                .frame_at_offset(self.to, self.fixed, sample.scale, sample.offset);
        let mut frame = sample.bound.map_or(frame, |bounds| bounds.apply(frame));
        frame.origin.x += self.move_from.x * sample.movement;
        frame.origin.y += self.move_from.y * sample.movement;
        let set_size = !frame.size.same_as(self.frame.size);
        let force = !self.announced;
        let changed = frame != self.frame || force;
        self.frame = frame;
        self.announced = true;
        changed.then_some((self.wid, frame, set_size, self.txid, FrameSource::Viewport))
    }
}

impl CameraAnimation {
    pub(in crate::actor::reactor) fn sample(&mut self, now: Instant) {
        let mut frames = FrameBatch::default();
        self.sample_into(now, &mut frames);
        frames.flush();
        if !self.active {
            self.end();
        }
    }

    pub(super) fn sample_into(&mut self, now: Instant, frames: &mut FrameBatch) {
        let scale = self.scale;
        if self.state.lock().stopped {
            self.stop();
        }
        if !self.active {
            return;
        }
        if let Some((context, control, total, time)) = &mut self.gesture {
            if !control.valid(context.epoch) {
                self.stop();
                return;
            }
            if let Some(motion) = control.latest(context.session)
                && motion.timestamp > *time
            {
                self.presentation.update(motion.total_x - *total, motion.timestamp);
                *total = motion.total_x;
                *time = motion.timestamp;
            }
        }
        let ongoing = self.presentation.sample(now, scale);
        let movement = self.movement.as_mut().map_or(0.0, |(spring, distance)| {
            if spring.sample(now, scale * *distance) {
                0.0
            } else {
                spring.current()
            }
        });
        if movement == 0.0 {
            self.movement = None;
        }
        stage_viewport_windows(
            &mut self.windows,
            ViewportSample {
                presentation: &self.presentation,
                offset: self.presentation.offset(),
                scale,
                bound: self.bound,
                movement,
            },
            frames,
        );
        self.active = ongoing || self.movement.is_some();
        self.publish_state(now);
    }

    pub(super) fn publish_state(&self, now: Instant) {
        let mut state = self.state.lock();
        state.viewport = self.presentation.snapshot(now);
        state.gesture = self.gesture.as_ref().map(|(_, _, total, time)| (*total, *time));
        state.active = self.active;
    }

    pub(super) fn replace(&mut self, mut previous: Option<Self>) {
        if let Some(old) = &mut previous
            && (old.identity.workspace, old.identity.layout)
                != (self.identity.workspace, self.identity.layout)
        {
            old.stop();
            previous = None;
        }
        let now = Instant::now();
        if self.animate && self.gesture.is_none() && !self.presentation.animated() {
            let (from, velocity) = if let Some(old) = &previous {
                let (from, velocity) = old.presentation.position_velocity(now);
                // Continue in the semantic viewport's rebased coordinates.
                (
                    from + self.presentation.offset() - old.presentation.offset(),
                    velocity,
                )
            } else {
                // Native frames can be clamped after parking. The viewport
                // retains its own starting position when a target changes.
                (self.presentation.offset(), 0.0)
            };
            self.presentation.retarget(from, velocity, now);
        }
        if let Some(mut old) = previous {
            for window in &mut self.windows {
                if let Some(old) = old.windows.iter().find(|old| old.wid == window.wid) {
                    window.frame = old.frame;
                    window.leased = old.leased;
                }
            }
            old.windows.retain(|old| !self.windows.iter().any(|new| new.wid == old.wid));
            old.stop();
        }
        // Retired cameras start from the retained presenter publication.
        for window in &mut self.windows {
            if self.animate && !window.fixed {
                let frame = self.presentation.frame_at_offset(
                    window.to,
                    window.fixed,
                    self.scale,
                    self.presentation.offset(),
                );
                let frame = self.bound.map_or(frame, |bounds| bounds.apply(frame));
                window.move_from = CGPoint::new(
                    window.frame.origin.x - frame.origin.x,
                    window.frame.origin.y - frame.origin.y,
                );
            }
        }
        let distance = self.windows.iter().fold(0.0_f64, |distance, window| {
            distance.max(window.move_from.x.abs()).max(window.move_from.y.abs())
        });
        self.movement = (distance > 0.25 / self.scale)
            .then(|| (CameraSpring::new(1.0, 0.0, 0.0, now), distance));
    }

    pub(super) fn begin(&mut self) {
        self.windows.sort_unstable_by_key(|w| w.wid.pid);
        let semantic = self.gesture.is_none() && !self.presentation.gesturing();
        for window in &mut self.windows {
            window.announced = false;
            let target = semantic.then(|| {
                let frame = self.presentation.target_frame(window.to, window.fixed, self.scale);
                self.bound.map_or(frame, |bounds| bounds.apply(frame))
            });
            window.txid = window
                .wsid
                .map_or_else(TransactionId::default, |wsid| self.store.begin(wsid, target));
            // Growing at the old origin can push a visible window past the display
            // edge and trigger parking before the first sample places it.
            // Fixed fullscreen windows never interpolate with the camera.
            window.begin(target.filter(|_| !self.animate || window.fixed));
        }
    }

    pub(super) fn cancel_windows(&mut self, windows: &[WindowId]) {
        self.windows.retain_mut(|window| {
            if windows.binary_search(&window.wid).is_ok() {
                window.cancel(Some(&self.store));
                false
            } else {
                true
            }
        });
        if self.windows.is_empty() {
            self.active = false;
        }
    }

    pub(super) fn end(&mut self) {
        self.active = false;
        for window in &mut self.windows {
            window.end();
        }
    }

    pub(in crate::actor::reactor) fn stop(&mut self) {
        if std::mem::replace(&mut self.active, false) {
            for window in &mut self.windows {
                window.cancel(Some(&self.store));
            }
        }
    }

    pub(super) fn publish_into(&self, shared: &mut PresenterControl, initialize: bool) {
        for w in &self.windows {
            let (handle, frame) =
                shared.frames.entry(w.wid).or_insert_with(|| (w.handle.clone(), w.frame));
            *frame = w.frame;
            if initialize {
                *handle = w.handle.clone();
            }
        }
    }
}

impl Reactor {
    pub(in crate::actor::reactor) fn cancel_window_presentations(
        &mut self,
        windows: Vec<WindowId>,
    ) {
        if windows.is_empty() {
            return;
        }
        self.cancel_window_frame_writes(windows);
        self.commit_presentations();
    }

    pub(in crate::actor::reactor) fn cancel_window_frame_writes(
        &mut self,
        mut windows: Vec<WindowId>,
    ) {
        windows.sort_unstable();
        let mut frames = Vec::new();
        for camera in self.presentations.values_mut() {
            if let Some(state) = &mut camera.headless {
                frames.extend(
                    state
                        .windows
                        .iter()
                        .filter(|w| windows.binary_search(&w.wid).is_ok())
                        .map(|w| (w.wid, w.frame)),
                );
                state.cancel_windows(&windows);
                state.publish_state(Instant::now());
            }
        }
        if let Some(tx) = &self.animation_tx {
            frames.extend(tx.cancel(windows));
        }
        for (wid, frame) in frames {
            if let Some(window) = self.windows.window_mut(wid) {
                window.frame_monotonic = frame;
                if let Some(wsid) = window.info.sys_id {
                    self.window_tx_store.clear_target(&wsid);
                }
            }
        }
    }

    pub(in crate::actor::reactor) fn commit_presentations(&mut self) {
        if self.refreshes_blocked() {
            return;
        }
        let control = self.animation_tx.as_ref().map(|tx| tx.control.clone());
        let control = control.as_ref().map(|c| c.lock());
        let mut completed = Vec::new();
        for (space, camera) in &self.presentations {
            let state = camera.state.lock();
            let identity = &camera.identity;
            if let Some(ws) = self
                .layout_manager
                .layout_engine
                .workspaces_mut()
                .workspaces
                .get_mut(identity.workspace)
                && let LayoutSystemKind::Scrolling(system) = &mut ws.layout_system
            {
                system.commit_presented_viewport(identity.layout, &state.viewport);
            }
            for &wid in &camera.windows {
                let frame = if let Some(control) = &control {
                    control.frames.get(&wid).map(|(_, frame)| *frame)
                } else {
                    camera
                        .headless
                        .as_ref()
                        .and_then(|c| c.windows.iter().find(|w| w.wid == wid))
                        .map(|w| w.frame)
                };
                if let Some(frame) = frame
                    && let Some(model) = self.windows.window_mut(wid)
                {
                    model.frame_monotonic = frame;
                }
            }
            if let Some(session) = &mut self.viewport_gesture
                && session.workspace == identity.workspace
                && session.layout == identity.layout
                && let Some((total, time)) = state.gesture
            {
                session.applied = total;
                session.timestamp = time;
            }
            if !state.active {
                completed.push(*space);
            }
        }
        for space in completed {
            self.presentations.remove(&space);
            if self
                .viewport_gesture
                .as_ref()
                .is_some_and(|s| s.released && s.context.space == space)
            {
                self.retire_viewport_session();
            }
        }
    }

    pub(in crate::actor::reactor) fn stop_camera(&mut self, space: SpaceId) {
        if let Some(mut camera) = self.presentations.remove(&space) {
            camera.state.lock().stopped = true;
            let frames = if let Some(headless) = &mut camera.headless {
                let frames = headless.windows.iter().map(|w| (w.wid, w.frame)).collect();
                headless.stop();
                frames
            } else if let Some(tx) = &self.animation_tx {
                tx.cancel(camera.windows)
            } else {
                Vec::new()
            };
            for (wid, frame) in frames {
                if let Some(window) = self.windows.window_mut(wid) {
                    window.frame_monotonic = frame;
                    if let Some(wsid) = window.info.sys_id {
                        self.window_tx_store.clear_target(&wsid);
                    }
                }
            }
            if let Some(tx) = &self.animation_tx {
                let _ = tx.send(Message::StopCamera(space));
            }
        }
    }

    pub(in crate::actor::reactor) fn retire_presentations(&mut self) {
        let invalid: Vec<_> = self.presentations.iter().filter_map(|(space, camera)| {
            let valid = self.layout_manager.layout_engine.workspaces().active_layout_for_space(*space)
                == Some((camera.identity.workspace, camera.identity.layout))
                && self.active_spaces.contains(space)
                && self.space_state.screen_by_space(*space).is_some()
                && self.layout_manager.layout_engine.workspaces().workspaces.get(camera.identity.workspace)
                    .is_some_and(|ws| matches!(&ws.layout_system, LayoutSystemKind::Scrolling(system) if system.contains_layout(camera.identity.layout)))
                && matches!(self.mission_control_state, crate::actor::reactor::MissionControlState::Inactive);
            (!valid).then_some(*space)
        }).collect();
        for space in invalid {
            self.stop_camera(space);
        }
    }

    pub(in crate::actor::reactor) fn present_camera(
        &mut self,
        space: SpaceId,
        animate: bool,
        gesture: Option<(Context, Control, f64, Duration)>,
        skip: Option<WindowId>,
        bound: Option<ScrollingDisplayBounds>,
    ) -> Option<HashSet<WindowId>> {
        if self.animation_tx.is_none() && gesture.is_none() && self.viewport_gesture.is_none() {
            return None;
        }
        let screen = self.space_state.screen_by_space(space)?;
        let display = screen.id.as_u32();
        let scale = screen.backing_scale;
        let (workspace, layout) =
            self.layout_manager.layout_engine.workspaces().active_layout_for_space(space)?;
        let LayoutSystemKind::Scrolling(system) =
            &self.layout_manager.layout_engine.workspaces()[workspace].layout_system
        else {
            return None;
        };
        let (mut presentation, frames) = system.presentation(layout)?;
        let has_fullscreen_transition = system.has_fullscreen_transition(layout);
        // Project the geometry before taking the presenter lock.
        let frames: Vec<_> = frames.collect();
        let gesture = gesture.or_else(|| {
            self.viewport_gesture
                .as_ref()
                .filter(|s| {
                    presentation.gesturing()
                        && !s.released
                        && s.workspace == workspace
                        && s.layout == layout
                })
                .map(|s| (s.context.clone(), s.control.clone(), s.applied, s.timestamp))
        });
        let now = Instant::now();
        let control = self.animation_tx.as_ref().map(|tx| tx.control.lock());
        let semantic = gesture.is_none() && !presentation.gesturing();
        let fullscreen_transition = animate
            && semantic
            && (has_fullscreen_transition
                || frames.iter().any(|&(wid, base_frame, fixed)| {
                    fixed
                        && Some(wid) != skip
                        && self.windows.window(wid).is_some_and(|window| {
                            let current = control.as_ref().map_or(window.frame_monotonic, |c| {
                                c.frame(wid, window.frame_monotonic)
                            });
                            let target = presentation.target_frame(base_frame, fixed, scale);
                            let target = bound.map_or(target, |bounds| bounds.apply(target));
                            !current.same_as(target)
                        })
                }));
        if fullscreen_transition {
            drop(control);
            if let Some(ws) =
                self.layout_manager.layout_engine.workspaces_mut().workspaces.get_mut(workspace)
                && let LayoutSystemKind::Scrolling(system) = &mut ws.layout_system
            {
                system.finish_viewport(layout);
            }
            self.stop_camera(space);
            return None;
        }
        let previous = self.presentations.remove(&space).and_then(|p| p.headless);
        let mut covered = HashSet::default();
        let windows = frames
            .into_iter()
            .filter_map(|(wid, base_frame, fixed)| {
                if Some(wid) == skip || (animate && semantic && fixed) {
                    return None;
                }
                let window = self.windows.window(wid)?;
                if semantic
                    && let Some(wsid) = window.info.sys_id
                    && let Some(write) = self.window_tx_store.get(&wsid)
                {
                    if write.needs_full_retry() {
                        return None;
                    }
                    let target = presentation.target_frame(base_frame, fixed, scale);
                    let target = bound.map_or(target, |bounds| bounds.apply(target));
                    if control.as_ref().is_none_or(|control| !control.frames.contains_key(&wid))
                        && write.refused(target, window.frame_monotonic)
                    {
                        covered.insert(wid);
                        return None;
                    }
                }
                let app = self.apps.get(&wid.pid)?;
                let frame = control.as_ref().map_or(window.frame_monotonic, |control| {
                    control.frame(wid, window.frame_monotonic)
                });
                Some(ViewportWindow {
                    handle: app.handle.with_scrolling_bounds(bound),
                    wid,
                    wsid: window.info.sys_id,
                    from: frame,
                    to: base_frame,
                    fixed,
                    announced: false,
                    leased: false,
                    frame,
                    move_from: CGPoint::ZERO,
                    txid: TransactionId::default(),
                })
            })
            .collect();
        drop(control);
        if !animate {
            presentation.finish();
        }
        let identity = CameraIdentity { space, workspace, layout };
        let state = Arc::new(Mutex::new(PresentedCamera {
            viewport: presentation.snapshot(now),
            gesture: None,
            active: true,
            stopped: false,
        }));
        let mut next = CameraAnimation {
            presentation,
            movement: None,
            windows,
            gesture,
            active: true,
            identity: identity.clone(),
            events: self.channels.events_tx.clone(),
            state: state.clone(),
            display,
            animate,
            scale,
            store: self.window_tx_store.clone(),
            interval: animation_interval(self.config.settings.animation_fps),
            next_sample: None,
            bound,
        };
        let previous_was_absent = previous.is_none();
        if !previous_was_absent {
            next.replace(previous);
        }
        covered.extend(next.windows.iter().map(|w| w.wid));
        let ids = next.windows.iter().map(|w| w.wid).collect();
        self.presentations.insert(space, ViewportHandle {
            identity,
            state,
            windows: ids,
            headless: None,
        });
        if let Some(tx) = &self.animation_tx {
            let _ = tx.send(Message::Camera(Box::new(next)));
        } else {
            if previous_was_absent {
                next.replace(None);
            }
            next.begin();
            next.sample(now);
            self.presentations.get_mut(&space).unwrap().headless = Some(next);
            self.commit_presentations();
        }
        Some(covered)
    }
}

pub(in crate::actor::reactor) fn scrolling_bounds(
    reactor: &Reactor,
    space: SpaceId,
) -> Option<ScrollingDisplayBounds> {
    if reactor.layout_manager.layout_engine.active_layout_mode_at(space)
        != crate::common::config::LayoutMode::Scrolling
    {
        return None;
    }
    let screen = reactor.space_state.screen_by_space(space)?;
    ScrollingDisplayBounds::for_screen(
        screen.frame,
        reactor.space_state.screens.iter().map(|s| s.frame),
    )
}
