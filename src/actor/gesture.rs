//! One recognizer per physical device; semantic lifecycle and latest motion.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use multitouch::{GestureEndReason, GestureEvent, GesturePhase, GestureRecognizer, GestureTypes};
use objc2_core_foundation::{CGPoint, CGRect};
use objc2_core_graphics::CGEvent;
use parking_lot::{Mutex, MutexGuard};

use crate::actor::mission_control::{self, Event as OverviewEvent};
use crate::actor::reactor::{Event, Sender};
use crate::common::config::{Config, HapticPattern, LayoutMode, MissionControlGestureSettings};
use crate::sys::dispatch::{DispatchExt, gesture_deadline_queue};
use crate::sys::geometry::CGRectExt;
use crate::sys::gesture::{HORIZONTAL, Owner, Ownership, VERTICAL};
use crate::sys::screen::SpaceId;

#[derive(Clone, Copy, Debug)]
pub struct Motion {
    pub session: u64,
    /// Cumulative working-area widths (normalized touch travel times sensitivity).
    pub total_x: f64,
    pub timestamp: Duration,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ActionConfig {
    fingers: usize,
    pub invert: bool,
    tolerance: f64,
    threshold: f64,
    pub scrolling: bool,
    pub propagate: bool,
    pub boundary_threshold: f64,
    pub animate: Option<bool>,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct OverviewMotion {
    pub session: u64,
    pub travel: f64,
    pub velocity: f64,
    pub timestamp: Duration,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Settings {
    pub mission_control: Option<MissionControlGestureSettings>,
    scroll: Option<ActionConfig>,
    workspace: Option<ActionConfig>,
    consume: bool,
    skip_empty: bool,
    haptic: Option<HapticPattern>,
}
impl Settings {
    pub fn new(config: &Config) -> Self {
        let overview = &config.settings.ui.mission_control;
        let g = &config.settings.gestures;
        let s = &config.settings.layout.scrolling.gestures;
        let tolerance = |x: f64| {
            let fraction = if x > 1.0 { x / 100.0 } else { x };
            fraction.clamp(0.0, 1.0)
        };
        let mut mc = overview.gestures;
        mc.fingers = mc.fingers.max(1);
        // `clamp` keeps NaN; the trailing `max` replaces it.
        mc.distance_pct = mc.distance_pct.clamp(0.01, 1.0).max(0.01);
        mc.horizontal_tolerance = tolerance(mc.horizontal_tolerance);
        Self {
            mission_control: (overview.enabled && mc.enabled).then_some(mc),
            consume: g.consume_dock_swipe,
            skip_empty: g.skip_empty,
            haptic: g.haptics_enabled.then_some(g.haptic_pattern),
            workspace: g.enabled.then_some(ActionConfig {
                fingers: g.fingers.max(1),
                invert: g.invert_horizontal_swipe,
                tolerance: tolerance(g.swipe_vertical_tolerance),
                threshold: g.distance_pct.clamp(0.01, 1.0),
                scrolling: false,
                propagate: false,
                boundary_threshold: 0.0,
                animate: None,
            }),
            scroll: s.enabled.then_some(ActionConfig {
                fingers: s.fingers.max(1),
                invert: s.invert_horizontal,
                tolerance: tolerance(s.vertical_tolerance),
                threshold: 0.0,
                scrolling: true,
                propagate: s.propagate_to_workspace_swipe,
                boundary_threshold: s.workspace_switch_threshold.max(0.0),
                animate: None,
            }),
        }
    }

    pub fn enabled(self) -> bool { self.max_fingers() > 0 }

    fn max_fingers(self) -> usize {
        let horizontal = self.scroll.into_iter().chain(self.workspace).map(|a| a.fingers);
        horizontal.chain(self.mission_control.map(|mc| mc.fingers)).max().unwrap_or(0)
    }

    /// Whether this many fingers can claim a horizontal or a vertical stroke.
    fn eligible(self, mode: LayoutMode, fingers: usize, overview_active: bool) -> [bool; 2] {
        let horizontal = !overview_active && self.action_for(mode, fingers).is_some();
        [horizontal, self.vertical(fingers).is_some()]
    }

    fn vertical(self, n: usize) -> Option<MissionControlGestureSettings> {
        self.mission_control.filter(|mc| mc.fingers == n)
    }

    fn action_for(self, mode: LayoutMode, fingers: usize) -> Option<ActionConfig> {
        self.scroll
            .filter(|a| mode == LayoutMode::Scrolling && a.fingers == fingers)
            .or_else(|| self.workspace.filter(|a| a.fingers == fingers))
    }
}
#[derive(Clone, Debug)]
pub struct Context {
    pub session: u64,
    pub epoch: u64,
    pub space: SpaceId,
    pub action: ActionConfig,
    pub consume: bool,
    pub skip_empty: Option<bool>,
    pub haptic: Option<HapticPattern>,
    pub started: Duration,
}
#[derive(Clone, Debug)]
pub enum Lifecycle {
    Begin {
        context: Context,
        control: Control,
    },
    End {
        sample: Motion,
        cancelled: bool,
    },
    Workspace {
        context: Context,
        next: bool,
        control: Control,
    },
    Reset,
}
#[derive(Debug, Default)]
struct Routing {
    mission_control_tx: Option<mission_control::Sender>,
    overview_session: Option<u64>,
    overview_active: bool,
    overview_exiting: bool,
    epoch: u64,
    next_session: u64,
    ui_session: u64,
    settings: Settings,
    enabled: bool,
    screens: Vec<(CGRect, SpaceId, LayoutMode)>,
}
#[derive(Clone, Debug, Default)]
pub struct Control {
    routing: Arc<Mutex<Routing>>,
    motion: Arc<Mutex<Option<Motion>>>,
    overview_motion: Arc<Mutex<Option<OverviewMotion>>>,
    owner: Arc<Mutex<Ownership>>,
    stop: Arc<AtomicBool>,
}
impl Control {
    pub fn publish(&self, motion: Motion) { *self.motion.lock() = Some(motion); }

    pub fn latest(&self, session: u64) -> Option<Motion> {
        self.motion.lock().filter(|m| m.session == session)
    }

    pub fn new(config: &Config) -> Self {
        let control = Self::default();
        control.routing.lock().settings = Settings::new(config);
        control
    }

    pub fn ownership_guard(&self) -> MutexGuard<'_, Ownership> { self.owner.lock() }

    pub fn latest_overview(&self, id: u64) -> Option<OverviewMotion> {
        self.overview_motion.lock().filter(|m| m.session == id)
    }

    pub fn set_mission_control_tx(&self, tx: Option<mission_control::Sender>) {
        self.routing.lock().mission_control_tx = tx;
    }

    pub fn set_overview_exiting(&self, exiting: bool) {
        self.routing.lock().overview_exiting = exiting;
    }

    pub fn set_overview_active(&self, active: bool) {
        let mut routing = self.routing.lock();
        let mut owner = self.owner.lock();
        let claimed = owner.owner == Owner::Rift && owner.touching;
        if active && claimed && !routing.overview_active && routing.overview_session.is_none() {
            routing.epoch += 1;
            routing.ui_session = 0;
            owner.clear_stroke();
        }
        routing.overview_active = active;
        routing.overview_exiting &= active;
        Self::arm(&routing, &mut owner);
    }

    fn claim(&self, stroke: &DeviceSession) -> bool {
        let mut routing = self.routing.lock();
        let available = if stroke.overview.is_some() {
            stroke.opening == (!routing.overview_active || routing.overview_exiting)
                && routing.mission_control_tx.as_ref().is_some_and(|tx| !tx.is_closed())
        } else {
            !routing.overview_active
        };
        if !available || routing.epoch != stroke.epoch || !routing.enabled {
            return false;
        }
        let session = stroke.sample.session;
        let consume = stroke.settings.consume;
        let mut owner = self.owner.lock();
        if (owner.session == session && owner.owner == Owner::System)
            || (consume && owner.dock_owner.contains(&Some(Owner::System)))
        {
            return false;
        }
        *owner = Ownership {
            session,
            owner: Owner::Rift,
            consume: [consume; 2],
            touching: true,
            ..*owner
        };
        drop(owner);
        if let (Some(_), Some(tx)) = (stroke.overview, routing.mission_control_tx.clone()) {
            routing.overview_session = Some(session);
            *self.overview_motion.lock() = stroke.overview;
            let begin = OverviewEvent::GestureBegin(session, stroke.opening, self.clone());
            tx.send(begin);
        }
        true
    }

    /// Ends the claimed Overview stroke once, releasing the routing lock before sending.
    fn finish_overview(mut routing: MutexGuard<'_, Routing>, sample: OverviewMotion, cancel: bool) {
        let claimed = routing.overview_session.take_if(|id| *id == sample.session);
        let tx = claimed.and_then(|_| routing.mission_control_tx.clone());
        drop(routing);
        if let Some(tx) = tx {
            tx.send(OverviewEvent::GestureEnd(sample, cancel));
        }
    }

    pub fn valid(&self, epoch: u64) -> bool {
        let r = self.routing.lock();
        r.epoch == epoch && r.enabled
    }

    pub fn configure(
        &self,
        settings: Settings,
        enabled: bool,
        screens: Vec<(CGRect, SpaceId, LayoutMode)>,
    ) {
        let mut r = self.routing.lock();
        r.settings = settings;
        r.enabled = enabled;
        r.screens = screens;
        Self::arm(&r, &mut self.owner.lock());
    }

    fn arm(routing: &Routing, owner: &mut Ownership) {
        let settings = routing.settings;
        let armed = routing.enabled && settings.consume;
        owner.armed[HORIZONTAL] = armed
            && !routing.overview_active
            && (settings.scroll.is_some() || settings.workspace.is_some());
        owner.armed[VERTICAL] = armed && settings.mission_control.is_some();
    }

    pub fn retire_session(&self, epoch: u64, session: u64) {
        let mut r = self.routing.lock();
        let mut o = self.owner.lock();
        if r.epoch == epoch && o.session == session {
            r.epoch += 1;
            o.clear_stroke();
            r.ui_session = 0;
        }
    }

    pub fn reset(&self, tx: &Sender) {
        let mut routing = self.routing.lock();
        routing.epoch += 1;
        routing.ui_session = 0;
        self.owner.lock().clear_stroke();
        match routing.overview_session.and_then(|id| self.latest_overview(id)) {
            Some(sample) => Self::finish_overview(routing, sample, true),
            None => drop(routing),
        }
        tx.send(Event::Gesture(Lifecycle::Reset));
    }

    pub fn stop(&self, tx: &Sender) {
        self.stop.store(true, Ordering::Release);
        self.reset(tx);
    }

    #[cfg_attr(test, allow(unreachable_code))]
    fn begin(&self, time: Duration, fingers: usize) -> Option<DeviceSession> {
        let epoch = {
            let r = self.routing.lock();
            let eligible = r.settings.eligible(LayoutMode::Scrolling, fingers, false);
            if !r.enabled || r.ui_session != 0 || eligible == [false; 2] {
                return None;
            }
            r.epoch
        };
        #[cfg(test)]
        {
            let point =
                crate::sys::window_server::current_cursor_location().unwrap_or(CGPoint::ZERO);
            return self.begin_at(time, fingers, point, epoch);
        }
        // Exactly one cursor lookup per candidate count, outside the routing lock.
        let event = CGEvent::new(None)?;
        self.begin_at(time, fingers, CGEvent::location(Some(&event)), epoch)
    }

    fn begin_at(
        &self,
        time: Duration,
        fingers: usize,
        point: CGPoint,
        epoch: u64,
    ) -> Option<DeviceSession> {
        let mut r = self.routing.lock();
        if !r.enabled || r.ui_session != 0 || r.epoch != epoch {
            return None;
        }
        // CGEvent locations and ScreenInfo frames both use Quartz coordinates.
        let &(_, space, mode) = r.screens.iter().find(|(frame, _, _)| frame.contains(point))?;
        if r.settings.eligible(mode, fingers, r.overview_active) == [false; 2] {
            return None;
        }
        r.next_session += 1;
        r.ui_session = r.next_session;
        Some(DeviceSession::new(&r, space, mode, time, fingers))
    }

    pub fn start(&self, tx: Sender) -> multitouch::Monitor {
        let control = self.clone();
        let origin = Instant::now();
        let monitor = multitouch::Monitor::with_device_handler(move |_| {
            let state = Arc::new(Mutex::new(DeviceInput {
                session: None,
                control: control.clone(),
                tx: tx.clone(),
                origin,
                last_count: 0,
            }));
            move |event| DeviceInput::deliver(&state, event)
        });
        if !monitor.start() {
            tracing::warn!("Multitouch monitor unavailable");
        }
        monitor
    }
}

/// A quarter-pad drag moves one working-area width, independent of column size.
const SCROLL_SENSITIVITY: f64 = 4.0;
const VERTICAL_INTENT_DISTANCE: f64 = 0.02;
fn swipe_recognizer(fingers: usize) -> GestureRecognizer {
    let mut recognizer = GestureRecognizer::new(fingers)
        .with_exact_finger_count(true)
        .with_gesture_types(GestureTypes::SWIPE);
    recognizer.minimum_swipe_translation = 0.003;
    recognizer
}
struct DeviceSession {
    epoch: u64,
    space: SpaceId,
    settings: Settings,
    mode: LayoutMode,
    opening: bool,
    overview: Option<OverviewMotion>,
    /// Travel along the claimed axis when Rift took the stroke.
    claim_origin: f64,
    recognizer: GestureRecognizer,
    owner: Owner,
    blocked: bool,
    active: bool,
    sample: Motion,
    max_contacts: usize,
    lifting: Option<Duration>,
}
impl DeviceSession {
    fn new(r: &Routing, space: SpaceId, mode: LayoutMode, time: Duration, fingers: usize) -> Self {
        Self {
            recognizer: swipe_recognizer(fingers),
            sample: Motion {
                session: r.next_session,
                total_x: 0.,
                timestamp: time,
            },
            epoch: r.epoch,
            space,
            settings: r.settings,
            mode,
            opening: !r.overview_active || r.overview_exiting,
            overview: None,
            claim_origin: 0.,
            owner: Owner::Undecided,
            blocked: false,
            active: false,
            max_contacts: 0,
            lifting: None,
        }
    }

    fn end(&mut self, tx: &Sender, control: &Control, cancelled: bool, timestamp: Duration) {
        let expired = self.lifting.is_some_and(|deadline| timestamp >= deadline);
        if let (true, Some(mut sample)) = (self.active, self.overview) {
            if expired || timestamp.saturating_sub(sample.timestamp) >= Duration::from_millis(80) {
                sample.velocity = 0.;
            }
            Control::finish_overview(control.routing.lock(), sample, cancelled);
        } else if self.active {
            let cancelled = cancelled || expired;
            self.sample.timestamp = timestamp;
            tx.send(Event::Gesture(Lifecycle::End { sample: self.sample, cancelled }));
        }
        self.active = false;
        // Ownership persists to suppress native delivery through its actual end.
        self.blocked = true;
        self.lifting = None;
    }

    /// Semantic end is idempotent, including after a recognizer topology end/timeout.
    fn frame(
        &mut self,
        contacts: &[multitouch::Contact],
        count: usize,
        time: Duration,
        tx: &Sender,
        control: &Control,
    ) {
        if !control.valid(self.epoch) {
            self.end(tx, control, true, time);
            self.owner = Owner::System;
        }
        if let Some(deadline) = self.lifting {
            let added = count > std::mem::replace(&mut self.max_contacts, count);
            if added || time >= deadline || count == 0 {
                self.end(tx, control, added, time);
            }
            return;
        }
        if count == 0 {
            return self.end(tx, control, false, time);
        }
        if self.blocked || self.owner == Owner::System {
            return;
        }
        if self.active && count < self.recognizer.required_finger_count {
            // Real lifts are staggered. Freeze the last complete frame while
            // waiting briefly for full lift. A re-touch cancels the stroke.
            self.blocked = true;
            self.max_contacts = count;
            self.lifting = Some(time + Duration::from_millis(50));
            return;
        }
        let horizontal = self.settings.action_for(self.mode, count);
        let vertical = self.settings.vertical(count);
        if self.owner == Owner::Undecided {
            if count < self.max_contacts || count > self.settings.max_fingers() {
                self.end(tx, control, true, time);
                self.owner = Owner::System;
                return;
            }
            self.max_contacts = count;
            if horizontal.is_none() && vertical.is_none() {
                return;
            }
            if count != self.recognizer.required_finger_count {
                self.recognizer = swipe_recognizer(count);
            }
        }
        // Below the configured count, only topology/lift bookkeeping matters.
        if count < self.recognizer.required_finger_count {
            return;
        }
        let Some(event) = self.recognizer.process(contacts) else {
            return;
        };
        if let GestureEvent::Swipe(swipe) = event {
            match swipe.phase {
                GesturePhase::Began | GesturePhase::Changed => {
                    let x = f64::from(swipe.translation.x);
                    let y = f64::from(swipe.translation.y);
                    if self.owner == Owner::Undecided {
                        let upright = y.abs() >= x.abs();
                        if upright && y.abs() < VERTICAL_INTENT_DISTANCE {
                            return;
                        }
                        let eligible = if upright {
                            vertical.is_some_and(|mc| {
                                (y > 0.) == (self.opening != mc.invert_vertical)
                                    && x.abs() <= mc.horizontal_tolerance
                            })
                        } else {
                            horizontal.is_some_and(|a| y.abs() <= a.tolerance)
                        };
                        self.overview = upright.then_some(OverviewMotion {
                            session: self.sample.session,
                            timestamp: time,
                            ..Default::default()
                        });
                        if !eligible || !control.claim(self) {
                            self.owner = Owner::System;
                            return;
                        }
                        self.owner = Owner::Rift;
                        self.active = upright;
                        self.claim_origin = if upright { y } else { x };
                    }
                    if let Some(sample) = &mut self.overview {
                        let Some(mc) = vertical else { return };
                        let direction = if mc.invert_vertical { -1. } else { 1. };
                        let travel = (y - self.claim_origin) * direction / mc.distance_pct;
                        let dt = time.saturating_sub(sample.timestamp).as_secs_f64();
                        if dt > 0. {
                            let instant = ((travel - sample.travel) / dt).clamp(-12., 12.);
                            sample.velocity +=
                                (instant - sample.velocity) * (1. - (-dt / 0.035).exp());
                        }
                        sample.travel = travel;
                        sample.timestamp = time;
                        *control.overview_motion.lock() = Some(*sample);
                        return;
                    }
                    let Some(action) = horizontal else { return };
                    let context = Context {
                        session: self.sample.session,
                        action,
                        epoch: self.epoch,
                        space: self.space,
                        started: self.sample.timestamp,
                        consume: self.settings.consume,
                        skip_empty: Some(self.settings.skip_empty),
                        haptic: self.settings.haptic,
                    };
                    if action.scrolling {
                        if !self.active {
                            self.active = true;
                            tx.send(Event::Gesture(Lifecycle::Begin {
                                context: Context { started: time, ..context },
                                control: control.clone(),
                            }));
                        }
                        let total_x = (x - self.claim_origin)
                            * SCROLL_SENSITIVITY
                            * if action.invert { -1.0 } else { 1.0 };
                        // Accumulate slow motion while filtering sensor wobble.
                        if (total_x - self.sample.total_x).abs() >= 0.001 {
                            self.sample.total_x = total_x;
                        }
                        self.sample.timestamp = time;
                        control.publish(self.sample);
                    } else if x.abs() >= action.threshold {
                        self.blocked = true;
                        tx.send(Event::Gesture(Lifecycle::Workspace {
                            context,
                            next: (x < 0.0) != action.invert,
                            control: control.clone(),
                        }));
                    }
                }
                GesturePhase::Ended(reason) => self.end(
                    tx,
                    control,
                    !matches!(reason, GestureEndReason::Lifted | GestureEndReason::TimedOut),
                    time,
                ),
                GesturePhase::Cancelled | GesturePhase::Failed => self.end(tx, control, true, time),
                _ => {}
            }
        } else if let GestureEvent::UnresolvedEnded(_) = event {
            self.end(tx, control, true, time);
            self.owner = Owner::System;
        }
    }
}
/// One state per physical device. The native subscription serializes contact
/// deliveries; this lock also synchronizes the single delayed lift callback.
/// CGEventTap only reads `Control::owner`, never this state or the recognizer.
struct DeviceInput {
    session: Option<DeviceSession>,
    control: Control,
    tx: Sender,
    origin: Instant,
    last_count: usize,
}
impl DeviceInput {
    fn deliver(state: &Arc<Mutex<Self>>, event: multitouch::ContactEvent<'_>) {
        let mut input = state.lock();
        let time = input.origin.elapsed();
        let contacts = match event {
            multitouch::ContactEvent::Stopped => {
                input.finish(true, time);
                return;
            }
            multitouch::ContactEvent::Reset => {
                let Self { session, control, tx, .. } = &mut *input;
                if let Some(s) = session {
                    s.end(tx, control, true, time);
                    s.owner = Owner::System;
                    control.retire_session(s.epoch, s.sample.session);
                }
                return;
            }
            multitouch::ContactEvent::Frame(contacts) => contacts,
        };
        if input.control.stop.load(Ordering::Acquire) || input.tx.is_closed() {
            input.finish(true, time);
            return;
        }
        let count = contacts.iter().filter(|c| !c.is_palm() && c.state().is_active()).count();
        let count_changed = count != input.last_count;
        if !count_changed
            && input
                .session
                .as_ref()
                .is_some_and(|s| !s.active && count < s.recognizer.required_finger_count)
        {
            return;
        }
        input.last_count = count;
        if count == 0 {
            input.finish(false, time);
            return;
        }
        if input.session.is_none() && count_changed {
            input.session = input.control.begin(time, count);
        }
        let Self { session, tx, control, .. } = &mut *input;
        let Some(s) = session else { return };
        let prior_lift = s.lifting;
        s.frame(contacts, count, time, tx, control);
        {
            let routing = control.routing.lock();
            if routing.ui_session == s.sample.session && routing.epoch == s.epoch && routing.enabled
            {
                let eligible = s.settings.eligible(s.mode, count, routing.overview_active);
                let mut owner = control.owner.lock();
                if owner.session == s.sample.session && owner.owner == Owner::System {
                    s.owner = Owner::System;
                }
                *owner = Ownership {
                    session: s.sample.session,
                    owner: s.owner,
                    consume: eligible.map(|eligible| {
                        let undecided = s.owner == Owner::Undecided && eligible;
                        s.settings.consume && (s.owner == Owner::Rift || undecided)
                    }),
                    touching: true,
                    ..*owner
                };
            }
        }
        if prior_lift != s.lifting
            && let Some(deadline) = s.lifting
        {
            let weak = Arc::downgrade(state);
            let session = s.sample.session;
            let delay = deadline.saturating_sub(time).as_nanos() as i64;
            gesture_deadline_queue().after_f_s(
                dispatchr::time::Time::new_after(dispatchr::time::Time::NOW, delay),
                (weak, session, deadline),
                |(state, session, deadline)| {
                    if let Some(state) = state.upgrade() {
                        state.lock().expire_lift(session, deadline);
                    }
                },
            );
        }
    }

    fn expire_lift(&mut self, session: u64, deadline: Duration) {
        let Some(s) = &mut self.session else { return };
        if s.sample.session != session || s.lifting != Some(deadline) {
            return;
        }
        let time = self.origin.elapsed();
        let invalid = !self.control.valid(s.epoch);
        if invalid || time >= deadline {
            s.end(&self.tx, &self.control, invalid, time);
        }
    }

    fn finish(&mut self, cancelled: bool, time: Duration) {
        if let Some(mut s) = self.session.take() {
            s.end(&self.tx, &self.control, cancelled, time);
            let mut routing = self.control.routing.lock();
            if routing.ui_session == s.sample.session {
                routing.ui_session = 0;
                let mut owner = self.control.owner.lock();
                if cancelled {
                    owner.clear_stroke();
                } else {
                    owner.touching = false;
                    owner.dock_owner = [None; 2];
                }
            }
        }
        self.last_count = 0;
    }
}

#[cfg(test)]
mod tests {
    use multitouch::{Contact, ContactState, Finger, Hand, Point, Vector};

    use super::*;

    impl Context {
        pub fn new(
            session: u64,
            epoch: u64,
            space: SpaceId,
            candidate: (LayoutMode, usize),
            settings: Settings,
            started: Duration,
        ) -> Option<Self> {
            Some(Self {
                session,
                epoch,
                space,
                action: settings.action_for(candidate.0, candidate.1)?,
                consume: settings.consume,
                skip_empty: Some(settings.skip_empty),
                haptic: settings.haptic,
                started,
            })
        }
    }

    #[test]
    fn inline_delivery_keeps_devices_isolated_and_removal_cancels_only_the_owner() {
        let (session, control, tx, mut rx) = setup(true);
        control.routing.lock().ui_session = 1;
        let input = device(Some(session), &control, &tx);
        let other = device(None, &control, &tx);
        DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&frame(3, 0.5, 0.5)));
        DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&frame(3, 0.6, 0.5)));
        assert!(matches!(next(&mut rx), Lifecycle::Begin { .. }));
        for _ in 0..100 {
            DeviceInput::deliver(&other, multitouch::ContactEvent::Frame(&frame(2, 0.1, 0.5)));
        }
        DeviceInput::deliver(&other, multitouch::ContactEvent::Stopped);
        assert_eq!(control.owner.lock().owner, Owner::Rift);
        assert!(control.owner.lock().touching);
        assert!(rx.try_recv().is_err());
        DeviceInput::deliver(&input, multitouch::ContactEvent::Stopped);
        assert!(matches!(next(&mut rx), Lifecycle::End { cancelled: true, .. }));
        assert!(!control.owner.lock().touching);
        assert_eq!(control.routing.lock().ui_session, 0);
        DeviceInput::deliver(&input, multitouch::ContactEvent::Stopped);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn gesture_routes_to_external_display_in_quartz_coordinates() {
        // The external display is above the built-in display in Quartz space.
        // Cocoa conversion would reject or misroute these cursor positions.
        for (point, expected_space) in [
            (CGPoint::new(400.0, -400.0), 20),
            (CGPoint::new(400.0, 400.0), 10),
        ] {
            let (_, control, _, _) = setup(true);
            let settings = control.routing.lock().settings;
            control.configure(settings, true, vec![
                (
                    CGRect::new(CGPoint::ZERO, objc2_core_foundation::CGSize::new(1440.0, 900.0)),
                    SpaceId::new(10),
                    LayoutMode::Scrolling,
                ),
                (
                    CGRect::new(
                        CGPoint::new(0.0, -1080.0),
                        objc2_core_foundation::CGSize::new(1920.0, 1080.0),
                    ),
                    SpaceId::new(20),
                    LayoutMode::Scrolling,
                ),
            ]);
            let session = control.begin_at(Duration::ZERO, 3, point, 0).unwrap();
            assert_eq!(session.space, SpaceId::new(expected_space));
            assert!(session.settings.action_for(session.mode, 3).unwrap().scrolling);
        }
    }

