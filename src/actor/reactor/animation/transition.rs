//! Tiling layout transition animations (critically damped spring + fixed-duration
//! easing curves). Kept completely separate from scrolling viewport motion.

use std::time::{Duration, Instant};

use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use super::{
    Frame, FrameBatch, PresenterControl, animation_interval, fallback_interval, occluded_by_cover,
    stage_transition_windows,
};
use crate::actor::app::{AppThreadHandle, FrameSource, Request, WindowId};
use crate::actor::reactor::TransactionId;
use crate::common::config::AnimationEasing;
use crate::model::tx_store::WindowTxStore;
use crate::sys::window_server::WindowServerId;

/// At nine time constants a cold spring has covered 99.88% of the distance.
/// A 215 ms settle time corresponds to a 150 ms response (2π / ω).
const SPRING_OMEGA_PER_DURATION: f64 = 9.0;
const MIN_DURATION_SECS: f64 = 0.001;
const MAX_STEP: Duration = Duration::from_nanos(33_333_333);
const SETTLE_TOLERANCE: f64 = 0.5;
/// Browser and Electron windows take 15-30 ms per AXSize, so an isolated resize
/// snaps early instead of spending 4-6 reflows on the last few points.
const RESIZE_SETTLE_TOLERANCE: f64 = 3.0;

/// Closed-form critically damped harmonic spring (`damping_ratio = 1.0`).
///
/// One transition matrix per display sample. Normal samples use exact elapsed
/// time. A stall discards excess time instead of replaying missed frames.
#[derive(Clone, Copy, Debug)]
pub(super) struct SpringStep {
    omega: f64,
    xx: f64,
    xv: f64,
    vx: f64,
    vv: f64,
}

impl SpringStep {
    pub(super) fn new(dt: Duration, duration: Duration) -> Self {
        let duration = duration.as_secs_f64().max(MIN_DURATION_SECS);
        let omega = SPRING_OMEGA_PER_DURATION / duration;
        let t = dt.as_secs_f64();
        let omega_t = omega * t;
        let envelope = (-omega_t).exp();
        Self {
            omega,
            xx: envelope * (1.0 + omega_t),
            xv: envelope * t,
            vx: -omega * omega_t * envelope,
            vv: envelope * (1.0 - omega_t),
        }
    }

    pub(super) fn advance(
        self,
        frame: CGRect,
        target: CGRect,
        velocity: &mut [f64; 4],
        tolerance: [f64; 2],
    ) -> CGRect {
        let mut next = frame;
        for ((value, goal), v) in [
            (&mut next.origin.x, target.origin.x),
            (&mut next.origin.y, target.origin.y),
            (&mut next.size.width, target.size.width),
            (&mut next.size.height, target.size.height),
        ]
        .into_iter()
        .zip(velocity.iter_mut())
        {
            let delta = *value - goal;
            let offset = self.xx * delta + self.xv * *v;
            *v = self.vx * delta + self.vv * *v;
            *value = goal + offset;
        }
        // Future error is exp(-s) * (d + s * (d + v/ω)), s = ωt. Once both
        // coefficients stay inside tolerance, this edge cannot leave it.
        let rests = |d: f64, v: f64, tol: f64| d.abs() < tol && (d + v / self.omega).abs() < tol;
        let [vx, vy, vw, vh] = *velocity;
        let [tol_x, tol_y] = tolerance;
        let dx = next.origin.x - target.origin.x;
        let dy = next.origin.y - target.origin.y;
        if rests(dx, vx, tol_x)
            && rests(dy, vy, tol_y)
            && rests(dx + (next.size.width - target.size.width), vx + vw, tol_x)
            && rests(dy + (next.size.height - target.size.height), vy + vh, tol_y)
        {
            *velocity = [0.0; 4];
            return target;
        }
        // A momentum reversal can momentarily push size negative.
        next.size.width = next.size.width.max(0.0);
        next.size.height = next.size.height.max(0.0);
        next
    }
}

/// Safety timeout for a spring carrying momentum through reversals.
pub(super) fn spring_timeout(duration: Duration) -> Duration {
    duration.saturating_mul(4).max(Duration::from_secs(1))
}

/// Snap to whole points, rounding both edges of resizing tiles so shared
/// dividers stay locked.
fn align_frame(frame: CGRect, target: CGRect, resizing: [bool; 2]) -> CGRect {
    let axis = |origin: f64, length: f64, final_length: f64, resize| {
        let min = origin.round();
        if resize {
            (min, ((origin + length).round() - min).max(0.0))
        } else {
            (min, final_length)
        }
    };
    let (x, width) = axis(frame.origin.x, frame.size.width, target.size.width, resizing[0]);
    let (y, height) = axis(
        frame.origin.y,
        frame.size.height,
        target.size.height,
        resizing[1],
    );
    CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
}

