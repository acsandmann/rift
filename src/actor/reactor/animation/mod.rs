mod transition;
mod viewport;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use objc2_app_kit::NSWorkspace;
use objc2_core_foundation::CGRect;
use parking_lot::Mutex;
use tracing::{debug, trace};
pub use transition::Animation;
use transition::{
    ActiveAnimation, DeferredState, DeferredWindow, TransitionSample, TransitionWindow,
};
pub use viewport::CameraAnimation;
pub(super) use viewport::{ViewportHandle, scrolling_bounds};
use viewport::{ViewportSample, ViewportWindow};

use super::managers::ScrollingDisplayBounds;
use super::{Presentation, TransactionId};
use crate::actor::app::{AppThreadHandle, FrameMode, FrameSource, Request, WindowId, pid_t};
use crate::actor::reactor::Reactor;
use crate::common::collections::{HashMap, HashSet};
use crate::sys::display_link::DisplayLink;
use crate::sys::geometry::{CGRectExt, Round, SameAs};
use crate::sys::power;
use crate::sys::screen::{ScreenInfo, SpaceId};

#[derive(Debug)]
pub struct AnimationSender {
    tx: Sender<Message>,
    control: Arc<Mutex<PresenterControl>>,
}
impl AnimationSender {
    pub fn channel() -> (Self, AnimationReceiver) {
        let (tx, commands) = crossbeam_channel::unbounded();
        let control = Arc::default();
        (
            Self {
                tx,
                control: Arc::clone(&control),
            },
            AnimationReceiver { commands, control },
        )
    }

    pub fn send(&self, message: Message) -> Result<(), crossbeam_channel::SendError<Message>> {
        match &message {
            Message::Replace(animation) => {
                trace!(
                    display = animation.display,
                    count = animation.windows.len(),
                    "Submitting frame animation"
                );
            }
            Message::Camera(camera) => {
                trace!(
                    display = camera.display,
                    count = camera.windows.len(),
                    "Submitting camera frames"
                );
            }
            _ => {}
        }
        self.tx.send(message)
    }

    pub fn cancel(&self, windows: Vec<WindowId>) -> Vec<(WindowId, CGRect)> {
        let mut control = self.control.lock();
        let frames = windows
            .iter()
            .filter_map(|wid| {
                let (handle, frame) = control.frames.remove(wid)?;
                handle.cancel_window_animation(*wid);
                Some((*wid, frame))
            })
            .collect();
        control.cancelled.extend(windows.iter().copied());
        let _ = self.send(Message::Stop(windows));
        frames
    }
}

#[derive(Debug, Default)]
struct PresenterControl {
    frames: HashMap<WindowId, (AppThreadHandle, CGRect)>,
    cancelled: HashSet<WindowId>,
}
impl PresenterControl {
    fn frame(&self, wid: WindowId, fallback: CGRect) -> CGRect {
        self.frames.get(&wid).map_or(fallback, |(_, frame)| *frame)
    }
}

pub struct AnimationReceiver {
    pub(super) commands: Receiver<Message>,
    control: Arc<Mutex<PresenterControl>>,
}

#[derive(Debug)]
pub enum Message {
    Replace(Animation),
    Stop(Vec<WindowId>),
    Camera(Box<CameraAnimation>),
    StopCamera(SpaceId),
    Displays(Vec<u32>),
}

#[derive(Debug, Default)]
pub struct AnimationManager {
    motions: Vec<Motion>,
    refresh: Option<Duration>,
    frames: FrameBatch,
}

/// Display scheduling, cancellation and retirement are shared by both motion
/// policies. A display may present a scrolling viewport alongside unrelated
/// tiling transitions while keeping their internal state completely separate.
#[derive(Debug)]
enum Motion {
    Transition(ActiveAnimation),
    Viewport(CameraAnimation),
}

type Frame = (WindowId, CGRect, bool, TransactionId, FrameSource);

type BatchKey = (pid_t, bool);

fn batch_key(pid: pid_t, handle: &AppThreadHandle) -> BatchKey {
    (pid, handle.constrains_scrolling())
}

/// Reusable presenter-local batches: all motions on a display publish through
/// one lock/wake per application, and terminal leases follow that publication.
#[derive(Debug, Default)]
struct FrameBatch(HashMap<BatchKey, (AppThreadHandle, Vec<Frame>)>);
impl FrameBatch {
    fn extend(
        &mut self,
        handle: &AppThreadHandle,
        pid: pid_t,
        frames: impl Iterator<Item = Frame>,
    ) {
        if !handle.can_write_frames() {
            return;
        }
        let (actor, pending) = self
            .0
            .entry(batch_key(pid, handle))
            .or_insert_with(|| (handle.clone(), Vec::new()));
        if !actor.same_actor(handle) || !actor.can_write_frames() {
            *actor = handle.clone();
        }
        pending.extend(frames);
    }

    fn flush(&mut self) {
        for (handle, frames) in self.0.values_mut() {
            if !frames.is_empty() {
                handle.send_interactive_frames(frames.drain(..));
            }
        }
    }
}

fn stage_viewport_windows(
    windows: &mut [ViewportWindow],
    sample: ViewportSample<'_>,
    frames: &mut FrameBatch,
) {
    for group in windows
        .chunk_by_mut(|a, b| batch_key(a.wid.pid, &a.handle) == batch_key(b.wid.pid, &b.handle))
    {
        let handle = group[0].handle.clone();
        frames.extend(
            &handle,
            group[0].wid.pid,
            group.iter_mut().filter_map(|window| window.sample(sample)),
        );
    }
}

fn stage_transition_windows(
    windows: &mut [TransitionWindow],
    sample: TransitionSample,
    frames: &mut FrameBatch,
) {
    // Windows that move together share dividers, so only an isolated one may snap early.
    let allow_early_resize_settle = windows.len() == 1;
    for group in windows
        .chunk_by_mut(|a, b| batch_key(a.wid.pid, &a.handle) == batch_key(b.wid.pid, &b.handle))
    {
        let handle = group[0].handle.clone();
        frames.extend(
            &handle,
            group[0].wid.pid,
            group
                .iter_mut()
                .filter_map(|window| window.sample(sample, allow_early_resize_settle)),
        );
    }
}

struct DisplayPresenter {
    manager: AnimationManager,
    link: DisplayLink,
    fallback_deadline: Instant,
}

impl AnimationManager {
    pub fn new() -> Self { Self::default() }

    /// One runner for all displays. Commands are semantic work; display wakes
    /// are bounded to one permit and each link retains only its newest timing.
    pub fn run(receiver: AnimationReceiver) {
        let AnimationReceiver { commands: rx, control } = receiver;
        let (wake, ticks) = crossbeam_channel::bounded(1);
        let mut displays: HashMap<u32, DisplayPresenter> = HashMap::default();
        loop {
            let deadline = displays
                .values()
                .filter(|d| d.manager.has_work())
                .map(|d| d.fallback_deadline)
                .min();
            let timeout =
                deadline.map_or(Duration::MAX, |t| t.saturating_duration_since(Instant::now()));
            crossbeam_channel::select! {
                recv(rx) -> message => {
                    let Ok(message) = message else { break };
                    match message {
                        Message::Displays(known) => {
                            displays.retain(|display, presenter| {
                                if known.contains(display) { return true; }
                                presenter.manager.stop_all();
                                false
                            });
                            // Pre-warm paused DisplayLinks so native refresh periods are
                            // populated and links are already scheduled before Frame 1.
                            for display in known {
                                displays.entry(display).or_insert_with(|| DisplayPresenter {
                                    manager: Self::new(),
                                    link: DisplayLink::for_display_paused(display, wake.clone()),
                                    fallback_deadline: Instant::now(),
                                });
                            }
                        }
                        Message::StopCamera(space) => {
                            for d in displays.values_mut() {
                                for motion in &mut d.manager.motions {
                                    if let Motion::Viewport(camera) = motion && camera.identity.space == space { camera.stop(); }
                                }
                                d.manager.retire();
                            }
                        }
                        Message::Stop(mut windows) => {
                            windows.sort_unstable();
                            for d in displays.values_mut() { d.manager.stop_windows(&windows); d.manager.retire(); }
                            let mut shared = control.lock();
                            for wid in &windows { shared.cancelled.remove(wid); shared.frames.remove(wid); }
                        }
                        mut message => {
                            let display = match &message {
                                Message::Replace(a) => a.display,
                                Message::Camera(c) => c.display,
                                Message::Stop(..) | Message::StopCamera(..) | Message::Displays(..) => unreachable!(),
                            };
                            let entry = displays.entry(display).or_insert_with(|| DisplayPresenter {
                                manager: Self::new(), link: DisplayLink::for_display(display, wake.clone()),
                                fallback_deadline: Instant::now(),
                            });
                            let mut shared = control.lock();
                            let mut cancelled: Vec<_> = shared.cancelled.iter().copied().collect();
                            cancelled.sort_unstable();
                            entry.manager.stop_windows(&cancelled);
                            entry.manager.retire();
                            // A command queued before cancellation cannot resurrect its
                            // windows or replay an obsolete instant-layout target.
                            match &mut message {
                                Message::Replace(a) => {
                                    a.windows.retain(|w| !shared.cancelled.contains(&w.wid));
                                    a.deferred_windows.retain_mut(|d| {
                                        let cancelled = shared.cancelled.contains(&d.wid)
                                            || shared.cancelled.contains(&d.cover);
                                        if cancelled { d.abandon(); }
                                        !cancelled
                                    });
                                }
                                Message::Camera(c) => {
                                    c.windows.retain(|w| !shared.cancelled.contains(&w.wid));
                                    c.active = !c.windows.is_empty();
                                }
                                _ => unreachable!(),
                            }
                            if entry.manager.refresh.is_none()
                                && let Some(period) = entry.link.refresh_period()
                            {
                                entry.manager.refresh = Some(period);
                            }
                            let is_replace = matches!(&message, Message::Replace(_));
                            let retarget = matches!(entry.manager.motions.as_slice(), [Motion::Transition(_)]);
                            entry.manager.handle_message(message);
                            entry.manager.publish_frames(&mut shared, true);
                            entry.manager.retire();
                            entry.link.set_paused(!entry.manager.has_work());
                            // Leave scrolling (`Message::Camera`) on its immediate
                            // `Instant::now()` deadline; give tiling transitions a brief
                            // grace window so native CADisplayLink delivers Frame 2
                            // without racing a fallback tick on the same iteration.
                            if !is_replace {
                                entry.fallback_deadline = Instant::now();
                            } else if !retarget {
                                // Repeated commands must not postpone an existing timer.
                                entry.fallback_deadline = Instant::now() + entry.manager.refresh.unwrap_or(FALLBACK_INTERVAL) * 2;
                            }
                        }
                    }
                }
                recv(ticks) -> _ => {}
                default(timeout) => {}
            }
            let now = Instant::now();
            let mut shared = control.lock();
            let cancelled: Vec<_> = {
                let mut w: Vec<_> = shared.cancelled.iter().copied().collect();
                w.sort_unstable();
                w
            };
            for DisplayPresenter {
                manager,
                link,
                fallback_deadline: deadline,
            } in displays.values_mut()
            {
                manager.stop_windows(&cancelled);
                if !manager.has_work() {
                    manager.retire();
                    link.set_paused(true);
                    continue;
                }
                let native = link.latest();
                let sample =
                    native.map(|(_, target)| target).or_else(|| (now >= *deadline).then_some(now));
                if let Some(sample) = sample {
                    let refresh = native
                        .and_then(|(tick, _)| {
                            Duration::try_from_secs_f64(tick.target_timestamp - tick.timestamp).ok()
                        })
                        .filter(|period| {
                            !period.is_zero() && *period <= Duration::from_millis(250)
                        });
                    let delay = if native.is_some() {
                        manager.tick_near(sample, Some(refresh.unwrap_or(FALLBACK_INTERVAL)))
                    } else {
                        manager.tick_at(sample)
                    }
                    .unwrap_or(FALLBACK_INTERVAL);
                    // Resume fallback after three missing native refreshes.
                    *deadline = if native.is_some() {
                        sample
                            + refresh
                                .map_or(delay, |period| period * 3)
                                .min(Duration::from_millis(250))
                    } else {
                        now + delay
                    };
                }
                manager.publish_frames(&mut shared, false);
                manager.retire();
            }
            for d in displays.values() {
                d.link.set_paused(!d.manager.has_work());
            }
        }
        for d in displays.values_mut() {
            for motion in &mut d.manager.motions {
                match motion {
                    Motion::Transition(a) => a.animation.finish_all(),
                    Motion::Viewport(c) => c.stop(),
                }
                motion.complete();
            }
        }
    }

    fn retire(&mut self) {
        self.motions.retain_mut(|motion| {
            if motion.has_work() {
                return true;
            }
            motion.complete();
            false
        });
    }

    fn stop_all(&mut self) {
        for motion in &mut self.motions {
            motion.stop();
        }
        self.retire();
    }

    fn publish_frames(&self, shared: &mut PresenterControl, initialize: bool) {
        for motion in &self.motions {
            match motion {
                Motion::Transition(a) => a.animation.publish_into(shared, initialize),
                Motion::Viewport(c) => c.publish_into(shared, initialize),
            }
        }
    }

    fn has_work(&self) -> bool { self.motions.iter().any(Motion::has_work) }

    fn stop_windows(&mut self, windows: &[WindowId]) {
        if !windows.is_empty() {
            for motion in &mut self.motions {
                motion.stop_windows(windows);
            }
        }
    }