    #[test]
    fn ordinary_contacts_do_not_reserve_routing_before_a_gesture_candidate() {
        let (_, control, tx, mut rx) = setup_settings(true, 4, false);
        let settings = control.routing.lock().settings;
        control.configure(settings, true, vec![(
            CGRect::new(CGPoint::ZERO, objc2_core_foundation::CGSize::new(1440.0, 900.0)),
            SpaceId::new(10),
            LayoutMode::Scrolling,
        )]);
        let a = device(None, &control, &tx);
        let b = device(None, &control, &tx);
        DeviceInput::deliver(&a, multitouch::ContactEvent::Frame(&frame(1, 0.5, 0.5)));
        assert!(a.lock().session.is_none());
        {
            let routing = control.routing.lock();
            assert_eq!(routing.ui_session, 0);
            assert_eq!(routing.next_session, 0);
        }
        for x in [0.5, 0.4] {
            DeviceInput::deliver(&b, multitouch::ContactEvent::Frame(&frame(3, x, 0.5)));
        }
        assert!(matches!(next(&mut rx), Lifecycle::Begin { .. }));
        assert_eq!(control.owner.lock().owner, Owner::Rift);
        assert_eq!(
            control.latest(control.routing.lock().ui_session).unwrap().total_x,
            0.0
        );
        DeviceInput::deliver(&b, multitouch::ContactEvent::Frame(&[]));
        assert!(matches!(next(&mut rx), Lifecycle::End { cancelled: false, .. }));
        DeviceInput::deliver(&a, multitouch::ContactEvent::Frame(&frame(2, 0.5, 0.5)));
        assert!(a.lock().session.is_none());
        assert_eq!(control.routing.lock().ui_session, 0);
        DeviceInput::deliver(&a, multitouch::ContactEvent::Frame(&frame(3, 0.5, 0.5)));
        {
            let input = a.lock();
            let session = input.session.as_ref().unwrap();
            assert_eq!(control.routing.lock().ui_session, session.sample.session);
        }
        for x in [0.5, 0.4] {
            DeviceInput::deliver(&a, multitouch::ContactEvent::Frame(&frame(4, x, 0.5)));
        }
        let Lifecycle::Workspace { context, .. } = next(&mut rx) else {
            panic!("four-finger workspace action");
        };
        assert_eq!(context.action.fingers, 4);
        assert!(!context.action.scrolling);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn delayed_lift_is_stale_safe_and_reset_requires_a_full_lift() {
        for full_lift in [false, true] {
            let (mut session, control, tx, mut rx) = setup(true);
            // A deadline from the prior stroke cannot cancel this active session.
            session.active = true;
            session.lifting = Some(Duration::from_millis(50));
            control.routing.lock().ui_session = 1;
            control.owner.lock().session = 1;
            let input = device(Some(session), &control, &tx);
            input.lock().origin -= Duration::from_millis(60);
            input.lock().expire_lift(99, Duration::from_millis(50));
            input.lock().expire_lift(1, Duration::from_millis(49));
            assert!(rx.try_recv().is_err());
            if full_lift {
                DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&[]));
            } else {
                input.lock().expire_lift(1, Duration::from_millis(50));
            }
            assert!(matches!(next(&mut rx), Lifecycle::End { cancelled: true, .. }));
            input.lock().expire_lift(1, Duration::from_millis(50));
            if full_lift {
                assert!(input.lock().session.is_none());
                assert!(rx.try_recv().is_err());
                continue;
            }
            DeviceInput::deliver(&input, multitouch::ContactEvent::Reset);
            for x in [0.5, 0.6, 0.7] {
                DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&frame(3, x, 0.5)));
            }
            assert!(rx.try_recv().is_err());
            assert_eq!(control.owner.lock().owner, Owner::System);
            DeviceInput::deliver(&input, multitouch::ContactEvent::Frame(&[]));
            assert!(input.lock().session.is_none());
        }
    }

    fn frame(count: usize, x: f32, y: f32) -> Vec<Contact> {
        (0..count)
            .map(|i| {
                Contact::new(
                    0,
                    0.0,
                    i as i32,
                    ContactState::Touching,
                    Some(Finger::Index),
                    Some(Hand::Right),
                    Vector::new(Point::new(x + i as f32 * 0.05, y), Point::ZERO),
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    0.0,
                    Vector::new(Point::ZERO, Point::ZERO),
                    0.0,
                )
            })
            .collect()
    }
    fn device(s: Option<DeviceSession>, control: &Control, tx: &Sender) -> Arc<Mutex<DeviceInput>> {
        Arc::new(Mutex::new(DeviceInput {
            session: s,
            control: control.clone(),
            tx: tx.clone(),
            origin: Instant::now(),
            last_count: 0,
        }))
    }
    fn next(rx: &mut crate::actor::Receiver<Event>) -> Lifecycle {
        let Event::Gesture(lifecycle) = rx.try_recv().unwrap().1 else {
            panic!("gesture event");
        };
        lifecycle
    }
    fn stroke(control: &Control, mode: LayoutMode, fingers: usize) -> DeviceSession {
        let routing = control.routing.lock();
        let mut s = DeviceSession::new(&routing, SpaceId::new(10), mode, Duration::ZERO, fingers);
        s.sample.session = 1;
        s
    }
    type Fixture = (DeviceSession, Control, Sender, crate::actor::Receiver<Event>);

    fn setup(scrolling: bool) -> Fixture { setup_settings(scrolling, 3, false) }
    fn setup_settings(scrolling: bool, workspace_fingers: usize, invert: bool) -> Fixture {
        let mut config = Config::default();
        config.settings.gestures.enabled = true;
        config.settings.gestures.fingers = workspace_fingers;
        config.settings.gestures.invert_horizontal_swipe = invert;
        config.settings.gestures.distance_pct = 0.08;
        config.settings.gestures.haptics_enabled = false;
        config.settings.layout.scrolling.gestures.enabled = scrolling;
        config.settings.layout.scrolling.gestures.fingers = 3;
        let settings = Settings::new(&config);
        let control = Control::new(&config);
        let (mode, fingers) = if scrolling {
            (LayoutMode::Scrolling, 3)
        } else {
            (LayoutMode::Traditional, workspace_fingers)
        };
        control.configure(settings, true, Vec::new());
        let s = stroke(&control, mode, fingers);
        let (tx, rx) = crate::actor::channel();
        (s, control, tx, rx)
    }

    fn setup_overview(fingers: usize, invert: bool) -> (Fixture, mission_control::Receiver) {
        let (_, c, tx, rx) = setup_settings(true, 4, false);
        let (overview, events) = crate::actor::channel();
        c.set_mission_control_tx(Some(overview));
        let mut settings = c.routing.lock().settings;
        settings.mission_control = Some(MissionControlGestureSettings {
            enabled: true,
            fingers,
            invert_vertical: invert,
            ..Default::default()
        });
        c.configure(settings, true, vec![]);
        let mut s = stroke(&c, LayoutMode::Scrolling, 3);
        for n in 3..=fingers {
            s.frame(&frame(n, 0.5, 0.5), n, Duration::ZERO, &tx, &c);
        }
        ((s, c, tx, rx), events)
    }
    #[test]
    fn overview_claim_acknowledgement_and_release() {
        for (fingers, active, invert, exiting, pause, remaining) in [
            (3, false, false, false, 79, 0),
            (5, true, false, false, 80, 0),
            (4, false, true, false, 10, 0),
            (3, true, false, true, 10, 0),
            (3, false, false, false, 65, 1),
            (3, false, false, false, 65, 2),
        ] {
            let ((mut s, c, tx, mut rx), mut events) = setup_overview(fingers, invert);
            c.set_overview_active(active);
            c.set_overview_exiting(exiting);
            let opening = !active || exiting;
            let direction = if opening != invert { 1. } else { -1. };
            s.opening = opening;
            let mut touch = |count, distance: f32, ms| {
                let contacts = frame(count, 0.5, 0.5 + direction * distance);
                s.frame(&contacts, count, Duration::from_millis(ms), &tx, &c);
            };
            touch(fingers, 0.04, 10);
            let begin = events.try_recv().unwrap().1;
            assert!(matches!(begin, OverviewEvent::GestureBegin(1, o, _) if o == opening));
            c.set_overview_active(true);
            assert_eq!(c.latest_overview(1).unwrap().travel, 0.);
            let distance = if remaining == 0 { 0.15 } else { 0.28 };
            touch(fingers, distance, 30);
            let last = c.latest_overview(1).unwrap();
            let travel = f64::from(distance - 0.04) / if opening { 0.22 } else { -0.22 };
            assert!((last.travel - travel).abs() < 1e-5);
            let gain = 1. - (-0.020_f64 / 0.035).exp();
            assert_eq!(last.velocity, (last.travel / 0.020).clamp(-12., 12.) * gain);
            assert!(rx.try_recv().is_err() && events.try_recv().is_err());
            if invert {
                c.reset(&tx);
            }
            if remaining > 0 {
                touch(1, distance, 40);
            }
            touch(remaining, distance, 30 + pause);
            let OverviewEvent::GestureEnd(sample, cancelled) = events.try_recv().unwrap().1 else {
                panic!("overview end");
            };
            assert!(events.try_recv().is_err());
            assert_eq!(cancelled, invert || remaining == 2);
            assert_eq!(sample.travel, last.travel);
            let stale = pause >= 80 || remaining > 0;
            assert_eq!(sample.velocity, if stale { 0. } else { last.velocity });
        }
    }
    #[test]
    fn overview_settings_sanitize_invalid_values() {
        let mut config = Config::default();
        config.settings.ui.mission_control.enabled = true;
        for (distance_pct, expected) in [(0., 0.01), (-1., 0.01), (2., 1.), (f64::NAN, 0.01)] {
            let gestures = &mut config.settings.ui.mission_control.gestures;
            gestures.enabled = true;
            gestures.fingers = 0;
            gestures.horizontal_tolerance = 40.;
            gestures.distance_pct = distance_pct;
            let mc = Settings::new(&config).mission_control.unwrap();
            assert_eq!((mc.fingers, mc.distance_pct), (1, expected));
            assert_eq!(mc.horizontal_tolerance, 0.4);
        }
    }
    #[test]
    fn overview_yields_to_expose_and_horizontal_swipes_and_preserves_arming() {
        for y in [0.46, 0.49, 0.51] {
            let ((mut s, c, tx, mut rx), mut events) = setup_overview(3, false);
            s.frame(&frame(3, 0.5, y), 3, Duration::ZERO, &tx, &c);
            if y == 0.46 {
                assert_eq!(s.owner, Owner::System);
                assert!(rx.try_recv().is_err());
            } else {
                assert_eq!(s.owner, Owner::Undecided);
                s.frame(&frame(3, 0.6, y), 3, Duration::from_millis(20), &tx, &c);
                assert!(matches!(next(&mut rx), Lifecycle::Begin { .. }));
                assert_eq!(c.ownership_guard().consume, [true; 2]);
            }
            assert!(events.try_recv().is_err());
            let armed = || c.ownership_guard().armed;
            assert_eq!(armed(), [true; 2]);
            c.set_overview_active(true);
            c.reset(&tx);
            assert_eq!(armed(), [false, true]);
            c.set_overview_active(false);
            let epoch = c.routing.lock().epoch;
            c.retire_session(epoch, 0);
            assert_eq!(armed(), [true; 2]);
            c.configure(s.settings, false, vec![]);
            assert_eq!(armed(), [false; 2]);
        }
    }

    #[test]
    fn continuous_motion_commits_once_and_topology_requires_full_lift() {
        let (mut s, c, tx, mut rx) = setup(true);
        s.frame(&frame(2, 0.4, 0.4), 2, Duration::ZERO, &tx, &c);
        assert!(rx.try_recv().is_err());
        s.frame(&frame(3, 0.4, 0.4), 3, Duration::ZERO, &tx, &c);
        s.frame(&frame(3, 0.39, 0.401), 3, Duration::from_millis(10), &tx, &c);
        assert!(matches!(next(&mut rx), Lifecycle::Begin { .. }));
        s.frame(&frame(3, 0.37, 0.6), 3, Duration::from_millis(20), &tx, &c);
        assert_eq!(s.owner, Owner::Rift); // committed direction ignores later wobble
        assert!((c.latest(1).unwrap().total_x + 0.08).abs() < 1e-6);
        assert!(rx.try_recv().is_err()); // no per-frame actor traffic
        s.frame(&frame(4, 0.37, 0.6), 4, Duration::from_millis(30), &tx, &c);
        assert!(matches!(next(&mut rx), Lifecycle::End { cancelled: true, .. }));
        s.frame(&frame(3, 0.2, 0.4), 3, Duration::from_millis(40), &tx, &c);
        assert!(rx.try_recv().is_err());
        s.frame(&[], 0, Duration::from_millis(50), &tx, &c);
        assert!(rx.try_recv().is_err());
    }
    #[test]
    fn workspace_threshold_and_inversion_fire_only_once() {
        for invert in [false, true] {
            let (mut s, c, tx, mut rx) = setup_settings(false, 3, invert);
            for (i, x) in [0.5, 0.49, 0.45, 0.4, 0.3].into_iter().enumerate() {
                let time = Duration::from_millis(i as u64 * 10);
                s.frame(&frame(3, x, 0.5), 3, time, &tx, &c);
                if i < 3 {
                    assert!(rx.try_recv().is_err());
                }
            }
            let Lifecycle::Workspace { next, context, .. } = next(&mut rx) else {
                panic!("workspace action");
            };
            assert_eq!(next, !invert);
            assert_eq!(context.space, SpaceId::new(10));
            assert!(rx.try_recv().is_err());
            assert!(c.latest(1).is_none());
        }
    }
    #[test]
    fn stationary_wobble_is_filtered_without_losing_slow_accumulated_motion() {
        let (mut s, c, tx, mut rx) = setup(true);
        s.frame(&frame(3, 0.5, 0.5), 3, Duration::ZERO, &tx, &c);
        s.frame(&frame(3, 0.55, 0.5), 3, Duration::from_millis(10), &tx, &c);
        assert!(matches!(next(&mut rx), Lifecycle::Begin { .. }));
        let held = c.latest(1).unwrap().total_x;
        assert_eq!(held, 0.0, "intent-recognition travel must be invisible");
        for (time, x) in [(20, 0.55005), (30, 0.54995), (40, 0.5501), (50, 0.5502)] {
            s.frame(&frame(3, x, 0.5), 3, Duration::from_millis(time), &tx, &c);
            let sample = c.latest(1).unwrap();
            assert_eq!(
                sample.total_x, held,
                "stationary fingers must not move the camera"
            );
            assert_eq!(sample.timestamp, Duration::from_millis(time));
        }
        s.frame(&frame(3, 0.5504, 0.5), 3, Duration::from_secs(1), &tx, &c);
        assert!((c.latest(1).unwrap().total_x - held - 0.0016).abs() < 1e-6);
        assert!(s.active);
        assert!(rx.try_recv().is_err());
        s.frame(&[], 0, Duration::from_millis(1010), &tx, &c);
        assert!(matches!(next(&mut rx), Lifecycle::End { cancelled: false, .. }));
    }
    #[test]
    fn dock_delivery_prevents_a_late_physical_claim() {
        for (native_owner, axis) in [
            (Owner::System, HORIZONTAL),
            (Owner::System, VERTICAL),
            (Owner::Rift, HORIZONTAL),
        ] {
            let (mut s, c, tx, mut rx) = setup(true);
            c.ownership_guard().dock_owner[axis] = Some(native_owner);
            s.frame(&frame(3, 0.5, 0.5), 3, Duration::ZERO, &tx, &c);
            s.frame(&frame(3, 0.6, 0.5), 3, Duration::from_secs(1), &tx, &c);
            if native_owner == Owner::System {
                assert!(
                    rx.try_recv().is_err(),
                    "Dock and Rift must not both handle a stroke"
                );
            } else {
                assert!(
                    matches!(rx.try_recv().unwrap().1, Event::Gesture(Lifecycle::Begin { .. })),
                    "reserving native delivery must still allow slow physical recognition"
                );
            }
        }
    }
    #[test]
    fn sequential_finger_lift_keeps_normal_release() {
        let (mut s, c, tx, mut rx) = setup(true);
        for (time, count, x) in [
            (0, 3, 0.5),
            (10, 3, 0.51),
            (20, 3, 0.55),
            (25, 2, 0.55),
            (30, 0, 0.55),
        ] {
            let contacts = frame(count, x, 0.5);
            s.frame(&contacts, count, Duration::from_millis(time), &tx, &c);
        }
        assert!(matches!(next(&mut rx), Lifecycle::Begin { .. }));
        let Lifecycle::End { sample, cancelled } = next(&mut rx) else {
            panic!("release");
        };
        assert!(
            !cancelled,
            "lifting fingers one at a time is an ordinary release"
        );
        assert_eq!(sample.timestamp, Duration::from_millis(30));
        assert!(rx.try_recv().is_err());
    }
}