#[derive(Debug)]
pub(super) struct ActiveAnimation {
    pub(super) animation: Animation,
    pub(super) started: Instant,
    pub(super) sampled: Instant,
    pub(super) next_sample: Instant,
}

#[derive(Debug)]
pub struct Animation {
    pub(super) easing: AnimationEasing,
    pub(super) interval: Duration,
    pub(super) duration: Duration,
    pub(super) display: u32,
    pub(super) windows: Vec<TransitionWindow>,
    pub(super) deferred_windows: Vec<DeferredWindow>,
    pub(super) handled_windows: Vec<WindowId>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DeferredState {
    Pending,
    Flushed,
    Abandoned,
}

/// A window hidden behind `cover` that moves once, after the cover settles.
#[derive(Debug)]
pub(super) struct DeferredWindow {
    pub(super) handle: AppThreadHandle,
    pub(super) wid: WindowId,
    pub(super) wsid: Option<WindowServerId>,
    pub(super) store: WindowTxStore,
    pub(super) cover: WindowId,
    pub(super) cover_txid: TransactionId,
    pub(super) stack_offset: f64,
    pub(super) from: CGRect,
    pub(super) to: CGRect,
    pub(super) txid: TransactionId,
    pub(super) state: DeferredState,
}

impl DeferredWindow {
    pub(super) fn is_pending(&self) -> bool { self.state == DeferredState::Pending }

    fn still_pending_in_store(&self) -> bool {
        self.wsid.is_none_or(|wsid| {
            self.store
                .get(&wsid)
                .is_some_and(|rec| rec.txid == self.txid && rec.target().is_some())
        })
    }