    pub fn handle_message(&mut self, message: Message) {
        self.retire();
        match message {
            Message::Camera(mut camera) => {
                let old = self
                    .motions
                    .iter()
                    .position(
                        |m| matches!(m, Motion::Viewport(c) if c.identity.space == camera.identity.space),
                    )
                    .map(|idx| self.motions.swap_remove(idx));
                camera.replace(old.map(|m| {
                    let Motion::Viewport(c) = m else { unreachable!() };
                    c
                }));
                let mut windows: Vec<_> = camera.windows.iter().map(|w| w.wid).collect();
                windows.sort_unstable();
                self.stop_windows(&windows);
                camera.begin();
                self.motions.push(Motion::Viewport(*camera));
            }
            Message::StopCamera(space) => {
                for motion in &mut self.motions {
                    if let Motion::Viewport(camera) = motion
                        && camera.identity.space == space
                    {
                        camera.stop();
                    }
                }
                self.retire();
            }
            Message::Stop(mut windows) => {
                windows.sort_unstable();
                self.stop_windows(&windows);
            }
            Message::Replace(animation) => {
                let old = self
                    .motions
                    .iter()
                    .position(|m| matches!(m, Motion::Transition(_)))
                    .map(|idx| self.motions.swap_remove(idx));
                let cold_start = old.is_none();
                let next = match old {
                    Some(Motion::Transition(active)) => Some(active.replace_with(animation)),
                    None => ActiveAnimation::start(animation),
                    _ => unreachable!(),
                };
                if let Some(mut next) = next {
                    // A cold display link can take a refresh to wake up. Publish
                    // the first transition step immediately for `now + lead` (matching
                    // `CADisplayLink::targetTimestamp`) so the first native tick
                    // continues smoothly without double-stepping.
                    if cold_start || next.animation.duration.is_zero() {
                        let now = next.started;
                        let lead = self
                            .refresh
                            .unwrap_or(FALLBACK_INTERVAL)
                            .min(fallback_interval(next.animation.interval))
                            .min(next.animation.duration);
                        let first_target = now + lead;
                        next.next_sample =
                            first_target + fallback_interval(next.animation.interval);
                        next.send_frame(first_target, &mut self.frames);
                        self.frames.flush();
                        next.animation.end_settled();
                    }
                    self.motions.push(Motion::Transition(next));
                }
            }
            _ => unreachable!("runner handles display control"),
        }
    }

    pub fn tick_at(&mut self, now: Instant) -> Option<Duration> { self.tick_near(now, None) }

    fn tick_near(&mut self, now: Instant, refresh: Option<Duration>) -> Option<Duration> {
        if let Some(period) = refresh {
            self.refresh = Some(period);
        }
        let delay = self
            .motions
            .iter_mut()
            .filter_map(|motion| motion.sample(now, refresh, &mut self.frames))
            .min();
        self.frames.flush();
        for motion in &mut self.motions {
            motion.finish_frame();
        }
        if !self.has_work() {
            self.frames.0.clear();
        }
        delay
    }

    pub(super) fn should_animate(reactor: &Reactor, space: SpaceId) -> bool {
        let has_presenter = reactor.animation_tx.is_some()
            || reactor
                .viewport_gesture
                .as_ref()
                .is_some_and(|session| session.context.space == space);
        if !has_presenter {
            return false;
        }
        let setting = reactor.layout_manager.layout_engine.layout_specific_animate_settings(space);
        setting.unwrap_or(reactor.config.settings.animate)
            && !(setting.is_none() && power::is_low_power_mode_enabled())
            && !reduce_motion_enabled()
    }

    #[cfg(test)]
    pub(super) fn apply_layout(
        reactor: &mut Reactor,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
        presentation: Presentation,
        skip_wid: Option<WindowId>,
        bounds: Option<ScrollingDisplayBounds>,
    ) -> bool {
        let mut occluded = Vec::new();
        Self::apply_layout_with_occluded(
            reactor,
            space,
            layout,
            presentation,
            skip_wid,
            bounds,
            &mut occluded,
        )
    }

    pub(super) fn apply_layout_with_occluded(
        reactor: &mut Reactor,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
        presentation: Presentation,
        skip_wid: Option<WindowId>,
        bounds: Option<ScrollingDisplayBounds>,
        occluded: &mut Vec<(WindowId, WindowId)>,
    ) -> bool {
        let animate = Self::should_animate(reactor, space);
        let active_gesture = reactor
            .viewport_gesture
            .as_ref()
            .is_some_and(|session| !session.released && session.context.space == space);
        if presentation == Presentation::Animated && (animate || active_gesture) {
            Self::animate_layout(reactor, space, layout, animate, skip_wid, bounds, occluded)
        } else {
            let changed =
                Self::instant_layout(reactor, space, layout, skip_wid, bounds, presentation);
            if active_gesture && presentation == Presentation::Resize {
                let _ = reactor.present_camera(space, animate, None, skip_wid, bounds);
            }
            changed
        }
    }

    fn animate_layout(
        reactor: &mut Reactor,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
        animate_camera: bool,
        skip_wid: Option<WindowId>,
        bounds: Option<ScrollingDisplayBounds>,
        occluded: &mut Vec<(WindowId, WindowId)>,
    ) -> bool {
        let presentation = reactor.present_camera(space, animate_camera, None, skip_wid, bounds);
        let camera = presentation.is_some();
        let presented = presentation.unwrap_or_default();
        if !animate_camera {
            let windows = layout
                .iter()
                .map(|(wid, _)| *wid)
                .filter(|wid| Some(*wid) != skip_wid && !presented.contains(wid))
                .collect();
            reactor.cancel_window_presentations(windows);
        }
        let Some(active_ws) =
            reactor.layout_manager.layout_engine.workspaces().active_workspace(space)
        else {
            return false;
        };
        let mut anim = Animation::new(
            reactor.config.settings.animation_fps,
            reactor.config.settings.animation_duration,
            reactor.config.settings.animation_easing,
        );
        let Some(screen) = reactor.space_state.screen_by_space(space) else {
            return false;
        };
        anim.display = screen.id.as_u32();
        let right_edge = FreeRightEdge::for_screen(reactor, screen);
        let stack_offset = reactor.config.settings.layout.stack.stack_offset.max(0.0);

        let front_cover = reactor
            .layout_manager
            .layout_engine
            .selected_window(space)
            .or_else(|| reactor.main_window())
            .filter(|wid| {
                !presented.contains(wid)
                    && skip_wid != Some(*wid)
                    && reactor.windows.workspace_for_window(*wid) == Some(active_ws)
                    && !reactor.layout_manager.layout_engine.is_window_floating(*wid)
            })
            .and_then(|wid| {
                let (_, to) = layout.iter().find(|(window, _)| *window == wid)?;
                let to = to.round();
                let window = reactor.windows.window(wid)?;
                let from = window.frame_monotonic;
                let write = window
                    .info
                    .sys_id
                    .and_then(|id| reactor.window_tx_store.get(&id))
                    .unwrap_or_default();
                let hides_writes = reactor.main_window() == Some(wid)
                    && write.target().is_none()
                    && !write.needs_full_retry()
                    && !from.size.same_as(to.size);
                Some(FrontCover { wid, from, to, hides_writes })
            });

        let mut any_frame_changed = camera;
        let mut hid_sibling = false;

        for &(wid, target_frame) in layout {
            if presented.contains(&wid) {
                anim.mark_handled(wid);
                continue;
            }
            if skip_wid == Some(wid) {
                anim.mark_handled(wid);
                trace!(
                    ?wid,
                    "Skipping animated layout update for window currently being dragged"
                );
                continue;
            }

            let target_frame = target_frame.round();
            let Some(window) = reactor.windows.window(wid) else {
                continue;
            };
            let current_frame = window.frame_monotonic;
            let window_server_id = window.info.sys_id;
            let is_active = reactor.windows.workspace_for_window(wid) == Some(active_ws);
            let is_floating = reactor.layout_manager.layout_engine.is_window_floating(wid);

            let cover = front_cover
                .filter(|cover| animate_camera && is_active && !is_floating && cover.wid != wid);
            let revealed = cover.is_some_and(|cover| {
                occluded_by_cover(cover.from, current_frame, target_frame, stack_offset, true)
            });
            let covered = cover.is_some_and(|cover| {
                occluded_by_cover(cover.to, current_frame, target_frame, stack_offset, false)
            });
            // Record this before skipping deduplicated writes: a rapid reversal must
            // not raise the sibling either.
            if let Some(cover) = cover
                && (revealed
                    || covered
                    || mostly_covers(cover.from, current_frame)
                    || mostly_covers(cover.to, target_frame))
            {
                occluded.push((cover.wid, wid));
            }

            let write = window_server_id
                .and_then(|id| reactor.window_tx_store.get(&id))
                .unwrap_or_default();
            if write.covers(target_frame, current_frame) {
                continue;
            }
            let Some(app_state) = reactor.apps.get(&wid.pid) else {
                debug!(?wid, "Skipping for window - app no longer exists");
                continue;
            };
            any_frame_changed = true;
            let idle = write.target().is_none();

            let handle = app_state
                .handle
                .with_scrolling_bounds(bounds.filter(|_| is_active && !is_floating));
            let resize_already_at_target =
                write.is_interactive_resize() && current_frame.same_as(target_frame);
            let animated = animate_camera
                && is_active
                && !write.needs_full_retry()
                && !resize_already_at_target;
            // One hidden sibling of the same app can resize once behind the cover:
            // before the cover shrinks, or after it has grown.
            let hidden_by = cover.filter(|cover| {
                (revealed || covered)
                    && animated
                    && idle
                    && !hid_sibling
                    && cover.hides_writes
                    && cover.wid.pid == wid.pid
                    && !current_frame.size.same_as(target_frame.size)
            });
            hid_sibling |= hidden_by.is_some();
            let direct = !animated || (revealed && hidden_by.is_some());
            if direct {
                reactor.cancel_window_presentations(vec![wid]);
            }

            let txid = window_server_id
                .map(|wsid| reactor.window_tx_store.begin(wsid, Some(target_frame)))
                .unwrap_or_default();
            if direct {
                anim.mark_handled(wid);
                trace!(
                    ?wid,
                    ?current_frame,
                    ?target_frame,
                    "Reconciling window directly"
                );
                if let Err(e) =
                    handle.send(Request::set_window_frame(wid, target_frame, txid, true))
                {
                    debug!(?wid, ?e, "Failed to send frame request");
                    continue;
                }
            } else if let Some(cover) = hidden_by {
                anim.deferred_windows.push(DeferredWindow {
                    handle,
                    wid,
                    wsid: window_server_id,
                    store: reactor.window_tx_store.clone(),
                    cover: cover.wid,
                    cover_txid: TransactionId::default(),
                    stack_offset,
                    from: current_frame,
                    to: target_frame,
                    txid,
                    state: DeferredState::Pending,
                });
            } else {
                trace!(?wid, ?current_frame, ?target_frame, "Animating visible window");
                anim.add_window(&handle, wid, current_frame, target_frame, txid);
                if idle
                    && right_edge.as_ref().is_some_and(|e| e.can_slide(current_frame, target_frame))
                    && let Some(window) = anim.windows.last_mut()
                {
                    window.slide = Some(current_frame.size);
                }
            }

            if let Some(window) = reactor.windows.window_mut(wid) {
                window.frame_monotonic = target_frame;
            }
        }

        // The cover may come later in the layout, or not animate at all.
        for mut deferred in std::mem::take(&mut anim.deferred_windows) {
            if let Some(cover) = anim.windows.iter().find(|w| w.wid == deferred.cover) {
                deferred.cover_txid = cover.txid;
                anim.deferred_windows.push(deferred);
            } else {
                let DeferredWindow {
                    handle, wid, from, to, txid, ..
                } = deferred;
                anim.add_window(&handle, wid, from, to, txid);
            }
        }

        if !anim.is_empty() {
            if let Some(tx) = &reactor.animation_tx {
                if let Err(crossbeam_channel::SendError(Message::Replace(animation))) =
                    tx.send(Message::Replace(anim))
                {
                    animation.skip_to_end();
                }
            } else {
                anim.skip_to_end();
            }
        }

        any_frame_changed
    }

    fn instant_layout(
        reactor: &mut Reactor,
        space: SpaceId,
        layout: &[(WindowId, CGRect)],
        skip_wid: Option<WindowId>,
        bounds: Option<ScrollingDisplayBounds>,
        presentation: Presentation,
    ) -> bool {
        let force_frames = presentation == Presentation::Force;
        let position_when_same_size = matches!(
            presentation,
            Presentation::WorkspaceSwitch | Presentation::Resize
        );
        reactor.stop_camera(space);
        reactor.cancel_window_presentations(
            layout
                .iter()
                .map(|(wid, _)| *wid)
                .filter(|wid| Some(*wid) != skip_wid)
                .collect(),
        );
        let active = reactor.layout_manager.layout_engine.workspaces().active_workspace(space);
        let mut per_app: HashMap<
            (pid_t, bool),
            (Vec<(WindowId, CGRect, bool)>, Vec<(WindowId, CGRect)>),
        > = HashMap::default();
        let mut any_frame_changed = false;
        let mut any_grow = false;

        for &(wid, target_frame) in layout {
            if skip_wid == Some(wid) {
                trace!(?wid, "Skipping layout update for window currently being dragged");
                continue;
            }

            let constrained = bounds.is_some()
                && reactor.windows.workspace_for_window(wid) == active
                && !reactor.layout_manager.layout_engine.is_window_floating(wid);
            let window_store = &mut reactor.windows;
            let Some(window) = window_store.window_mut(wid) else {
                debug!(?wid, "Skipping layout - window no longer exists");
                continue;
            };
            let target_frame = target_frame.round();
            let current_frame = window.frame_monotonic;
            let write = window
                .info
                .sys_id
                .and_then(|id| reactor.window_tx_store.get(&id))
                .unwrap_or_default();
            if !force_frames && write.covers(target_frame, current_frame) {
                trace!(?wid, ?target_frame, "Skipping redundant instant layout request");
                continue;
            }
            any_frame_changed = true;
            trace!(
                ?wid,
                ?current_frame,
                ?target_frame,
                "Instant workspace positioning"
            );

            let (frames, positions) = per_app.entry((wid.pid, constrained)).or_default();
            if position_when_same_size && write.covers_size(target_frame.size, current_frame.size) {
                window.frame_monotonic = CGRect::new(target_frame.origin, current_frame.size);
                positions.push((wid, target_frame));
            } else {
                let grows = target_frame.size.width > current_frame.size.width + 0.5
                    || target_frame.size.height > current_frame.size.height + 0.5;
                any_grow |= grows;
                window.frame_monotonic = target_frame;
                frames.push((wid, target_frame, grows));
            }
        }

        let mut batches = [Vec::new(), Vec::new()];
        let (full_slot, pos_slot) = if presentation == Presentation::Resize && any_grow {
            (0, 1)
        } else {
            (1, 0)
        };
        for ((pid, constrained), (mut frames, positions)) in per_app {
            let Some(app_state) = reactor.apps.get(&pid) else {
                debug!(?pid, "Skipping layout update for app - app no longer exists");
                continue;
            };
            let handle = app_state.handle.with_scrolling_bounds(bounds.filter(|_| constrained));
            let txid = reactor.window_tx_store.next_id();
            if presentation == Presentation::Resize {
                frames.sort_by_key(|&(_, _, grows)| !grows);
            }
            if !frames.is_empty() {
                let list: Vec<_> = frames.into_iter().map(|(wid, frame, _)| (wid, frame)).collect();
                for &(wid, frame) in &list {
                    if let Some(wsid) = reactor.windows.window(wid).and_then(|w| w.info.sys_id) {
                        reactor.window_tx_store.insert(wsid, txid, frame);
                    }
                }
                batches[full_slot].push((
                    handle.clone(),
                    Request::SetWindowFrames(list, txid, FrameMode::Full, true, Default::default()),
                ));
            }
            if !positions.is_empty() {
                for &(wid, frame) in &positions {
                    if let Some(wsid) = reactor.windows.window(wid).and_then(|w| w.info.sys_id) {
                        reactor.window_tx_store.insert_position(wsid, txid, frame);
                    }
                }
                batches[pos_slot].push((
                    handle,
                    Request::SetWindowFrames(
                        positions,
                        txid,
                        FrameMode::Position,
                        true,
                        Default::default(),
                    ),
                ));
            }
        }
        for (handle, request) in batches.into_iter().flatten() {
            let _ = handle.send(request);
        }

        any_frame_changed
    }
}

