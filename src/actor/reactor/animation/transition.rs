//! Tiling layout transition animations (critically damped spring + fixed-duration
//! easing curves). Kept completely separate from scrolling viewport motion.

use std::time::{Duration, Instant};

use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use super::{
    Frame, FrameBatch, PresenterControl, animation_interval, fallback_interval,
    stage_transition_windows,
};
use crate::actor::app::{AppThreadHandle, FrameSource, Request, WindowId};
use crate::actor::reactor::TransactionId;
use crate::common::config::AnimationEasing;

/// At nine time constants a cold spring has covered 99.88% of the distance.
/// A 215 ms settle time corresponds to a 150 ms response (2π / ω).
const SPRING_OMEGA_PER_DURATION: f64 = 9.0;
const MIN_DURATION_SECS: f64 = 0.001;
const MAX_STEP: Duration = Duration::from_nanos(33_333_333);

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
        scale: f64,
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
        // coefficients round inside the target pixel, this edge cannot leave it.
        let rests = |d: f64, v: f64, tol: f64| d.abs() < tol && (d + v / self.omega).abs() < tol;
        let [vx, vy, vw, vh] = *velocity;
        let pixel = 0.5 / scale.max(1.0);
        let dx = next.origin.x - target.origin.x;
        let dy = next.origin.y - target.origin.y;
        if rests(dx, vx, pixel)
            && rests(dy, vy, pixel)
            && rests(dx + (next.size.width - target.size.width), vx + vw, 0.5)
            && rests(dy + (next.size.height - target.size.height), vy + vh, 0.5)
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

/// Snap both edges of resizing tiles to the same whole-point dividers. Pure
/// translations keep their size and can use every physical pixel.
fn align_frame(frame: CGRect, target: CGRect, resizing: [bool; 2], scale: f64) -> CGRect {
    let axis = |origin: f64, length: f64, final_length: f64, resize| {
        if resize {
            let min = origin.round();
            (min, ((origin + length).round() - min).max(0.0))
        } else {
            ((origin * scale).round() / scale, final_length)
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
    pub(super) scale: f64,
    pub(super) display: u32,
    pub(super) windows: Vec<TransitionWindow>,
    pub(super) handled_windows: Vec<WindowId>,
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
    pub(super) leased: bool,
    pub(super) announced: bool,
}

#[derive(Clone, Copy)]
pub(super) enum TransitionSample {
    Spring {
        step: SpringStep,
        dt: Duration,
        timeout: Duration,
        scale: f64,
    },
    Curve {
        easing: AnimationEasing,
        dt: Duration,
        duration: Duration,
        scale: f64,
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

    pub(super) fn sample(&mut self, sample: TransitionSample) -> Option<Frame> {
        if self.settled() {
            return None;
        }
        let (raw, scale) = match sample {
            TransitionSample::Spring { step, dt, timeout, scale } => {
                self.age += dt;
                if self.age >= timeout {
                    self.from = self.to;
                    self.velocity = [0.0; 4];
                } else {
                    self.from = step.advance(self.from, self.to, &mut self.velocity, scale);
                }
                (self.from, scale)
            }
            TransitionSample::Curve { easing, dt, duration, scale } => {
                self.age += dt;
                if self.age >= duration {
                    self.from = self.to;
                    (self.to, scale)
                } else {
                    let t = self.age.as_secs_f64() / duration.as_secs_f64();
                    (interpolate_frame(self.from, self.to, ease(easing, t)), scale)
                }
            }
            TransitionSample::Finish => {
                self.from = self.to;
                self.velocity = [0.0; 4];
                (self.to, 1.0)
            }
        };
        let frame = if self.from == self.to && self.velocity == [0.0; 4] {
            self.to
        } else {
            let resizing = [
                self.from.size.width != self.to.size.width || self.velocity[2] != 0.0,
                self.from.size.height != self.to.size.height || self.velocity[3] != 0.0,
            ];
            align_frame(raw, self.to, resizing, scale)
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
        for mut old in self.animation.windows {
            if !old.leased {
                continue;
            }
            if let Some(window) = next.windows.iter_mut().find(|w| w.wid == old.wid) {
                window.leased = true;
                window.frame = old.frame;
                let unchanged = same_profile && window.to == old.to;
                if unchanged
                    || (self.animation.easing == AnimationEasing::Spring
                        && next.easing == AnimationEasing::Spring)
                {
                    window.from = old.from;
                    window.velocity = old.velocity;
                } else {
                    window.from = old.frame;
                }
                if unchanged {
                    window.age = old.age;
                    window.announced = old.announced && old.txid == window.txid;
                }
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
        let Animation {
            duration,
            easing,
            scale,
            interval,
            ..
        } = self.animation;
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
                scale,
            }
        } else {
            TransitionSample::Curve { easing, dt, duration, scale }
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
            scale: 1.0,
            display: 0,
            windows: vec![],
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
    }

    pub(super) fn is_empty(&self) -> bool { self.windows.is_empty() }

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
        for group in self.windows.chunk_by_mut(|a, b| a.wid.pid == b.wid.pid) {
            if group.iter().all(|w| w.settled() || !w.handle.can_write_frames()) {
                for window in group {
                    window.end();
                }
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
    }

    pub(super) fn stop(&mut self) {
        for window in &mut self.windows {
            window.cancel();
        }
        self.windows.clear();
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