    pub(super) fn abandon(&mut self) {
        if self.is_pending() {
            self.state = DeferredState::Abandoned;
            if let Some(wsid) = self.wsid {
                self.store.fail(wsid, self.txid);
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct TransitionWindow {
    pub(super) handle: AppThreadHandle,
    pub(super) wid: WindowId,
    // Start frame for fixed-duration curves; continuous unrounded state for springs.
    pub(super) from: CGRect,
    pub(super) to: CGRect,
    // Last published frame.
    pub(super) frame: CGRect,
    // Spring velocities in points per second for x, y, width, height.
    pub(super) velocity: [f64; 4],
    // Elapsed motion time since this window's target last changed.
    pub(super) age: Duration,
    pub(super) txid: TransactionId,
    // Size held while only the position animates; `to.size` is applied on settle.
    pub(super) slide: Option<CGSize>,
    pub(super) leased: bool,
    pub(super) announced: bool,
}

#[derive(Clone, Copy)]
pub(super) enum TransitionSample {
    Spring {
        step: SpringStep,
        dt: Duration,
        timeout: Duration,
    },
    Curve {
        easing: AnimationEasing,
        dt: Duration,
        duration: Duration,
    },
    Finish,
}

impl TransitionWindow {
    fn begin(&mut self) {
        if !std::mem::replace(&mut self.leased, true) {
            let _ = self.handle.send(Request::BeginWindowAnimation(
                self.wid,
                FrameSource::Ordinary,
                Default::default(),
            ));
        }
    }

    fn end(&mut self) {
        if std::mem::replace(&mut self.leased, false) {
            let _ = self.handle.send(Request::EndWindowAnimation(self.wid, Default::default()));
        }
    }

    pub(super) fn cancel(&mut self) {
        self.leased = false;
        self.handle.cancel_window_animation(self.wid);
    }

    fn settled(&self) -> bool {
        self.announced && self.from == self.to && self.velocity == [0.0; 4]
    }

    pub(super) fn sample(
        &mut self,
        sample: TransitionSample,
        allow_early_resize_settle: bool,
    ) -> Option<Frame> {
        if self.settled() {
            return None;
        }

        let tolerance = |from: f64, to: f64, velocity: f64| {
            let resizing = self.slide.is_none() && ((from - to).abs() > 0.5 || velocity != 0.0);
            if resizing && allow_early_resize_settle {
                RESIZE_SETTLE_TOLERANCE
            } else {
                SETTLE_TOLERANCE
            }
        };
        let tolerance = [
            tolerance(self.from.size.width, self.to.size.width, self.velocity[2]),
            tolerance(self.from.size.height, self.to.size.height, self.velocity[3]),
        ];

        let raw = match sample {
            TransitionSample::Spring { step, dt, timeout } => {
                self.age += dt;
                if self.age >= timeout {
                    self.from = self.to;
                    self.velocity = [0.0; 4];
                } else {
                    self.from = step.advance(self.from, self.to, &mut self.velocity, tolerance);
                }
                self.from
            }
            TransitionSample::Curve { easing, dt, duration } => {
                self.age += dt;
                if self.age >= duration {
                    self.from = self.to;
                    self.to
                } else {
                    let t = self.age.as_secs_f64() / duration.as_secs_f64();
                    interpolate_frame(self.from, self.to, ease(easing, t))
                }
            }
            TransitionSample::Finish => {
                self.from = self.to;
                self.velocity = [0.0; 4];
                self.to
            }
        };
        let frame = if self.from == self.to && self.velocity == [0.0; 4] {
            self.to
        } else if let Some(size) = self.slide {
            CGRect::new(CGPoint::new(raw.origin.x.round(), self.to.origin.y), size)
        } else {
            let resizing = [
                self.from.size.width != self.to.size.width || self.velocity[2] != 0.0,
                self.from.size.height != self.to.size.height || self.velocity[3] != 0.0,
            ];
            align_frame(raw, self.to, resizing)
        };
        // All fixed curves are monotone. Once both rounded edges reach their
        // destination no later sample can move them.
        if matches!(sample, TransitionSample::Curve { .. }) && frame == self.to {
            self.from = self.to;
        }
        // Even a stationary retarget needs one publication to acknowledge its
        // transaction. The app actor skips attributes already at their goal.
        if frame == self.frame && (self.announced || frame != self.to) {
            return None;
        }
        let set_size = frame.size != self.frame.size;
        self.frame = frame;
        self.announced = true;
        Some((self.wid, frame, set_size, self.txid, FrameSource::Ordinary))
    }
}

impl ActiveAnimation {
    pub(super) fn start(mut animation: Animation) -> Option<Self> {
        if animation.is_empty() {
            return None;
        }
        animation.windows.sort_unstable_by_key(|w| w.wid.pid);
        animation.begin();
        let started = Instant::now();
        let next_sample = started + fallback_interval(animation.interval);
        Some(Self {
            animation,
            started,
            sampled: started,
            next_sample,
        })
    }

    pub(super) fn replace_with(self, mut next: Animation) -> Self {
        let same_profile =
            self.animation.easing == next.easing && self.animation.duration == next.duration;
        let springs = self.animation.easing == AnimationEasing::Spring
            && next.easing == AnimationEasing::Spring;
        for mut old in self.animation.windows {
            if !old.leased {
                continue;
            }
            if let Some(window) = next.windows.iter_mut().find(|w| w.wid == old.wid) {
                window.leased = true;
                window.frame = old.frame;
                let unchanged = same_profile && window.to == old.to;
                // A slide survives only while its target and free edge are unchanged.
                window.slide = window.slide.and(old.slide).filter(|_| unchanged);
                if old.slide.is_some() && window.slide.is_none() {
                    // The app still shows the held size, not the sampled one.
                    window.from = old.frame;
                    if unchanged || springs {
                        let [vx, vy, ..] = old.velocity;
                        window.velocity = [vx, vy, 0.0, 0.0];
                    }
                } else if unchanged || springs {
                    window.from = old.from;
                    window.velocity = old.velocity;
                } else {
                    window.from = old.frame;
                }
                if unchanged {
                    window.age = old.age;
                    window.announced = old.announced && old.txid == window.txid;
                }
            } else if let Some(deferred) =
                next.deferred_windows.iter_mut().find(|d| d.wid == old.wid)
            {
                old.cancel();
                deferred.from = old.frame;
            } else if next.handled_windows.contains(&old.wid) {
                old.cancel();
            } else {
                if !same_profile {
                    old.from = old.frame;
                    old.velocity = [0.0; 4];
                    old.age = Duration::ZERO;
                }
                next.windows.push(old);
            }
        }
        for mut old in self.animation.deferred_windows {
            if !old.is_pending() {
                continue;
            }
            if let Some(window) = next.windows.iter_mut().find(|w| w.wid == old.wid) {
                window.from = old.from;
                window.frame = old.from;
                window.slide = None;
                continue;
            }
            if let Some(deferred) = next.deferred_windows.iter_mut().find(|d| d.wid == old.wid) {
                deferred.from = old.from;
                continue;
            }
            if next.handled_windows.contains(&old.wid) {
                continue;
            }

            let cover = next.windows.iter().find(|w| w.wid == old.cover);
            if cover.is_some_and(|w| w.txid == old.cover_txid) {
                next.deferred_windows.push(old);
            } else if !old.still_pending_in_store() {
                old.abandon();
            } else if let Some(cover) = cover
                && occluded_by_cover(cover.to, old.from, old.to, old.stack_offset, false)
            {
                old.cover_txid = cover.txid;
                next.deferred_windows.push(old);
            } else {
                next.add_window(&old.handle, old.wid, old.from, old.to, old.txid);
            }
        }
        next.windows.sort_unstable_by_key(|w| w.wid.pid);
        next.begin();
        let started = Instant::now();
        let next_sample = if self.animation.interval == next.interval {
            self.next_sample
        } else {
            started + fallback_interval(next.interval)
        };
        Self {
            animation: next,
            started,
            sampled: self.sampled,
            next_sample,
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        // A fixed curve can end between capped samples. Springs settle on
        // samples, so a stall must never leave a timer deadline in the past.
        if self.animation.easing == AnimationEasing::Spring {
            return self.next_sample;
        }
        let remaining = self
            .animation
            .windows
            .iter()
            .filter(|w| !w.settled())
            .map(|w| self.animation.duration.saturating_sub(w.age))
            .min()
            .unwrap_or_default();
        self.sampled + remaining
    }

    pub(super) fn send_frame(&mut self, now: Instant, frames: &mut FrameBatch) {
        let Animation { duration, easing, interval, .. } = self.animation;
        // Bound stalls without slowing down deliberately capped motion. A
        // requested interval can straddle two native refresh opportunities.
        let limit = MAX_STEP.max(interval.saturating_mul(2));
        let dt = now.saturating_duration_since(self.sampled).min(limit);
        let sample = if duration.is_zero() {
            TransitionSample::Finish
        } else if dt.is_zero() {
            return;
        } else if easing == AnimationEasing::Spring {
            TransitionSample::Spring {
                step: SpringStep::new(dt, duration),
                dt,
                timeout: spring_timeout(duration),
            }
        } else {
            TransitionSample::Curve { easing, dt, duration }
        };
        self.sampled = now;
        stage_transition_windows(&mut self.animation.windows, sample, frames);
    }

    pub(super) fn is_complete(&self) -> bool {
        self.animation
            .windows
            .iter()
            .all(|w| w.settled() || !w.handle.can_write_frames())
    }
}

impl Animation {
    pub(super) fn new(fps: f64, duration: f64, easing: AnimationEasing) -> Self {
        let interval = animation_interval(fps);
        Self {
            easing,
            interval,
            duration: Duration::from_secs_f64(duration),
            display: 0,
            windows: vec![],
            deferred_windows: vec![],
            handled_windows: vec![],
        }
    }

    pub(super) fn add_window(
        &mut self,
        handle: &AppThreadHandle,
        wid: WindowId,
        start: CGRect,
        finish: CGRect,
        txid: TransactionId,
    ) {
        self.windows.push(TransitionWindow {
            handle: handle.clone(),
            wid,
            from: start,
            to: finish,
            announced: false,
            frame: start,
            velocity: [0.0; 4],
            age: Duration::ZERO,
            txid,
            slide: None,
            leased: false,
        });
    }

    pub(super) fn mark_handled(&mut self, wid: WindowId) { self.handled_windows.push(wid); }

    pub fn skip_to_end(&self) {
        for window in &self.windows {
            _ = window.handle.send(Request::set_window_frame(
                window.wid,
                window.to,
                window.txid,
                true,
            ));
        }
        for window in &self.deferred_windows {
            if window.is_pending() {
                _ = window.handle.send(Request::set_window_frame(
                    window.wid,
                    window.to,
                    window.txid,
                    true,
                ));
            }
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.windows.is_empty() && self.deferred_windows.is_empty()
    }

    fn begin(&mut self) {
        for window in &mut self.windows {
            window.begin();
        }
    }

    pub(super) fn finish_all(&mut self) {
        let mut frames = FrameBatch::default();
        stage_transition_windows(&mut self.windows, TransitionSample::Finish, &mut frames);
        frames.flush();
        self.end_settled();
    }

    pub(super) fn end_settled(&mut self) {
        // Reconcile only after flushing the final frame. Keep readbacks off an
        // app's critical path while another of its tiles is still in motion.
        let mut ended_pids = Vec::new();
        for group in self.windows.chunk_by_mut(|a, b| a.wid.pid == b.wid.pid) {
            if group.iter().all(|w| w.settled() || !w.handle.can_write_frames()) {
                ended_pids.push(group[0].wid.pid);
                for window in group {
                    window.end();
                }
            }
        }
        // The cover's EndWindowAnimation is queued on the same app actor by now, so
        // the covered write runs after the cover's final frame is confirmed.
        for deferred in &mut self.deferred_windows {
            if !deferred.is_pending() {
                continue;
            }
            let cover = self
                .windows
                .iter()
                .find(|w| w.wid == deferred.cover && w.txid == deferred.cover_txid);
            match cover {
                Some(cover)
                    if cover.handle.can_write_frames() && deferred.handle.can_write_frames() =>
                {
                    if !ended_pids.contains(&cover.wid.pid) {
                        continue;
                    }
                    deferred.state = DeferredState::Flushed;
                    let _ = deferred.handle.send(Request::SetCoveredWindowFrame {
                        wid: deferred.wid,
                        frame: deferred.to,
                        txid: deferred.txid,
                        cover: deferred.cover,
                        cover_txid: deferred.cover_txid,
                        expected_cover: cover.to,
                        authority: Default::default(),
                    });
                }
                _ => deferred.abandon(),
            }
        }
    }

    pub(super) fn cancel_windows(&mut self, windows: &[WindowId]) {
        self.windows.retain_mut(|window| {
            if windows.binary_search(&window.wid).is_ok() {
                window.cancel();
                false
            } else {
                true
            }
        });
        self.deferred_windows.retain_mut(|window| {
            let cancelled =
                [window.wid, window.cover].iter().any(|wid| windows.binary_search(wid).is_ok());
            if cancelled {
                window.abandon();
            }
            !cancelled
        });
    }

    pub(super) fn stop(&mut self) {
        for window in &mut self.windows {
            window.cancel();
        }
        for window in &mut self.deferred_windows {
            window.abandon();
        }
        self.windows.clear();
        self.deferred_windows.clear();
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
        for w in &self.deferred_windows {
            let reported = if w.state == DeferredState::Flushed {
                w.to
            } else {
                w.from
            };
            let (handle, frame) =
                shared.frames.entry(w.wid).or_insert_with(|| (w.handle.clone(), reported));
            *frame = reported;
            if initialize {
                *handle = w.handle.clone();
            }
        }
    }
}

#[cfg(test)]
pub(super) fn get_frame(a: CGRect, b: CGRect, t: f64) -> CGRect {
    interpolate_frame(a, b, ease(AnimationEasing::EaseInOut, t))
}

fn interpolate_frame(a: CGRect, b: CGRect, s: f64) -> CGRect {
    CGRect {
        origin: CGPoint {
            x: blend(a.origin.x, b.origin.x, s),
            y: blend(a.origin.y, b.origin.y, s),
        },
        size: CGSize {
            width: blend(a.size.width, b.size.width, s),
            height: blend(a.size.height, b.size.height, s),
        },
    }
}

fn ease(easing: AnimationEasing, t: f64) -> f64 {
    use AnimationEasing::*;

    if matches!(easing, Linear | Spring) || t == 0.0 || t == 1.0 {
        return t;
    }

    let ease_in = |x: f64| match easing {
        EaseInSine | EaseOutSine | EaseInOutSine => 1.0 - (x * std::f64::consts::FRAC_PI_2).cos(),
        EaseInQuad | EaseOutQuad | EaseInOutQuad => x * x,
        EaseInCubic | EaseOutCubic | EaseInOutCubic => x.powi(3),
        EaseInQuart | EaseOutQuart | EaseInOutQuart => x.powi(4),
        EaseInQuint | EaseOutQuint | EaseInOutQuint => x.powi(5),
        EaseInExpo | EaseOutExpo | EaseInOutExpo => (10.0 * (x - 1.0)).exp2(),
        EaseInOut | EaseInCirc | EaseOutCirc | EaseInOutCirc => 1.0 - (1.0 - x * x).sqrt(),
        Linear | Spring => x,
    };
    match easing {
        EaseInSine | EaseInQuad | EaseInCubic | EaseInQuart | EaseInQuint | EaseInExpo
        | EaseInCirc => ease_in(t),
        EaseOutSine | EaseOutQuad | EaseOutCubic | EaseOutQuart | EaseOutQuint | EaseOutExpo
        | EaseOutCirc => 1.0 - ease_in(1.0 - t),
        _ if t < 0.5 => ease_in(2.0 * t) * 0.5,
        _ => 1.0 - ease_in(2.0 * (1.0 - t)) * 0.5,
    }
}

fn blend(a: f64, b: f64, s: f64) -> f64 { if a == b { a } else { a + (b - a) * s } }