impl Motion {
    fn stop_windows(&mut self, windows: &[WindowId]) {
        match self {
            Self::Transition(a) => a.animation.cancel_windows(windows),
            Self::Viewport(c) => c.cancel_windows(windows),
        }
    }

    fn stop(&mut self) {
        match self {
            Self::Transition(a) => a.animation.stop(),
            Self::Viewport(c) => c.stop(),
        }
    }

    fn has_work(&self) -> bool {
        match self {
            Self::Transition(a) => !a.is_complete(),
            Self::Viewport(c) => c.active,
        }
    }

    fn sample(
        &mut self,
        now: Instant,
        refresh: Option<Duration>,
        frames: &mut FrameBatch,
    ) -> Option<Duration> {
        match self {
            Self::Viewport(c) => {
                let next = c.next_sample.unwrap_or(now);
                if let Some(wait) = sample_delay(now, next, c.interval, refresh) {
                    return Some(wait);
                }
                let next = advance_sample(now, next, c.interval, refresh);
                c.next_sample = Some(next);
                c.sample_into(now, frames);
                c.active.then(|| next.saturating_duration_since(now))
            }
            Self::Transition(a) => {
                if a.is_complete() {
                    return None;
                }
                if let Some(wait) = sample_delay(now, a.next_sample, a.animation.interval, refresh)
                {
                    let end = a.deadline();
                    if now < end {
                        return Some(wait.min(end - now));
                    }
                }
                if now > a.sampled {
                    a.next_sample =
                        advance_sample(now, a.next_sample, a.animation.interval, refresh);
                    a.send_frame(now, frames);
                }
                (!a.is_complete())
                    .then(|| a.next_sample.min(a.deadline()).saturating_duration_since(now))
            }
        }
    }

    fn finish_frame(&mut self) {
        match self {
            Self::Transition(a) => a.animation.end_settled(),
            Self::Viewport(c) if !c.active => c.end(),
            _ => {}
        }
    }

    fn complete(&mut self) {
        match self {
            Self::Transition(a) => a.animation.end_settled(),
            Self::Viewport(c) => {
                c.publish_state(Instant::now());
                if let Some(events) = c.events.take() {
                    events.send(super::Event::CameraFinished);
                }
            }
        }
    }
}

fn reduce_motion_enabled() -> bool {
    // Tests must not depend on the host's accessibility settings.
    !cfg!(test) && NSWorkspace::sharedWorkspace().accessibilityDisplayShouldReduceMotion()
}

/// The focused tile, which stays in front of its siblings during a transition.
#[derive(Clone, Copy)]
struct FrontCover {
    wid: WindowId,
    from: CGRect,
    to: CGRect,
    /// It is the main window and resizes from a confirmed frame, so a sibling
    /// behind it can be written out of sight.
    hides_writes: bool,
}

/// A right tiling edge where a window may overhang without reaching another display.
struct FreeRightEdge {
    x: f64,
    other_displays: Vec<CGRect>,
}

impl FreeRightEdge {
    fn for_screen(reactor: &Reactor, screen: &ScreenInfo) -> Option<Self> {
        let gaps = &reactor.config.settings.layout.gaps;
        let gap = gaps.effective_for_display(screen.display_uuid_opt()).outer.right.max(0.0);
        let occluders = &reactor.layout_manager.parking_occluders;
        let physical = occluders.known_physical_bounds(screen.id)?;
        let has_right_inset = (physical.max().x - screen.frame.max().x).abs() > 2.0;
        if gap > 16.0 || has_right_inset {
            return None;
        }

        let other_displays = reactor
            .space_state
            .screens
            .iter()
            .filter(|other| other.id != screen.id)
            .map(|other| occluders.known_physical_bounds(other.id))
            .collect::<Option<_>>()?;

        Some(Self {
            x: screen.frame.max().x - gap,
            other_displays,
        })
    }

    /// Whether a horizontal shrink anchored to this edge can move at its old size
    /// and trim once on settle, with the overhang clipped off-screen.
    fn can_slide(&self, from: CGRect, to: CGRect) -> bool {
        let shrinks_rightward =
            to.origin.x > from.origin.x + 1.0 && to.size.width < from.size.width - 1.0;
        let same_row = (from.origin.y - to.origin.y).abs() <= 0.5
            && (from.size.height - to.size.height).abs() <= 0.5;
        let anchored = [from, to].iter().all(|frame| (frame.max().x - self.x).abs() <= 4.0);
        let overhang = CGRect::new(to.origin, from.size);

        shrinks_rightward
            && same_row
            && anchored
            && self
                .other_displays
                .iter()
                .all(|other| overhang.intersection(other).area() == 0.0)
    }
}

fn mostly_covers(cover: CGRect, frame: CGRect) -> bool {
    frame.area() > 0.0 && cover.intersection(&frame).area() >= frame.area() * 0.5
}

/// Whether `cover` hides `back` in both frames, as in a fullscreen or stack
/// transition. A stack may leave a strip of up to `stack_offset` exposed on one
/// side; `stacked_is_from` says which of the two frames is the stacked one.
fn occluded_by_cover(
    cover: CGRect,
    back_from: CGRect,
    back_to: CGRect,
    stack_offset: f64,
    stacked_is_from: bool,
) -> bool {
    const EPS: f64 = 2.0;
    type Span = (f64, f64);

    let near = |a: f64, b: f64| (a - b).abs() <= EPS;
    let hidden = |main: fn(CGRect) -> Span, cross: fn(CGRect) -> Span| {
        let (cover_cross, from_cross, to_cross) = (cross(cover), cross(back_from), cross(back_to));
        let spans_cross = [from_cross, to_cross]
            .iter()
            .all(|back| cover_cross.0 <= back.0 + EPS && cover_cross.1 >= back.1 - EPS);
        if !spans_cross || !near(from_cross.0, to_cross.0) || !near(from_cross.1, to_cross.1) {
            return false;
        }

        let (cover, from, to) = (main(cover), main(back_from), main(back_to));
        let before = [cover.0 - from.0, cover.0 - to.0];
        let after = [from.1 - cover.1, to.1 - cover.1];
        let strip = match (before.map(|d| d > EPS), after.map(|d| d > EPS)) {
            ([false, false], [false, false]) => return from.1 > from.0 && to.1 > to.0,
            ([true, true], [false, false]) => before,
            ([false, false], [true, true]) => after,
            _ => return false,
        };
        let stacked = if stacked_is_from { from } else { to };

        near(cover.1 - cover.0, stacked.1 - stacked.0)
            && near(strip[0], strip[1])
            && strip[0] <= stack_offset + EPS
            && [from, to].iter().all(|back| back.1 >= cover.0 - EPS && back.0 <= cover.1 + EPS)
    };
    let x = |frame: CGRect| (frame.origin.x, frame.max().x);
    let y = |frame: CGRect| (frame.origin.y, frame.max().y);

    hidden(x, y) || hidden(y, x)
}

const FALLBACK_INTERVAL: Duration = Duration::from_nanos(16_666_667);

fn animation_interval(fps: f64) -> Duration {
    if fps == 0.0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(1.0 / fps).max(Duration::from_nanos(1))
    }
}

fn fallback_interval(interval: Duration) -> Duration {
    if interval.is_zero() {
        FALLBACK_INTERVAL
    } else {
        interval
    }
}

fn follows_native_refresh(interval: Duration, refresh: Option<Duration>) -> bool {
    // The 0.11% slack pairs 60 with 59.94 Hz and 120 with 119.88 Hz, while a real
    // cap such as 119 FPS on a 120 Hz panel still applies.
    refresh.is_some_and(|period| interval.is_zero() || interval <= period + period / 900)
}

fn sample_delay(
    now: Instant,
    next: Instant,
    interval: Duration,
    refresh: Option<Duration>,
) -> Option<Duration> {
    if follows_native_refresh(interval, refresh) {
        return None;
    }
    let tolerance = refresh.map_or(Duration::from_micros(1), |period| period / 2);
    let wait = next.saturating_duration_since(now);
    (wait > tolerance.min(fallback_interval(interval) / 2)).then_some(wait)
}

fn advance_sample(
    now: Instant,
    next: Instant,
    interval: Duration,
    refresh: Option<Duration>,
) -> Instant {
    if interval.is_zero() || follows_native_refresh(interval, refresh) {
        return now + fallback_interval(interval);
    }
    let missed = now.saturating_duration_since(next).as_nanos() / interval.as_nanos();
    next + interval.mul_f64((missed + 1) as f64)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use objc2_core_foundation::{CGPoint, CGSize};

    use super::transition::{SpringStep, get_frame};
    use super::viewport::{CameraIdentity, PresentedCamera};
    use super::*;
    use crate::common::config::AnimationEasing;
    use crate::layout_engine::{LayoutSystem, VirtualWorkspaceId};
    use crate::model::tx_store::WindowTxStore;
    use crate::sys::window_server::WindowServerId;

    fn rect(origin_x: f64, origin_y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(origin_x, origin_y), CGSize::new(width, height))
    }

    fn empty_animation() -> Animation { Animation::new(100.0, 0.3, AnimationEasing::EaseInOut) }

    fn animation(handle: &AppThreadHandle, wid: WindowId, from: CGRect, to: CGRect) -> Animation {
        let mut animation = empty_animation();
        animation.add_window(handle, wid, from, to, TransactionId::default());
        animation
    }

    fn transition_state(manager: &AnimationManager) -> Option<&ActiveAnimation> {
        manager.motions.iter().find_map(|m| match m {
            Motion::Transition(a) if !a.is_complete() && !a.animation.is_empty() => Some(a),
            _ => None,
        })
    }
    fn active_mut(manager: &mut AnimationManager) -> Option<&mut ActiveAnimation> {
        manager.motions.iter_mut().find_map(|m| match m {
            Motion::Transition(a) => Some(a),
            _ => None,
        })
    }
    fn camera_mut(manager: &mut AnimationManager) -> Option<&mut CameraAnimation> {
        manager.motions.iter_mut().find_map(|m| match m {
            Motion::Viewport(c) => Some(c),
            _ => None,
        })
    }

    #[test]
    fn retained_frame_batch_accepts_a_fresh_producer_for_the_same_app_actor() {
        let (events, _) = crate::actor::channel();
        let (wm, _) = crate::actor::channel();
        let (spaces, sender) = crate::actor::spaces::SpacesActor::new_for_tests(events, wm);
        let guard = spaces.topology_guard();
        let (mut handle, mut requests) = AppThreadHandle::channel();
        handle.set_topology_authority(&guard, 0);
        let old = handle.clone();
        let wid = WindowId::new(1, 1);
        let frame = rect(1., 2., 300., 400.);
        let mut batch = FrameBatch::default();
        let sample =
            || std::iter::once((wid, frame, true, Default::default(), FrameSource::Viewport));
        batch.extend(&old, wid.pid, sample());
        batch.flush();
        collect_requests(&mut requests);
        sender.send(crate::actor::spaces::Event::SystemWillSleep);
        let mut running = std::pin::pin!(spaces.run());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(running.as_mut(), &mut context).is_pending());
        handle.set_topology_authority(&guard, guard.invalidated_revision());
        assert!(old.same_actor(&handle));
        batch.extend(&handle, wid.pid, sample());
        // A late old motion must not replace or contaminate the new batch.
        batch.extend(&old, wid.pid, sample());
        batch.flush();
        let frames = collect_requests(&mut requests);
        assert!(
            matches!(frames.as_slice(), [Observed::Frame { wid: id, frame: actual, .. }]
            if *id == wid && *actual == frame)
        );
    }

    #[derive(Debug)]
    enum Observed {
        Frame {
            wid: WindowId,
            frame: CGRect,
            set_size: bool,
            txid: TransactionId,
        },
        Request(Request),
    }
    fn collect_requests(rx: &mut crate::actor::Receiver<Request>) -> Vec<Observed> {
        let mut requests = Vec::new();
        while let Ok((_, request)) = rx.try_recv() {
            if let Request::InteractiveFramesPending(queue) = request {
                queue.drain_with(|wid, frame, set_size, txid, _, _, _| {
                    requests.push(Observed::Frame { wid, frame, set_size, txid })
                });
            } else {
                requests.push(Observed::Request(request));
            }
        }
        requests
    }

    fn assert_animation_pos(request: &Observed, wid: WindowId, pos: CGPoint) {
        match request {
            Observed::Frame {
                wid: req_wid,
                frame,
                set_size,
                txid,
            } => {
                assert_eq!(*req_wid, wid);
                assert_eq!(frame.origin, pos);
                assert!(!*set_size, "expected a position-only frame");
                assert_eq!(*txid, TransactionId::default());
            }
            _ => panic!("expected coalesced frame, got {request:?}"),
        }
    }

    #[test]
    fn configured_linear_easing_reaches_quarter_distance_at_quarter_time() {
        use super::super::testing::*;

        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let screen = rect(0., 0., 1000., 800.);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(1));
        let wid = WindowId::new(1, 1);
        let from = reactor.windows.window(wid).unwrap().frame_monotonic;
        let mut to = from;
        to.origin.x += 100.0;
        reactor.config.settings.animate = true;
        reactor.config.settings.animation_fps = 100.0;
        reactor.config.settings.animation_duration = 0.4;
        reactor.config.settings.animation_easing = AnimationEasing::Linear;

        let (sender, receiver) = AnimationSender::channel();
        reactor.animation_tx = Some(sender);
        assert!(AnimationManager::apply_layout(
            &mut reactor,
            space,
            &[(wid, to)],
            Presentation::Animated,
            None,
            None,
        ));
        let mut manager = AnimationManager::new();
        manager.handle_message(receiver.commands.try_recv().unwrap());
        let start = transition_state(&manager).unwrap().started;
        for ms in [40, 70, 100] {
            manager.tick_at(start + Duration::from_millis(ms));
        }
        let frame = transition_state(&manager).unwrap().animation.windows[0].frame;
        assert_eq!(frame.origin.x, from.origin.x + 25.0);
    }

    #[test]
    fn native_and_fallback_sampling_use_elapsed_time_and_finish_exactly() {
        let mut results = Vec::new();
        for fps in [60.0, 120.0] {
            let (tx, mut rx) = crate::actor::channel();
            let handle = AppThreadHandle::new_for_test(tx);
            let mut a = Animation::new(fps, 0.3, AnimationEasing::EaseInOut);
            a.add_window(
                &handle,
                WindowId::new(1, 1),
                rect(0.0, 0.0, 10.0, 10.0),
                rect(100.0, 50.0, 20.0, 30.0),
                TransactionId::default(),
            );
            let mut manager = AnimationManager::new();
            manager.handle_message(Message::Replace(a));
            let start = transition_state(&manager).unwrap().started;
            collect_requests(&mut rx);
            let mut frames = Vec::new();
            for tick in 1..=18 {
                let now = start + Duration::from_secs_f64(tick as f64 / 60.0);
                manager.tick_at(now);
                if !matches!(tick, 3 | 9 | 18) {
                    continue;
                }
                frames.extend(collect_requests(&mut rx).into_iter().filter_map(|r| match r {
                    Observed::Frame { frame, .. } => Some(frame),
                    _ => None,
                }));
                // A duplicate wake must not advance time or replay a frame.
                manager.tick_at(now);
                assert!(collect_requests(&mut rx).is_empty());
            }
            assert_eq!(frames.len(), 3);
            assert_eq!(frames[1], rect(50.0, 25.0, 15.0, 20.0));
            assert_eq!(frames[2], rect(100.0, 50.0, 20.0, 30.0));
            assert!(transition_state(&manager).is_none());
            results.push(frames);
        }
        assert_eq!(results[0], results[1]);
    }

    #[test]
    fn native_ticks_gate_generic_fps_skip_missed_intervals_and_keep_displays_independent() {
        let start = Instant::now();
        for (fps, expected) in [(0.0, 120), (60.0, 60), (30.0, 30)] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let mut a = Animation::new(fps, 1.0, AnimationEasing::Linear);
            let wid = WindowId::new(1, 1);
            a.add_window(
                &handle,
                wid,
                rect(0.0, 0.0, 10.0, 10.0),
                rect(1000.0, 0.0, 10.0, 10.0),
                TransactionId::default(),
            );
            let mut manager = AnimationManager::new();
            manager.handle_message(Message::Replace(a));
            let active = active_mut(&mut manager).unwrap();
            // Test rate gating independently of the immediate lead sample.
            active.sampled = start;
            active.animation.windows[0].age = Duration::ZERO;
            active.animation.windows[0].frame = active.animation.windows[0].from;
            active.next_sample = start + fallback_interval(active.animation.interval);
            collect_requests(&mut rx);
            let mut count = 0;
            for tick in 1..=120 {
                // Slightly early targets should still fill their presentation slot.
                let target = start + Duration::from_secs_f64(tick as f64 / 120.0);
                let target = if tick < 120 {
                    target - Duration::from_micros(100)
                } else {
                    target
                };
                manager.tick_near(target, Some(Duration::from_secs_f64(1.0 / 120.0)));
                count += collect_requests(&mut rx)
                    .iter()
                    .filter(|r| matches!(r, Observed::Frame { .. }))
                    .count();
            }
            assert_eq!(count, expected);
            assert!(!manager.has_work());
        }
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let mut a = animation(
            &handle,
            wid,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(1000.0, 0.0, 10.0, 10.0),
        );
        a.interval = Duration::from_millis(20);
        a.duration = Duration::from_secs(1);
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(a));
        let active = active_mut(&mut manager).unwrap();
        active.sampled = start;
        active.next_sample = start;
        collect_requests(&mut rx);
        manager.tick_at(start + Duration::from_millis(200));
        let frames = collect_requests(&mut rx);
        assert_eq!(frames.len(), 1, "missed frames must not replay");
        let Observed::Frame { frame: last, .. } = frames[0] else {
            panic!("frame");
        };
        manager.handle_message(Message::Replace(animation(
            &handle,
            wid,
            last,
            rect(2000.0, 0.0, 10.0, 10.0),
        )));
        assert_eq!(
            transition_state(&manager).unwrap().animation.windows[0].from,
            last
        );
        manager.tick_at(transition_state(&manager).unwrap().next_sample - Duration::from_millis(1));
        assert!(
            collect_requests(&mut rx).is_empty(),
            "old timestamps cannot sample a new transition"
        );
    }

    #[test]
    fn completed_camera_keeps_its_offset_after_native_window_clamping() {
        use crate::common::config::{ScrollingAlignment, ScrollingLayoutSettings};
        use crate::layout_engine::systems::ScrollingLayoutSystem;
        use crate::layout_engine::{Direction, ResizeOrientation};

        let (handle, _rx) = AppThreadHandle::channel();
        let hidden = WindowId::new(1, 1);
        let visible = WindowId::new(1, 2);
        let mut system = ScrollingLayoutSystem::new(&ScrollingLayoutSettings {
            column_width_ratio: 1.0,
            max_column_width_ratio: 1.0,
            alignment: ScrollingAlignment::Left,
            preserve_window_sizes: false,
            ..Default::default()
        });
        let layout = system.create_layout();
        system.update(crate::layout_engine::systems::WindowChange::Add(
            layout, hidden, None,
        ));
        system.update(crate::layout_engine::systems::WindowChange::Add(
            layout, visible, None,
        ));
        system
            .focus(layout, crate::layout_engine::systems::Focus::Select(hidden))
            .handled;
        system.prepare_layout(
            layout,
            rect(0.0, 0.0, 1000.0, 800.0),
            &Default::default(),
            &Default::default(),
        );
        let make_camera = |system: &ScrollingLayoutSystem,
                           native: &[(WindowId, CGRect)],
                           control: &PresenterControl| {
            let (presentation, frames) = system.presentation(layout).unwrap();
            let state = Arc::new(Mutex::new(PresentedCamera {
                viewport: presentation.snapshot(Instant::now()),
                gesture: None,
                active: true,
                stopped: false,
            }));
            CameraAnimation {
                presentation,
                movement: None,
                windows: frames
                    .map(|(wid, world, fixed)| {
                        let frame =
                            control.frame(wid, native.iter().find(|(id, _)| *id == wid).unwrap().1);
                        ViewportWindow {
                            handle: handle.clone(),
                            wid,
                            wsid: None,
                            from: frame,
                            to: world,
                            fixed,
                            announced: false,
                            leased: false,
                            frame,
                            move_from: CGPoint::ZERO,
                            txid: TransactionId::default(),
                        }
                    })
                    .collect(),
                gesture: None,
                active: true,
                identity: CameraIdentity {
                    space: SpaceId::new(1),
                    workspace: VirtualWorkspaceId::default(),
                    layout,
                },
                events: None,
                state,
                display: 1,
                animate: true,
                scale: 1.0,
                store: WindowTxStore::new(),
                interval: Duration::from_secs_f64(1.0 / 60.0),
                next_sample: None,
                bound: None,
            }
        };
        let mut control = PresenterControl::default();
        let native = vec![
            (hidden, rect(0.0, 0.0, 1000.0, 800.0)),
            (visible, rect(1000.0, 0.0, 1000.0, 800.0)),
        ];
        system
            .focus(layout, crate::layout_engine::systems::Focus::Select(visible))
            .handled;
        let mut manager = AnimationManager::new();
        let camera = make_camera(&system, &native, &control);
        let state = camera.state.clone();
        manager.handle_message(Message::Camera(Box::new(camera)));
        assert_eq!(camera_mut(&mut manager).unwrap().presentation.offset(), 0.0);
        let started = Instant::now();
        manager.tick_at(started + Duration::from_millis(50));
        let offset = camera_mut(&mut manager).unwrap().presentation.offset();
        assert!(
            offset > 0.0 && offset < 1000.0,
            "focus changes must still animate"
        );
        manager.tick_at(started + Duration::from_secs(2));
        system.commit_presented_viewport(layout, &state.lock().viewport);
        manager.publish_frames(&mut control, false);
        manager.retire();
        assert!(manager.motions.is_empty());

        // The completed animation parked the first window at -1000. macOS
        // reports it 40 points farther right. A click in the selected window
        // must not turn that native correction into a new viewport position.
        let native = vec![
            (hidden, rect(-960.0, 0.0, 1000.0, 800.0)),
            (visible, rect(0.0, 0.0, 1000.0, 800.0)),
        ];
        system
            .focus(layout, crate::layout_engine::systems::Focus::Select(visible))
            .handled;
        manager.handle_message(Message::Camera(Box::new(make_camera(
            &system, &native, &control,
        ))));
        assert_eq!(
            camera_mut(&mut manager).unwrap().presentation.offset(),
            1000.0,
            "an unchanged viewport must keep its completed offset"
        );
        manager.tick_at(Instant::now() + Duration::from_millis(16));
        let camera = camera_mut(&mut manager).unwrap();
        assert_eq!(
            camera.windows.iter().find(|w| w.wid == visible).unwrap().frame,
            rect(0.0, 0.0, 1000.0, 800.0)
        );
        assert_eq!(camera.presentation.offset(), 1000.0);
        assert!(!manager.has_work(), "a click must not start another scroll");

        // Reorders commit immediately, but both windows start at their last
        // publication, including when another reorder interrupts the swap.
        let Motion::Viewport(mut old) = manager.motions.pop().unwrap() else {
            panic!("viewport");
        };
        for direction in [Direction::Left, Direction::Right] {
            let before: Vec<_> = old.windows.iter().map(|w| (w.wid, w.frame)).collect();
            assert!(
                system
                    .edit(layout, crate::layout_engine::systems::LayoutEdit::Move {
                        direction,
                        has_display_neighbor: false
                    })
                    .changed()
            );
            let (_, targets) = system.presentation(layout).unwrap();
            let targets: Vec<_> = targets.collect();
            let moved = targets.iter().find(|(wid, _, _)| *wid == visible).unwrap().1;
            let neighbor = targets.iter().find(|(wid, _, _)| *wid == hidden).unwrap().1;
            assert_eq!(moved.origin.x < neighbor.origin.x, direction == Direction::Left);
            let started = Instant::now();
            let mut next = make_camera(&system, &before, &control);
            next.replace(Some(old));
            next.begin();
            next.sample(started);
            for window in &next.windows {
                assert_eq!(
                    window.frame.origin,
                    before.iter().find(|(id, _)| *id == window.wid).unwrap().1.origin
                );
                assert_eq!(window.frame.size, window.to.size);
            }
            next.sample(started + Duration::from_millis(40));
            assert!(next.active);
            let neighbor = next.windows.iter().find(|window| window.wid == hidden).unwrap();
            assert_ne!(
                neighbor.frame.origin,
                before.iter().find(|(id, _)| *id == hidden).unwrap().1.origin
            );
            old = next;
        }
        old.sample(Instant::now() + Duration::from_secs(2));
        assert!(!old.active);
        for window in &old.windows {
            assert_eq!(
                window.frame,
                old.presentation.target_frame(window.to, window.fixed, old.scale)
            );
            assert!(!window.leased);
        }
        manager.motions.push(Motion::Viewport(old));
        manager.publish_frames(&mut control, false);
        manager.retire();
        assert!(manager.motions.is_empty());
        let before: Vec<_> =
            control.frames.iter().map(|(wid, (_, frame))| (*wid, *frame)).collect();
        assert!(
            system
                .edit(layout, crate::layout_engine::systems::LayoutEdit::Move {
                    direction: Direction::Left,
                    has_display_neighbor: false
                })
                .changed()
        );
        let started = Instant::now();
        let mut next = make_camera(&system, &before, &control);
        next.replace(None);
        next.sample(started);
        for window in &next.windows {
            assert_eq!(
                window.frame.origin,
                before.iter().find(|(id, _)| *id == window.wid).unwrap().1.origin
            );
        }

        // Unequal widths: move the first of three columns past its neighbor.
        next.sample(Instant::now() + Duration::from_secs(2));
        system.commit_presented_viewport(layout, &next.state.lock().viewport);
        system
            .edit(layout, crate::layout_engine::systems::LayoutEdit::Resize {
                amount: -0.4,
                orientation: ResizeOrientation::Horizontal,
            })
            .discard();
        system.update(crate::layout_engine::systems::WindowChange::Add(
            layout,
            WindowId::new(1, 3),
            None,
        ));
        system
            .focus(layout, crate::layout_engine::systems::Focus::Select(visible))
            .handled;
        let before: Vec<_> =
            crate::layout_engine::systems::scrolling::tests::presented_frames(&system, layout)
                .collect();
        let mut old = make_camera(&system, &before, &PresenterControl::default());
        old.replace(None);
        old.sample(Instant::now() + Duration::from_secs(2));
        system.commit_presented_viewport(layout, &old.state.lock().viewport);
        let before: Vec<_> = old.windows.iter().map(|w| (w.wid, w.frame)).collect();
        assert!(
            system
                .edit(layout, crate::layout_engine::systems::LayoutEdit::Move {
                    direction: Direction::Right,
                    has_display_neighbor: false
                })
                .changed()
        );
        assert_eq!(system.window_slot(layout, visible), Some(vec![1, 0]));
        let started = Instant::now();
        let mut next = make_camera(&system, &before, &PresenterControl::default());
        next.replace(Some(old));
        next.sample(started);
        for window in &next.windows {
            assert_eq!(
                window.frame,
                before.iter().find(|(id, _)| *id == window.wid).unwrap().1
            );
        }
        next.sample(started + Duration::from_millis(40));
        let neighbor = next.windows.iter().find(|w| w.wid == WindowId::new(1, 3)).unwrap();
        assert!(
            neighbor.frame.origin.x
                < before.iter().find(|(id, _)| *id == neighbor.wid).unwrap().1.origin.x
        );

        // Removing a preceding column rebases an in-flight camera. Preserve
        // both its position in the new coordinates and its ongoing velocity.
        system.commit_presented_viewport(layout, &next.state.lock().viewport);
        system.update(crate::layout_engine::systems::WindowChange::Remove(
            WindowId::new(1, 3),
        ));
        system.scroll_by_delta(layout, 0.1);
        let mut replacement = make_camera(&system, &before, &PresenterControl::default());
        assert!(!replacement.presentation.animated());
        let delta = replacement.presentation.offset() - next.presentation.offset();
        assert_eq!(delta, -1000.0);
        let (position, velocity) = next.presentation.position_velocity(started);
        assert_ne!(velocity, 0.0);
        replacement.replace(Some(next));
        let handoff = replacement.presentation.snapshot(started);
        assert!((handoff.offset - position - delta).abs() < 1e-9);
        assert!((handoff.velocity - velocity).abs() < 1e-9);
    }

    #[test]
    fn generic_camera_drag_handoffs_fence_old_frames_and_retire_work() {
        use crate::layout_engine::systems::ScrollingLayoutSystem;
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(animation(
            &handle,
            wid,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(100.0, 0.0, 10.0, 10.0),
        )));
        collect_requests(&mut rx);
        let now = transition_state(&manager).unwrap().started + Duration::from_millis(100);
        manager.tick_at(now);
        let Request::InteractiveFramesPending(old_wake) = rx.try_recv().unwrap().1 else {
            panic!("wake");
        };
        let mut system = ScrollingLayoutSystem::new(&Default::default());
        let layout = system.create_layout();
        system.update(crate::layout_engine::systems::WindowChange::Add(
            layout, wid, None,
        ));
        system.prepare_layout(
            layout,
            rect(0.0, 0.0, 1000.0, 800.0),
            &Default::default(),
            &Default::default(),
        );
        system.begin_viewport_gesture(layout, now);
        let store = WindowTxStore::new();
        let wsid = WindowServerId::new(1);
        let (presentation, base_frame) = {
            let (presentation, mut frames) = system.presentation(layout).unwrap();
            (presentation, frames.next().unwrap().1)
        };
        let viewport = presentation.snapshot(now);
        let camera = CameraAnimation {
            presentation,
            movement: None,
            windows: vec![ViewportWindow {
                handle: handle.clone(),
                wid,
                wsid: Some(wsid),
                from: rect(0.0, 0.0, 10.0, 10.0),
                to: base_frame,
                fixed: false,
                announced: false,
                leased: false,
                frame: rect(0.0, 0.0, 10.0, 10.0),
                move_from: CGPoint::ZERO,
                txid: TransactionId::default(),
            }],
            gesture: None,
            active: true,
            identity: CameraIdentity {
                space: SpaceId::new(1),
                workspace: VirtualWorkspaceId::default(),
                layout,
            },
            events: None,
            state: Arc::new(Mutex::new(PresentedCamera {
                viewport,
                gesture: None,
                active: true,
                stopped: false,
            })),
            display: 1,
            animate: false,
            scale: 2.0,
            store: store.clone(),
            interval: Duration::from_secs_f64(1.0 / 60.0),
            next_sample: None,
            bound: None,
        };
        manager.handle_message(Message::Camera(Box::new(camera)));
        assert!(transition_state(&manager).is_none());
        let Request::CancelWindowAnimation(_, through, _) = rx.try_recv().unwrap().1 else {
            panic!("cancel");
        };
        assert!(matches!(
            rx.try_recv().unwrap().1,
            Request::BeginWindowAnimation(id, FrameSource::Viewport, _) if id == wid
        ));
        // A native camera frame reuses the old outstanding generic wake.
        camera_mut(&mut manager).unwrap().windows[0].to.origin.x += 0.5;
        camera_mut(&mut manager).unwrap().sample(now);
        assert!(rx.try_recv().is_err());
        old_wake.drain_with(|id, frame, _, _, source, sequence, _| {
            assert_eq!(id, wid);
            assert_eq!(source, FrameSource::Viewport);
            assert!(sequence > through);
            assert_eq!(
                frame.origin.x.fract().abs(),
                0.5,
                "camera must use its cached 2x scale"
            );
        });
        let presentation_txid = store.get(&wsid).unwrap().txid;
        // Camera work remains eligible on consecutive 120Hz input refreshes.
        for tick in 1..=2 {
            let camera = camera_mut(&mut manager).unwrap();
            camera.presentation.update(0.001, Duration::from_millis(tick * 8));
            camera.sample(now + Duration::from_secs_f64(tick as f64 / 120.0));
            assert_eq!(collect_requests(&mut rx).len(), 1);
            assert_eq!(
                store.get(&wsid).unwrap().txid,
                presentation_txid,
                "display sampling cannot advance transactions"
            );
            assert_eq!(
                store.get(&wsid).unwrap().target(),
                None,
                "free gestures have no semantic target"
            );
        }
        camera_mut(&mut manager)
            .unwrap()
            .presentation
            .update(0.001, Duration::from_millis(30));
        camera_mut(&mut manager).unwrap().sample(now + Duration::from_millis(30));
        let Request::InteractiveFramesPending(old_wake) = rx.try_recv().unwrap().1 else {
            panic!("wake");
        };
        manager.handle_message(Message::Stop(vec![wid]));
        let Request::CancelWindowAnimation(_, through, _) = rx.try_recv().unwrap().1 else {
            panic!("cancel");
        };
        let dragged = rect(12.0, 34.0, 10.0, 10.0);
        handle.send_interactive_frame(
            wid,
            dragged,
            false,
            TransactionId::default(),
            FrameSource::Drag,
        );
        camera_mut(&mut manager).unwrap().sample(now + Duration::from_secs(1));
        assert!(!manager.has_work());
        assert!(rx.try_recv().is_err());
        old_wake.drain_with(|_, frame, _, _, source, sequence, _| {
            assert_eq!(frame, dragged);
            assert_eq!(source, FrameSource::Drag);
            assert!(sequence > through);
        });
        system.cancel_viewport_gesture(layout);
        {
            let c = camera_mut(&mut manager).unwrap();
            let (presentation, mut frames) = system.presentation(layout).unwrap();
            c.presentation = presentation;
            let mut base_frame = frames.next().unwrap().1;
            base_frame.origin.x += 0.5;
            c.windows.push(ViewportWindow {
                handle,
                wid,
                wsid: None,
                from: dragged,
                to: base_frame,
                fixed: false,
                announced: false,
                leased: false,
                frame: dragged,
                move_from: CGPoint::ZERO,
                txid: TransactionId::default(),
            });
            c.active = true;
            c.begin();
            collect_requests(&mut rx);
            c.sample(now);
            assert!(!c.active, "instant target must retire immediately");
        }
        let requests = collect_requests(&mut rx);
        let Observed::Frame { frame, .. } = requests[0] else {
            panic!("frame");
        };
        assert_eq!(frame.origin.x.fract().abs(), 0.5);
        assert!(
            matches!(requests[1], Observed::Request(Request::EndWindowAnimation(id, _)) if id == wid)
        );

        // A completed camera must wake semantic reconciliation and leave the
        // presenter even when no new reactor command arrives.
        let idx = manager.motions.iter().position(|m| matches!(m, Motion::Viewport(_))).unwrap();
        let Motion::Viewport(mut camera) = manager.motions.swap_remove(idx) else {
            panic!("viewport");
        };
        // Removing completed cameras must not make the next focus jump instant.
        system.scroll_by_delta(layout, 1.0);
        camera.presentation = system.presentation(layout).unwrap().0;
        camera.animate = true;
        camera.active = true;
        let before = camera.windows[0].frame;
        let restarted = Instant::now();
        camera.replace(None);
        assert_eq!(
            camera.presentation.frame_at_offset(
                camera.windows[0].to,
                false,
                2.0,
                camera.presentation.offset()
            ),
            before
        );
        let target = camera.presentation.target();
        let from = camera.presentation.offset();
        assert_ne!(from, target, "next camera must start at the displayed position");
        camera.sample(restarted + Duration::from_millis(50));
        let current = camera.presentation.offset();
        assert!(
            (current - from) * (target - from) > 0.0 && (target - current) * (target - from) > 0.0
        );
        camera.sample(restarted + Duration::from_secs(1));
        assert!(!camera.active);
        assert_eq!(camera.presentation.offset(), target);
        collect_requests(&mut rx);
        camera.animate = false;
        camera.active = true;
        let expected_final = camera.windows[0].frame;
        let (sender, commands_rx) = AnimationSender::channel();
        let (events, mut events_rx) = crate::actor::channel();
        camera.events = Some(events);
        let state = camera.state.clone();
        state.lock().active = true;
        let runner = std::thread::spawn(move || AnimationManager::run(commands_rx));
        sender.send(Message::Camera(Box::new(camera))).unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        while state.lock().active && Instant::now() < deadline {
            std::thread::yield_now();
        }
        assert!(
            !state.lock().active,
            "completion cannot depend on another reactor event"
        );
        assert_eq!(sender.control.lock().frames[&wid].1, expected_final);
        drop(sender);
        runner.join().unwrap();
        assert!(matches!(
            events_rx.try_recv().unwrap().1,
            super::super::Event::CameraFinished
        ));
        let terminal = collect_requests(&mut rx);
        assert!(matches!(terminal.as_slice(), [
            Observed::Request(Request::BeginWindowAnimation(_, FrameSource::Viewport, _)),
            Observed::Frame { frame, .. },
            Observed::Request(Request::EndWindowAnimation(_, _))
        ] if *frame == expected_final));
    }

    #[test]
    fn display_transfer_resets_scrolling_frames_and_preserves_tiling() {
        use rift_protocol::DisplaySelector;

        use super::super::testing::*;
        use super::super::{Command, Event, ReactorCommand};
        use crate::common::config::LayoutMode;
        use crate::layout_engine::LayoutCommand;

        let (mut apps, mut reactor) = test_context();
        let spaces = [SpaceId::new(1), SpaceId::new(2)];
        let screens = [rect(0., 0., 1000., 800.), rect(0., -1000., 1000., 800.)];
        reactor.handle_event(space_state_event(screens.to_vec(), spaces.map(Some).to_vec()));
        apps.make_app_and_settle(&mut reactor, 1, make_windows(2));
        for space in spaces {
            reactor.space_state.command_space = Some(space);
            reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                workspace: None,
                mode: LayoutMode::Scrolling,
            });
        }
        let wid = WindowId::new(1, 1);
        let (sender, mut receiver) = AnimationSender::channel();
        reactor.animation_tx = Some(sender);
        let handle = reactor.apps[&1].handle.clone();
        for turn in 0..4 {
            let source = turn % 2;
            let target = 1 - source;
            reactor.space_state.command_space = Some(spaces[source]);
            let retained = rect(20., screens[source].origin.y + 30., 400., 500.);
            reactor
                .animation_tx
                .as_ref()
                .unwrap()
                .control
                .lock()
                .frames
                .insert(wid, (handle.clone(), retained));
            // Within a Space, a new camera must preserve the last publication.
            reactor
                .present_camera(
                    spaces[source],
                    true,
                    None,
                    None,
                    scrolling_bounds(&reactor, spaces[source]),
                )
                .unwrap();
            let Message::Camera(source_camera) = receiver.commands.try_recv().unwrap() else {
                panic!("expected source camera");
            };
            assert_eq!(
                source_camera.windows.iter().find(|w| w.wid == wid).unwrap().frame,
                retained
            );
            // Leave older work queued across the cancellation fence.
            reactor
                .animation_tx
                .as_ref()
                .unwrap()
                .send(Message::Camera(source_camera))
                .unwrap();
            let uuid = reactor
                .space_state
                .screen_by_space(spaces[target])
                .unwrap()
                .display_uuid
                .clone();
            reactor.handle_event(Event::Command(Command::Reactor(
                ReactorCommand::MoveWindowToDisplay {
                    selector: if turn % 2 == 0 {
                        DisplaySelector::Uuid(uuid)
                    } else {
                        DisplaySelector::Direction(rift_protocol::Direction::Down)
                    },
                    window_id: Some(1),
                },
            )));
            let queued: Vec<_> = receiver.commands.try_iter().collect();
            let stop = queued
                .iter()
                .position(|m| matches!(m, Message::Stop(ids) if ids == &[wid]))
                .expect("transfer must fence the source presentation");
            let destination = queued
                .iter()
                .position(|m| matches!(m, Message::Camera(c) if c.identity.space == spaces[target]))
                .expect("destination camera");
            assert!(stop < destination);
            let Message::Camera(camera) = &queued[destination] else {
                unreachable!()
            };
            let window = camera.windows.iter().find(|w| w.wid == wid).unwrap();
            assert_eq!(
                window.frame, window.from,
                "start from the destination transfer frame"
            );
            assert!(window.frame.origin.y >= screens[target].origin.y);
            assert!(window.frame.origin.y < screens[target].max().y);
            let wsid = reactor.windows.window(wid).unwrap().info.sys_id.unwrap();
            reactor.handle_event(Event::WindowServerAppeared(
                wsid,
                spaces[source],
                super::super::SpaceEventKind::User,
            ));
            assert_eq!(reactor.assigned_space_for_window_id(wid), Some(spaces[target]));
            for (index, space) in spaces.into_iter().enumerate() {
                let gaps = reactor.config.settings.layout.gaps.clone();
                let layout = reactor.layout_manager.layout_engine.calculate_layout(
                    space,
                    screens[index],
                    &gaps,
                    Default::default(),
                );
                assert_eq!(layout.iter().any(|(id, _)| *id == wid), index == target);
            }
            let state = camera.state.clone();
            for message in queued {
                reactor.animation_tx.as_ref().unwrap().send(message).unwrap();
            }
            let runner = std::thread::spawn(move || AnimationManager::run(receiver));
            let deadline = Instant::now() + Duration::from_secs(2);
            while state.lock().active && Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert!(!state.lock().active, "destination camera must run after Stop");
            let control = reactor.animation_tx.as_ref().unwrap().control.lock();
            assert!(!control.cancelled.contains(&wid));
            assert!(control.frames[&wid].1.origin.y < screens[target].max().y);
            drop(control);
            reactor.animation_tx.take();
            runner.join().unwrap();
            let (sender, next_receiver) = AnimationSender::channel();
            reactor.animation_tx = Some(sender);
            receiver = next_receiver;
        }
    }

    #[test]
    fn space_snapshot_preserves_animation_until_presentation_changes() {
        use super::super::testing::*;
        use crate::actor::reactor::Event;

        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let Event::SpaceStateChanged(mut snapshot) =
            space_state_event(vec![rect(0., 0., 1000., 800.)], vec![Some(space)])
        else {
            unreachable!()
        };
        reactor.handle_event(Event::SpaceStateChanged(snapshot.clone()));
        apps.make_app_and_settle(&mut reactor, 1, make_windows(1));
        let wid = WindowId::new(1, 1);
        let (sender, receiver) = AnimationSender::channel();
        let frame = rect(10., 10., 500., 400.);
        sender
            .control
            .lock()
            .frames
            .insert(wid, (reactor.apps[&1].handle.clone(), frame));
        let control = Arc::clone(&sender.control);
        reactor.animation_tx = Some(sender);
        for revision in [snapshot.revision, snapshot.revision.saturating_sub(1)] {
            let mut restated = snapshot.clone();
            restated.revision = revision;
            reactor.handle_event(Event::SpaceStateChanged(restated));
            assert!(control.lock().frames.contains_key(&wid));
            assert!(
                receiver.commands.try_iter().all(|message| !matches!(message, Message::Stop(_)))
            );
        }
        snapshot.revision += 1;
        reactor.handle_event(Event::SpaceStateChanged(snapshot.clone()));
        assert!(control.lock().frames.contains_key(&wid));
        assert!(receiver.commands.try_iter().all(|message| !matches!(message, Message::Stop(_))));

        snapshot.revision += 1;
        snapshot.destroyed_spaces.insert(space);
        reactor.handle_event(Event::SpaceStateChanged(snapshot));
        assert!(!control.lock().frames.contains_key(&wid));
        assert!(receiver.commands.try_iter().any(|message| matches!(message, Message::Stop(_))));
    }

    #[test]
    fn cancellation_discards_pending_frames_and_does_not_replay_the_target() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let (sender, commands_rx) = AnimationSender::channel();
        let runner = std::thread::spawn(move || AnimationManager::run(commands_rx));
        sender
            .send(Message::Replace(animation(
                &handle,
                wid,
                rect(0.0, 0.0, 10.0, 10.0),
                rect(100.0, 50.0, 10.0, 10.0),
            )))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);
        // Leave the display wake outstanding so cancellation must discard it.
        while !sender
            .control
            .lock()
            .frames
            .get(&wid)
            .is_some_and(|(_, frame)| frame.origin.x > 0.0)
            && Instant::now() < deadline
        {
            std::thread::yield_now();
        }
        let frames = sender.cancel(vec![wid]);
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].0, wid);
        assert!(frames[0].1.origin.x > 0.0 && frames[0].1.origin.x < 100.0);
        drop(sender);
        runner.join().unwrap();
        let requests = collect_requests(&mut rx);
        assert!(requests.iter().any(
            |r| matches!(r, Observed::Request(Request::CancelWindowAnimation(id, _, _)) if *id == wid)
        ));
        assert!(
            requests.iter().all(|r| matches!(
                r,
                Observed::Request(
                    Request::BeginWindowAnimation(_, FrameSource::Ordinary, _)
                        | Request::CancelWindowAnimation(..)
                )
            )),
            "cancelled frames and the target cannot be replayed: {requests:?}"
        );
    }

    #[test]
    fn replacement_uses_last_animated_frame_for_continuing_windows() {
        let (tx, mut rx) = crate::actor::channel();
        let handle = AppThreadHandle::new_for_test(tx);
        let wid = WindowId::new(1, 1);
        let first = animation(
            &handle,
            wid,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(50.0, 60.0, 10.0, 10.0),
        );
        let second = animation(
            &handle,
            wid,
            rect(50.0, 60.0, 10.0, 10.0),
            rect(80.0, 90.0, 10.0, 10.0),
        );

        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(first));
        assert!(matches!(
            collect_requests(&mut rx).as_slice(),
            [Observed::Request(Request::BeginWindowAnimation(req_wid, FrameSource::Ordinary, _))] if *req_wid == wid
        ));

        let tick = transition_state(&manager).unwrap().sampled + Duration::from_millis(30);
        manager.tick_at(tick);
        let active = transition_state(&manager).unwrap();
        let continuing_frame = active.animation.windows[0].frame;
        assert_animation_pos(&collect_requests(&mut rx)[0], wid, continuing_frame.origin);

        manager.handle_message(Message::Replace(second));
        assert!(collect_requests(&mut rx).is_empty());

        let resumed_start = transition_state(&manager).unwrap().animation.windows[0].from;
        assert_eq!(resumed_start, continuing_frame);

        // The presenter publishes immediately after a replacement, before the
        // next display tick. Queries and subsequent layouts must see the last
        // displayed frame rather than the new command's stale starting frame.
        let mut control = PresenterControl::default();
        manager.publish_frames(&mut control, true);
        assert_eq!(control.frame(wid, CGRect::ZERO), continuing_frame);

        let tick = transition_state(&manager).unwrap().sampled + Duration::from_millis(30);
        manager.tick_at(tick);
        let expected_next = get_frame(resumed_start, rect(80.0, 90.0, 10.0, 10.0), 0.1).round();
        assert_animation_pos(&collect_requests(&mut rx)[0], wid, expected_next.origin);
    }

    fn animation_contains(manager: &AnimationManager, wid: WindowId) -> bool {
        transition_state(manager).is_some_and(|a| a.animation.windows.iter().any(|w| w.wid == wid))
    }

    #[test]
    fn replacement_only_restarts_changed_windows() {
        let (tx, mut rx) = crate::actor::channel();
        let handle = AppThreadHandle::new_for_test(tx);
        let wid1 = WindowId::new(1, 1);
        let wid2 = WindowId::new(1, 2);
        let wid3 = WindowId::new(1, 3);
        let mut first = empty_animation();
        first.add_window(
            &handle,
            wid1,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(50.0, 60.0, 10.0, 10.0),
            TransactionId::default(),
        );
        first.add_window(
            &handle,
            wid2,
            rect(10.0, 0.0, 10.0, 10.0),
            rect(60.0, 60.0, 10.0, 10.0),
            TransactionId::default(),
        );
        let mut second = empty_animation();
        second.add_window(
            &handle,
            wid1,
            rect(50.0, 60.0, 10.0, 10.0),
            rect(80.0, 90.0, 10.0, 10.0),
            TransactionId::default(),
        );
        second.add_window(
            &handle,
            wid3,
            rect(20.0, 0.0, 10.0, 10.0),
            rect(90.0, 90.0, 10.0, 10.0),
            TransactionId::default(),
        );

        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(first));
        assert_eq!(collect_requests(&mut rx).len(), 2);
        manager.handle_message(Message::Replace(second));

        let requests = collect_requests(&mut rx);
        assert_eq!(requests.len(), 1);
        assert!(matches!(
            requests[0],
            Observed::Request(Request::BeginWindowAnimation(req_wid, FrameSource::Ordinary, _)) if req_wid == wid3
        ));
        assert!(animation_contains(&manager, wid2));

        let carried = transition_state(&manager)
            .unwrap()
            .animation
            .windows
            .iter()
            .find(|w| w.wid == wid2)
            .unwrap();
        assert_eq!(carried.to, rect(60.0, 60.0, 10.0, 10.0));
    }

    #[test]
    fn repeated_targets_and_unrelated_retargets_keep_curve_progress_and_cadence() {
        let (a, mut rx) = AppThreadHandle::channel();
        let (b, _other) = AppThreadHandle::channel();
        let first = WindowId::new(1, 1);
        let other = WindowId::new(2, 1);
        let tile = |x| rect(x, 0., 100., 100.);
        let mut manager = AnimationManager::new();
        let mut initial = Animation::new(50., 0.1, AnimationEasing::Linear);
        initial.add_window(&a, first, tile(0.), tile(100.), TransactionId::default());
        manager.handle_message(Message::Replace(initial));
        let start = transition_state(&manager).unwrap().sampled;
        let step = Duration::from_millis(20);
        let initial = collect_requests(&mut rx);
        assert!(matches!(initial[1], Observed::Frame { set_size: false, .. }));
        for i in 1..=5 {
            let mut next = Animation::new(50., 0.1, AnimationEasing::Linear);
            if i % 2 == 0 {
                next.add_window(&a, first, tile(100.), tile(100.), TransactionId::default());
            }
            next.add_window(
                &b,
                other,
                tile(0.),
                tile(i as f64 * 10.),
                TransactionId::default(),
            );
            manager.handle_message(Message::Replace(next));
            assert_eq!(transition_state(&manager).unwrap().next_sample, start + step * i);
            manager.tick_at(start + step * i);
        }
        let requests = collect_requests(&mut rx);
        assert_animation_pos(&requests[0], first, tile(100.).origin);
        assert!(
            matches!(requests.as_slice(), [_, Observed::Request(Request::EndWindowAnimation(w, _))] if *w == first)
        );
        assert!(manager.has_work());
    }

    #[test]
    fn replacement_does_not_carry_over_explicitly_handled_windows() {
        let (tx, mut rx) = crate::actor::channel();
        let handle = AppThreadHandle::new_for_test(tx);
        let wid1 = WindowId::new(1, 1);
        let wid2 = WindowId::new(1, 2);
        let mut first = empty_animation();
        first.add_window(
            &handle,
            wid1,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(50.0, 60.0, 10.0, 10.0),
            TransactionId::default(),
        );
        first.add_window(
            &handle,
            wid2,
            rect(10.0, 0.0, 10.0, 10.0),
            rect(60.0, 60.0, 10.0, 10.0),
            TransactionId::default(),
        );
        let mut second = empty_animation();
        second.add_window(
            &handle,
            wid1,
            rect(50.0, 60.0, 10.0, 10.0),
            rect(80.0, 90.0, 10.0, 10.0),
            TransactionId::default(),
        );
        second.mark_handled(wid2);

        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(first));
        let _ = collect_requests(&mut rx);
        manager.handle_message(Message::Replace(second));

        assert!(!animation_contains(&manager, wid2));
    }

    #[test]
    fn instant_retarget_supersedes_pending_motion_without_resizing() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let mut manager = AnimationManager::new();
        let mut first = Animation::new(0., 0.3, AnimationEasing::Linear);
        let from = rect(0., 0., 100., 100.);
        let to = rect(300., 0., 100., 100.);
        first.add_window(&handle, wid, from, to, TransactionId::default());
        manager.handle_message(Message::Replace(first));
        let mut next = Animation::new(0., 0., AnimationEasing::Spring);
        next.add_window(&handle, wid, to, from, TransactionId::default());
        manager.handle_message(Message::Replace(next));

        let requests = collect_requests(&mut rx);
        assert!(matches!(requests.as_slice(), [
            Observed::Request(Request::BeginWindowAnimation(..)),
            Observed::Frame { .. },
            Observed::Request(Request::EndWindowAnimation(..)),
        ]));
        assert_animation_pos(&requests[1], wid, from.origin);
        assert!(!manager.has_work());
    }

    #[test]
    fn bsp_window_close_smoothly_animates_remaining_tile_size() {
        use super::super::testing::*;
        use crate::actor::reactor::Event;
        use crate::common::config::LayoutMode;
        use crate::layout_engine::LayoutCommand;

        let (mut apps, mut reactor) = test_context();
        let space = SpaceId::new(1);
        let screen = rect(0., 0., 1000., 800.);
        apps.make_app_and_settle_on_screen(&mut reactor, screen, space, 1, make_windows(2));
        reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
            workspace: None,
            mode: LayoutMode::Bsp,
        });
        apps.simulate_until_quiet(&mut reactor);

        let left = WindowId::new(1, 1);
        let right = WindowId::new(1, 2);
        let start_frame = reactor.windows.window(left).unwrap().frame_monotonic;
        assert!(start_frame.size.width < screen.size.width);

        reactor.config.settings.animate = true;
        reactor.config.settings.animation_fps = 0.0;
        reactor.config.settings.animation_duration = 0.15;
        reactor.config.settings.animation_easing = AnimationEasing::EaseOutCubic;

        let (sender, receiver) = AnimationSender::channel();
        reactor.animation_tx = Some(sender);
        apps.requests();

        reactor.handle_event(Event::WindowDestroyed(right));
        let mut manager = AnimationManager::new();
        let message = receiver
            .commands
            .try_iter()
            .find(|m| matches!(m, Message::Replace(_)))
            .expect("closing right BSP window must schedule transition");
        manager.handle_message(message);
        let start = transition_state(&manager).unwrap().started;
        let refresh = Duration::from_secs_f64(1.0 / 120.0);

        let mut widths = Vec::new();
        for ms in [30, 60, 90, 120, 150] {
            manager.tick_near(start + Duration::from_millis(ms), Some(refresh));
            let frame = apps
                .requests()
                .into_iter()
                .filter_map(|req| match req {
                    Request::InteractiveFramesPending(queue) => {
                        let mut got = None;
                        queue.drain_with(|wid, frame, set_size, _, _, _, _| {
                            if wid == left {
                                assert!(set_size, "resize step must request set_size");
                                assert_eq!(
                                    frame.origin, start_frame.origin,
                                    "fixed corner must not drift during resize"
                                );
                                got = Some(frame.size.width);
                            }
                        });
                        got
                    }
                    _ => None,
                })
                .last()
                .expect("expected smooth intermediate resize frame");
            widths.push(frame);
        }
        assert!(widths[0] > start_frame.size.width && widths[0] < screen.size.width);
        assert!(widths.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(widths[4], screen.size.width);
        assert!(!manager.has_work());
    }

    #[test]
    fn spring_publishes_immediately_is_framerate_independent_and_never_overshoots() {
        let mut trajectories = Vec::new();
        for refresh_hz in [60.0_f64, 120.0_f64] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let wid = WindowId::new(1, 1);
            let from = rect(0.0, 0.0, 720.0, 900.0);
            let to = rect(0.0, 0.0, 1440.0, 900.0);
            let mut anim = Animation::new(0.0, 0.3, AnimationEasing::Spring);
            anim.add_window(&handle, wid, from, to, TransactionId::default());

            let mut manager = AnimationManager::new();
            let refresh = Duration::from_secs_f64(1.0 / refresh_hz);
            manager.refresh = Some(refresh);
            manager.handle_message(Message::Replace(anim));

            let initial = collect_requests(&mut rx);
            assert!(
                matches!(initial.as_slice(), [
                    Observed::Request(Request::BeginWindowAnimation(id, FrameSource::Ordinary, _)),
                    Observed::Frame { wid: f_id, frame, set_size: true, .. }
                ] if *id == wid && *f_id == wid && frame.size.width > from.size.width && frame.size.width < to.size.width),
                "cold spring start must immediately publish the first moved frame: {initial:?}"
            );

            let origin_time = transition_state(&manager).unwrap().started;
            let sample_at = origin_time + Duration::from_millis(100);
            let mut t = transition_state(&manager).unwrap().sampled;
            while t < sample_at {
                t = (t + refresh).min(sample_at);
                manager.tick_near(t, Some(refresh));
                collect_requests(&mut rx);
            }
            let mid_continuous = transition_state(&manager).unwrap().animation.windows[0].from;
            trajectories.push(mid_continuous.size.width);

            // At t = duration/3 (u = 3.0), critically damped spring is ~80% across.
            let progress = (mid_continuous.size.width - 720.0) / 720.0;
            assert!(
                (0.77..0.83).contains(&progress),
                "expected ~80% progress at duration/3, got {progress:.3}"
            );

            // Critically damped cold starts must never overshoot past target and
            // must settle cleanly right around `duration` (0.3s).
            let mut max_width = mid_continuous.size.width;
            for _ in 0..40 {
                t += refresh;
                manager.tick_near(t, Some(refresh));
                if let Some(active) = transition_state(&manager) {
                    max_width = max_width.max(active.animation.windows[0].from.size.width);
                } else {
                    break;
                }
            }
            assert!(
                max_width <= to.size.width + 1e-6,
                "critically damped spring must not overshoot target: max={max_width}, target={}",
                to.size.width
            );
            assert!(
                !manager.has_work(),
                "0.3s spring should settle cleanly without long tail"
            );
            let final_requests = collect_requests(&mut rx);
            assert!(final_requests.iter().any(|r| matches!(
                r,
                Observed::Request(Request::EndWindowAnimation(id, _)) if *id == wid
            )));
        }
        assert!(
            (trajectories[0] - trajectories[1]).abs() < 1e-6,
            "60Hz and 120Hz spring states must match: {trajectories:?}"
        );
    }

    #[test]
    fn spring_retargeting_preserves_momentum_through_reversal() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let refresh = Duration::from_secs_f64(1.0 / 120.0);

        let mut first = Animation::new(0.0, 0.3, AnimationEasing::Spring);
        first.add_window(
            &handle,
            wid,
            rect(0.0, 0.0, 400.0, 400.0),
            rect(1000.0, 0.0, 400.0, 400.0),
            TransactionId::default(),
        );
        let mut manager = AnimationManager::new();
        manager.refresh = Some(refresh);
        manager.handle_message(Message::Replace(first));
        collect_requests(&mut rx);

        let t0 = transition_state(&manager).unwrap().sampled;
        let t1 = t0 + Duration::from_millis(40);
        manager.tick_near(t1, Some(refresh));
        collect_requests(&mut rx);

        let before_reverse = &transition_state(&manager).unwrap().animation.windows[0];
        let x_before = before_reverse.from.origin.x;
        let vx_before = before_reverse.velocity[0];
        assert!(
            vx_before > 1000.0,
            "expected strong rightward momentum, got {vx_before}"
        );

        // Retarget back to 0.0 mid-flight.
        let mut reverse = Animation::new(0.0, 0.3, AnimationEasing::Spring);
        reverse.add_window(
            &handle,
            wid,
            rect(1000.0, 0.0, 400.0, 400.0),
            rect(0.0, 0.0, 400.0, 400.0),
            TransactionId::default(),
        );
        manager.handle_message(Message::Replace(reverse));
        // Retargeting an active spring must not emit an artificial extra lead frame.
        assert!(collect_requests(&mut rx).is_empty());

        let after_retarget = &transition_state(&manager).unwrap().animation.windows[0];
        assert_eq!(after_retarget.from.origin.x, x_before);
        assert_eq!(after_retarget.velocity[0], vx_before);

        // One 8.3ms tick later, positive momentum briefly carries it slightly past x_before before turning back.
        manager.tick_near(t1 + refresh, Some(refresh));
        let x_after_one_tick =
            transition_state(&manager).unwrap().animation.windows[0].from.origin.x;
        assert!(
            x_after_one_tick > x_before,
            "momentum should curve smoothly rather than abruptly reversing"
        );

        // A stalled display advances at most 1/30 s, then resumes at native cadence.
        let stalled = t1 + Duration::from_millis(600);
        manager.tick_near(stalled, Some(refresh));
        let active = transition_state(&manager).unwrap();
        assert_eq!(
            active.animation.windows[0].age,
            refresh + Duration::from_nanos(33_333_333)
        );
        for i in 1..=50 {
            manager.tick_near(stalled + refresh * i, Some(refresh));
        }
        assert!(!manager.has_work());
        let ended = collect_requests(&mut rx);
        assert!(ended.iter().any(|r| matches!(
            r,
            Observed::Frame { wid: id, frame, .. } if *id == wid && *frame == rect(0.0, 0.0, 400.0, 400.0)
        )));
    }

    #[test]
    fn spring_shared_edges_stay_locked_and_leases_end_together() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let left = WindowId::new(1, 1);
        let right = WindowId::new(1, 2);
        let mover = WindowId::new(1, 3);
        let refresh = Duration::from_secs_f64(1.0 / 120.0);

        let mut anim = Animation::new(0.0, 0.3, AnimationEasing::Spring);
        anim.add_window(
            &handle,
            left,
            rect(0.0, 0.0, 720.0, 900.0),
            rect(0.0, 0.0, 480.0, 900.0),
            TransactionId::default(),
        );
        anim.add_window(
            &handle,
            right,
            rect(720.0, 0.0, 720.0, 900.0),
            rect(480.0, 0.0, 960.0, 900.0),
            TransactionId::default(),
        );
        anim.add_window(
            &handle,
            mover,
            rect(100.0, 100.0, 500.0, 400.0),
            rect(110.0, 100.0, 500.0, 400.0),
            TransactionId::default(),
        );

        let mut manager = AnimationManager::new();
        manager.refresh = Some(refresh);
        manager.handle_message(Message::Replace(anim));

        let mut now = transition_state(&manager).unwrap().sampled;
        let mut end_batches = Vec::new();
        for _ in 0..60 {
            let observed = collect_requests(&mut rx);
            let ended_here: Vec<_> = observed
                .iter()
                .filter_map(|r| match r {
                    Observed::Request(Request::EndWindowAnimation(wid, _)) => Some(*wid),
                    _ => None,
                })
                .collect();
            if !ended_here.is_empty() {
                end_batches.push(ended_here);
            }
            for item in observed {
                if let Observed::Frame { wid, frame, set_size, .. } = item
                    && wid == mover
                {
                    assert!(!set_size, "pure move must never emit set_size");
                    assert_eq!(frame.size, CGSize::new(500.0, 400.0));
                }
            }
            if let Some(active) = transition_state(&manager) {
                let left_frame =
                    active.animation.windows.iter().find(|w| w.wid == left).map(|w| w.frame);
                let right_frame =
                    active.animation.windows.iter().find(|w| w.wid == right).map(|w| w.frame);
                if let (Some(l), Some(r)) = (left_frame, right_frame) {
                    assert_eq!(
                        l.origin.x + l.size.width,
                        r.origin.x,
                        "shared divider must stay locked without 1pt gap or overlap"
                    );
                    assert_eq!(
                        r.origin.x + r.size.width,
                        1440.0,
                        "far edge must not overshoot display boundary"
                    );
                }
            } else {
                break;
            }
            now += refresh;
            manager.tick_near(now, Some(refresh));
        }
        assert!(!manager.has_work());
        assert_eq!(
            end_batches.len(),
            1,
            "all windows in a transition should release leases together without mid-flight readback stalls"
        );
        assert_eq!(end_batches[0].len(), 3);
    }

    #[test]
    fn spring_three_tile_rebalance_keeps_both_dividers_locked_every_sample() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let refresh = Duration::from_secs_f64(1.0 / 120.0);
        let tiles = |dividers: [f64; 2]| {
            [
                rect(0.0, 0.0, dividers[0], 900.0),
                rect(dividers[0], 0.0, dividers[1] - dividers[0], 900.0),
                rect(dividers[1], 0.0, 1440.0 - dividers[1], 900.0),
            ]
        };
        let mut frames = tiles([720.0, 1080.0]);
        let targets = tiles([480.0, 840.0]);

        let mut anim = Animation::new(0.0, 0.21, AnimationEasing::Spring);
        for (idx, (from, to)) in frames.into_iter().zip(targets).enumerate() {
            let wid = WindowId::new(1, idx as u32 + 1);
            anim.add_window(&handle, wid, from, to, TransactionId::default());
        }
        let mut manager = AnimationManager::new();
        manager.refresh = Some(refresh);
        manager.handle_message(Message::Replace(anim));

        let mut now = transition_state(&manager).unwrap().sampled;
        while manager.has_work() {
            now += refresh;
            manager.tick_near(now, Some(refresh));
            for observed in collect_requests(&mut rx) {
                if let Observed::Frame { wid, frame, .. } = observed {
                    frames[wid.idx.get() as usize - 1] = frame;
                }
            }
            assert_eq!(frames[0].max().x, frames[1].origin.x, "{frames:?}");
            assert_eq!(frames[1].max().x, frames[2].origin.x, "{frames:?}");
        }
        assert_eq!(frames, targets);
    }

    #[test]
    fn spring_cold_start_phase_locks_to_first_display_tick_without_double_stepping() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let from = rect(0.0, 0.0, 400.0, 400.0);
        let to = rect(1000.0, 0.0, 400.0, 400.0);
        let refresh = Duration::from_secs_f64(1.0 / 120.0);
        let duration = Duration::from_millis(300);

        let mut anim = Animation::new(0.0, duration.as_secs_f64(), AnimationEasing::Spring);
        anim.add_window(&handle, wid, from, to, TransactionId::default());

        let mut manager = AnimationManager::new();
        manager.refresh = Some(refresh);
        manager.handle_message(Message::Replace(anim));
        collect_requests(&mut rx);

        let started = transition_state(&manager).unwrap().started;
        assert_eq!(transition_state(&manager).unwrap().sampled, started + refresh);

        // An early native tick targeting before the immediate first step must not advance twice.
        manager.tick_near(started + refresh - Duration::from_millis(2), Some(refresh));
        assert!(collect_requests(&mut rx).is_empty());

        // A native tick 1 ms after the first step advances by exactly 1 ms, matching
        // a single closed-form evaluation at `refresh + 1 ms`.
        let second_target = started + refresh + Duration::from_millis(1);
        manager.tick_near(second_target, Some(refresh));
        let actual_x = transition_state(&manager).unwrap().animation.windows[0].from.origin.x;

        let mut expected_vel = [0.0; 4];
        let expected_x = SpringStep::new(refresh + Duration::from_millis(1), duration)
            .advance(from, to, &mut expected_vel, [0.5, 0.5])
            .origin
            .x;
        assert!(
            (actual_x - expected_x).abs() < 1e-6,
            "cold start must not double-step on first display tick: actual={actual_x}, expected={expected_x}"
        );
    }

    #[test]
    fn spring_pure_moves_align_to_whole_points_without_resizing() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let from = rect(0.0, 0.0, 500.0, 400.0);
        let to = rect(120.0, 0.0, 500.0, 400.0);
        let refresh = Duration::from_secs_f64(1.0 / 120.0);

        let mut anim = Animation::new(0.0, 0.3, AnimationEasing::Spring);
        anim.add_window(&handle, wid, from, to, TransactionId::default());

        let mut manager = AnimationManager::new();
        manager.refresh = Some(refresh);
        manager.handle_message(Message::Replace(anim));

        let mut now = transition_state(&manager).unwrap().sampled;
        let mut frames_seen = 0;
        for _ in 0..60 {
            for observed in collect_requests(&mut rx) {
                if let Observed::Frame { frame, set_size, .. } = observed {
                    assert!(!set_size, "pure move must never emit set_size");
                    assert_eq!(frame.size, from.size);
                    assert_eq!(
                        frame.origin.x.fract(),
                        0.0,
                        "pure move origin must round to whole points: {frame:?}"
                    );
                    frames_seen += 1;
                }
            }
            if !manager.has_work() {
                break;
            }
            now += refresh;
            manager.tick_near(now, Some(refresh));
        }
        assert!(frames_seen > 1, "expected multiple move frames");
        assert!(!manager.has_work());
    }

    #[test]
    fn native_rate_animation_fps_follows_display_link_without_phase_drops() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let wid = WindowId::new(1, 1);
        let refresh = Duration::from_secs_f64(1.0 / 119.88);
        let mut anim = Animation::new(120.0, 1.0, AnimationEasing::Linear);
        anim.add_window(
            &handle,
            wid,
            rect(0.0, 0.0, 10.0, 10.0),
            rect(1000.0, 0.0, 10.0, 10.0),
            TransactionId::default(),
        );

        let mut manager = AnimationManager::new();
        manager.refresh = Some(refresh);
        manager.handle_message(Message::Replace(anim));
        collect_requests(&mut rx);

        // Start native ticks unaligned (+2 ms after cold start) at 119.88 Hz.
        let mut tick = transition_state(&manager).unwrap().sampled + Duration::from_millis(2);
        let mut emitted = 0;
        for i in 0..30 {
            if i > 0 {
                tick += refresh;
            }
            manager.tick_near(tick, Some(refresh));
            emitted += collect_requests(&mut rx)
                .iter()
                .filter(|r| matches!(r, Observed::Frame { .. }))
                .count();
        }
        assert_eq!(
            emitted, 30,
            "configured fps matching native refresh must not drop ticks on phase offset or drift"
        );

        // Switching directly from 119.88 Hz to 144 Hz must not stall on scheduling debt.
        let faster = Duration::from_secs_f64(1.0 / 144.0);
        tick += faster;
        manager.tick_near(tick, Some(faster));
        let after_switch = collect_requests(&mut rx)
            .iter()
            .filter(|r| matches!(r, Observed::Frame { .. }))
            .count();
        assert_eq!(
            after_switch, 1,
            "refresh switch must not accumulate scheduling debt"
        );

        // Caps below the refresh rate still apply.
        let refresh = Some(Duration::from_secs_f64(1.0 / 120.0));
        assert!(follows_native_refresh(animation_interval(120.0), refresh));
        assert!(!follows_native_refresh(animation_interval(119.0), refresh));
    }

    #[test]
    fn occlusion_accepts_stack_and_fullscreen_pairs_only() {
        let front = rect(0.0, 0.0, 3337.0, 2000.0);
        let stacked = rect(103.0, 0.0, 3337.0, 2000.0);
        let tiled = rect(1720.0, 0.0, 1720.0, 2000.0);
        assert!(occluded_by_cover(front, stacked, tiled, 103.0, true));
        assert!(occluded_by_cover(front, tiled, stacked, 103.0, false));

        let full = rect(0.0, 0.0, 1720.0, 1000.0);
        let half = rect(0.0, 0.0, 860.0, 1000.0);
        assert!(occluded_by_cover(full, full, half, 0.0, true));

        // Swaps, ratio changes and plain splits leave the back window visible.
        for (cover, from, to) in [
            (
                rect(0.0, 0.0, 1000.0, 1000.0),
                rect(1000.0, 0.0, 600.0, 1000.0),
                rect(0.0, 0.0, 700.0, 1000.0),
            ),
            (
                rect(0.0, 0.0, 1200.0, 1000.0),
                rect(1200.0, 0.0, 400.0, 1000.0),
                rect(400.0, 0.0, 1200.0, 1000.0),
            ),
            (
                rect(0.0, 0.0, 1720.0, 2000.0),
                rect(1720.0, 0.0, 1720.0, 2000.0),
                rect(1146.0, 0.0, 2294.0, 2000.0),
            ),
        ] {
            assert!(!occluded_by_cover(cover, from, to, 40.0, true));
        }
    }

    #[test]
    fn slide_overhang_must_not_reach_a_staggered_display() {
        let from = rect(103.0, 0.0, 3337.0, 2000.0);
        let to = rect(1720.0, 0.0, 1720.0, 2000.0);
        let mut edge = FreeRightEdge {
            x: 3440.0,
            other_displays: vec![],
        };
        assert!(edge.can_slide(from, to));

        edge.other_displays.push(rect(3440.0, 1500.0, 1920.0, 1080.0));
        assert!(!edge.can_slide(from, to));
    }

    const FRONT: WindowId = WindowId { pid: 1, idx: NonZeroU32::MIN };

    /// Animates `FRONT` over a sibling whose write waits for it to settle.
    fn covered_animation(
        handle: &AppThreadHandle,
        store: &WindowTxStore,
        front: (CGRect, CGRect),
        back: (CGRect, CGRect),
    ) -> Animation {
        let back_server = WindowServerId::new(2);
        let cover_txid = store.begin(WindowServerId::new(1), Some(front.1));
        let mut anim = Animation::new(0.0, 0.18, AnimationEasing::Spring);
        anim.add_window(handle, FRONT, front.0, front.1, cover_txid);
        anim.deferred_windows.push(DeferredWindow {
            handle: handle.clone(),
            wid: WindowId::new(1, 2),
            wsid: Some(back_server),
            store: store.clone(),
            cover: FRONT,
            cover_txid,
            stack_offset: 12.0,
            from: back.0,
            to: back.1,
            txid: store.begin(back_server, Some(back.1)),
            state: DeferredState::Pending,
        });
        anim
    }

    fn run_to_end(
        manager: &mut AnimationManager,
        rx: &mut crate::actor::Receiver<Request>,
    ) -> Vec<Observed> {
        let refresh = Duration::from_secs_f64(1.0 / 120.0);
        let mut now = transition_state(manager).unwrap().sampled;
        let mut observed = collect_requests(rx);
        while manager.has_work() {
            now += refresh;
            manager.tick_near(now, Some(refresh));
            observed.extend(collect_requests(rx));
        }
        observed
    }

    #[test]
    fn slide_resizes_once_and_covered_sibling_waits_for_the_whole_app() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let store = WindowTxStore::new();
        let wide = rect(12.0, 0.0, 1588.0, 1000.0);
        let trimmed = rect(800.0, 0.0, 800.0, 1000.0);
        let back = (rect(0.0, 0.0, 800.0, 1000.0), rect(0.0, 0.0, 1588.0, 1000.0));
        let mut anim = covered_animation(&handle, &store, (wide, trimmed), back);
        anim.windows[0].slide = Some(wide.size);
        // Travels farther than the cover, so it settles later.
        let slow = WindowId::new(1, 3);
        anim.add_window(
            &handle,
            slow,
            rect(0.0, 0.0, 200.0, 200.0),
            rect(4000.0, 0.0, 200.0, 200.0),
            TransactionId::default(),
        );
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(anim));
        let observed = run_to_end(&mut manager, &mut rx);

        let front: Vec<_> = observed
            .iter()
            .filter_map(|item| match item {
                Observed::Frame {
                    wid: FRONT, frame, set_size, ..
                } => Some((*frame, *set_size)),
                _ => None,
            })
            .collect();
        let (last, flight) = front.split_last().unwrap();
        assert_eq!(*last, (trimmed, true));
        assert!(flight.len() > 5);
        assert!(flight.iter().all(|(frame, set_size)| !set_size && frame.size == wide.size));

        let position = |matches: fn(&Observed) -> bool| observed.iter().position(matches).unwrap();
        let front_settled =
            position(|item| matches!(item, Observed::Frame { wid: FRONT, set_size: true, .. }));
        let slow_settled = observed
            .iter()
            .rposition(|item| matches!(item, Observed::Frame { wid, .. } if *wid == slow))
            .unwrap();
        let first_end =
            position(|item| matches!(item, Observed::Request(Request::EndWindowAnimation(..))));
        let covered = position(|item| {
            matches!(item, Observed::Request(Request::SetCoveredWindowFrame { .. }))
        });
        assert!(front_settled < slow_settled && slow_settled < first_end);
        assert_eq!(covered, observed.len() - 1, "{observed:?}");
        assert!(matches!(
            &observed[covered],
            Observed::Request(Request::SetCoveredWindowFrame { frame, expected_cover, .. })
                if *frame == back.1 && *expected_cover == trimmed
        ));
    }

    #[test]
    fn cancelling_a_cover_fails_its_deferred_sibling() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let store = WindowTxStore::new();
        let left = rect(0.0, 0.0, 800.0, 1000.0);
        let right = rect(800.0, 0.0, 800.0, 1000.0);
        let front_stacked = rect(0.0, 0.0, 1588.0, 1000.0);
        let back_stacked = rect(12.0, 0.0, 1588.0, 1000.0);
        let anim = covered_animation(&handle, &store, (left, front_stacked), (right, back_stacked));
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(anim));
        manager.stop_windows(&[FRONT]);
        manager.retire();

        assert!(!collect_requests(&mut rx).iter().any(|item| matches!(
            item,
            Observed::Request(Request::SetWindowFrames(..) | Request::SetCoveredWindowFrame { .. })
        )));
        assert!(store.get(&WindowServerId::new(2)).unwrap().needs_full_retry());
    }

    #[test]
    fn retargeted_cover_keeps_its_deferred_sibling_only_while_hiding_it() {
        let left = rect(0.0, 0.0, 800.0, 1000.0);
        let right = rect(800.0, 0.0, 800.0, 1000.0);
        let front_stacked = rect(0.0, 0.0, 1588.0, 1000.0);
        let back_stacked = rect(12.0, 0.0, 1588.0, 1000.0);
        let full = rect(0.0, 0.0, 1600.0, 1000.0);

        for (target, still_hidden) in [(full, true), (left, false)] {
            let (handle, mut rx) = AppThreadHandle::channel();
            let store = WindowTxStore::new();
            let anim =
                covered_animation(&handle, &store, (left, front_stacked), (right, back_stacked));
            let mut manager = AnimationManager::new();
            manager.handle_message(Message::Replace(anim));

            // The sibling's own target is unchanged, so the new layout omits it.
            let txid = store.begin(WindowServerId::new(1), Some(target));
            let mut retarget = Animation::new(0.0, 0.18, AnimationEasing::Spring);
            retarget.add_window(&handle, FRONT, front_stacked, target, txid);
            manager.handle_message(Message::Replace(retarget));

            let observed = run_to_end(&mut manager, &mut rx);
            let covered = observed.iter().find_map(|item| match item {
                Observed::Request(Request::SetCoveredWindowFrame {
                    frame,
                    cover_txid,
                    expected_cover,
                    ..
                }) => Some((*frame, *cover_txid, *expected_cover)),
                _ => None,
            });
            let animated = observed.iter().rev().find_map(|item| match item {
                Observed::Frame { wid, frame, .. } if *wid != FRONT => Some(*frame),
                _ => None,
            });
            assert_eq!(covered, still_hidden.then_some((back_stacked, txid, target)));
            assert_eq!(animated, (!still_hidden).then_some(back_stacked));
        }
    }

    #[test]
    fn reversing_a_grow_does_not_jump_to_the_slide_size() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let small = rect(868.0, 42.0, 852.0, 1067.0);
        let large = rect(20.0, 42.0, 1700.0, 1067.0);
        let refresh = Duration::from_secs_f64(1.0 / 120.0);
        let mut grow = Animation::new(0.0, 0.21, AnimationEasing::Spring);
        grow.add_window(&handle, FRONT, small, large, TransactionId::default());
        let mut manager = AnimationManager::new();
        manager.handle_message(Message::Replace(grow));
        let now = transition_state(&manager).unwrap().sampled + refresh * 4;
        manager.tick_near(now, Some(refresh));
        collect_requests(&mut rx);

        let mut reverse = Animation::new(0.0, 0.21, AnimationEasing::Spring);
        reverse.add_window(&handle, FRONT, large, small, TransactionId::default());
        reverse.windows[0].slide = Some(large.size);
        manager.handle_message(Message::Replace(reverse));
        manager.tick_near(now + refresh, Some(refresh));

        let requests = collect_requests(&mut rx);
        let width = requests
            .iter()
            .find_map(|item| match item {
                Observed::Frame { frame, .. } => Some(frame.size.width),
                _ => None,
            })
            .unwrap();
        assert!(width < 1600.0, "jumped to {width}");
    }

    #[test]
    fn isolated_resize_settles_before_an_equal_move() {
        let ticks = |from: CGRect, to: CGRect| {
            let (handle, mut rx) = AppThreadHandle::channel();
            let mut anim = Animation::new(0.0, 0.21, AnimationEasing::Spring);
            anim.add_window(&handle, FRONT, from, to, TransactionId::default());
            let mut manager = AnimationManager::new();
            manager.handle_message(Message::Replace(anim));

            let refresh = Duration::from_secs_f64(1.0 / 120.0);
            let started = transition_state(&manager).unwrap().sampled;
            let mut ticks = 0;
            while manager.has_work() {
                ticks += 1;
                manager.tick_near(started + refresh * ticks, Some(refresh));
                collect_requests(&mut rx);
            }
            ticks
        };
        let wide = rect(0.0, 0.0, 3440.0, 2000.0);
        let left = rect(0.0, 0.0, 1720.0, 2000.0);
        let right = rect(1720.0, 0.0, 1720.0, 2000.0);

        let (resize, travel) = (ticks(wide, left), ticks(left, right));
        assert!(resize + 3 <= travel, "resize={resize}, move={travel}");
    }

    #[test]
    fn ease_out_cubic_cold_starts_immediately_locks_dividers_and_decelerates_monotonically() {
        assert_eq!(AnimationEasing::default(), AnimationEasing::Spring);

        let (handle, mut rx) = AppThreadHandle::channel();
        let left = WindowId::new(1, 1);
        let right = WindowId::new(1, 2);
        let refresh = Duration::from_secs_f64(1.0 / 120.0);

        let mut anim = Animation::new(0.0, 0.3, AnimationEasing::EaseOutCubic);
        anim.add_window(
            &handle,
            left,
            rect(0.0, 0.0, 720.0, 900.0),
            rect(0.0, 0.0, 480.0, 900.0),
            TransactionId::default(),
        );
        anim.add_window(
            &handle,
            right,
            rect(720.0, 0.0, 720.0, 900.0),
            rect(480.0, 0.0, 960.0, 900.0),
            TransactionId::default(),
        );

        let mut manager = AnimationManager::new();
        manager.refresh = Some(refresh);
        manager.handle_message(Message::Replace(anim));

        // Cold start immediately publishes Frame 1 for `started + refresh`.
        let initial = collect_requests(&mut rx);
        assert!(
            initial.iter().any(|r| matches!(
                r,
                Observed::Frame { wid, frame, set_size: true, .. }
                if *wid == left && frame.size.width < 720.0 && frame.size.width > 480.0
            )),
            "cold ease_out_cubic start must immediately publish Frame 1: {initial:?}"
        );

        let started = transition_state(&manager).unwrap().started;
        assert_eq!(transition_state(&manager).unwrap().sampled, started + refresh);

        // An earlier native tick must not double-step.
        manager.tick_near(started + refresh - Duration::from_millis(2), Some(refresh));
        assert!(collect_requests(&mut rx).is_empty());

        let mut prev_right_x =
            transition_state(&manager).unwrap().animation.windows[1].frame.origin.x;
        let mut prev_step = f64::INFINITY;
        for step_idx in 2..=37 {
            let t = started + refresh.mul_f64(step_idx as f64);
            manager.tick_near(t, Some(refresh));
            collect_requests(&mut rx);
            if let Some(active) = transition_state(&manager) {
                let l = active.animation.windows.iter().find(|w| w.wid == left).unwrap().frame;
                let r = active.animation.windows.iter().find(|w| w.wid == right).unwrap().frame;
                assert_eq!(
                    l.origin.x + l.size.width,
                    r.origin.x,
                    "shared divider must stay locked without 1pt gap or overlap"
                );
                assert_eq!(
                    r.origin.x + r.size.width,
                    1440.0,
                    "far edge must not overshoot display boundary"
                );
                let delta = prev_right_x - r.origin.x;
                // Integer rounding can vary step size by at most 1 pt; motion never accelerates.
                assert!(
                    delta <= prev_step + 1.0,
                    "ease_out_cubic must decelerate monotonically: prev={prev_step}, delta={delta}"
                );
                prev_step = delta;
                prev_right_x = r.origin.x;
            }
        }
        assert!(!manager.has_work());
    }
}
