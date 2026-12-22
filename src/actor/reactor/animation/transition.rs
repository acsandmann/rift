//! Tiling layout transition animations (critically damped spring + fixed-duration
//! easing curves). Kept completely separate from scrolling viewport motion.

use std::time::{Duration, Instant};

use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use super::{
    Frame, FrameBatch, PresenterControl, advance_sample, animation_interval, fallback_interval,
    sample_delay,
};
use crate::actor::app::{AppThreadHandle, FrameSource, Request, WindowId};
use crate::actor::reactor::TransactionId;
use crate::common::config::AnimationEasing;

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
        let omega = SPRING_OMEGA_PER_DURATION / duration.as_secs_f64().max(MIN_DURATION_SECS);
        let t = dt.as_secs_f64();
        let wt = omega * t;
        let e = (-wt).exp();
        Self {
            omega,
            xx: e * (1.0 + wt),
            xv: e * t,
            vx: -omega * wt * e,
            vv: e * (1.0 - wt),
        }
    }

    pub(super) fn advance(
        self,
        frame: CGRect,
        target: CGRect,
        velocity: &mut [f64; 4],
        [tol_x, tol_y]: [f64; 2],
    ) -> CGRect {
        let mut p = [
            frame.origin.x,
            frame.origin.y,
            frame.size.width,
            frame.size.height,
        ];
        let g = [
            target.origin.x,
            target.origin.y,
            target.size.width,
            target.size.height,
        ];
        for i in 0..4 {
            let d = p[i] - g[i];
            p[i] = g[i] + self.xx * d + self.xv * velocity[i];
            velocity[i] = self.vx * d + self.vv * velocity[i];
        }
        // Future error is exp(-s) * (d + s * (d + v/ω)), s = ωt. Once both
        // coefficients stay inside tolerance, this edge cannot leave it.
        let rests = |d: f64, v: f64, tol: f64| d.abs() < tol && (d + v / self.omega).abs() < tol;
        let [dx, dy, dw, dh] = [p[0] - g[0], p[1] - g[1], p[2] - g[2], p[3] - g[3]];
        let [vx, vy, vw, vh] = *velocity;
        if rests(dx, vx, tol_x)
            && rests(dy, vy, tol_y)
            && rests(dx + dw, vx + vw, tol_x)
            && rests(dy + dh, vy + vh, tol_y)
        {
            *velocity = [0.0; 4];
            return target;
        }
        // A momentum reversal can momentarily push size negative.
        CGRect::new(
            CGPoint::new(p[0], p[1]),
            CGSize::new(p[2].max(0.0), p[3].max(0.0)),
        )
    }
}

/// Snap to whole points, rounding both edges of resizing tiles so shared dividers stay locked.
fn align_frame(frame: CGRect, target: CGRect, resizing: [bool; 2]) -> CGRect {
    let axis = |o: f64, l: f64, goal: f64, resize| {
        let min = o.round();
        (
            min,
            if resize {
                ((o + l).round() - min).max(0.0)
            } else {
                goal
            },
        )
    };
    let (x, w) = axis(frame.origin.x, frame.size.width, target.size.width, resizing[0]);
    let (y, h) = axis(
        frame.origin.y,
        frame.size.height,
        target.size.height,
        resizing[1],
    );
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}

#[derive(Debug)]
pub struct Animation {
    pub(super) easing: AnimationEasing,
    pub(super) interval: Duration,
    pub(super) duration: Duration,
    pub(super) display: u32,
    pub(super) started: Instant,
    pub(super) sampled: Instant,
    pub(super) next_sample: Instant,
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
    pub(super) age: Duration,
    pub(super) txid: TransactionId,
    // Size held while only the position animates; `to.size` is applied on settle.
    pub(super) slide: Option<CGSize>,
    // Hidden behind a same-app cover; written once after the app's animated tiles settle.
    pub(super) deferred: bool,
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
        if !self.deferred && !std::mem::replace(&mut self.leased, true) {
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
        if std::mem::replace(&mut self.leased, false) {
            self.handle.cancel_window_animation(self.wid);
        }
    }

    fn at_target(&self) -> bool { self.from == self.to && self.velocity == [0.0; 4] }

    fn settled(&self) -> bool { !self.deferred && self.announced && self.at_target() }

    fn sample(
        &mut self,
        sample: TransitionSample,
        allow_early_resize_settle: bool,
    ) -> Option<Frame> {
        if self.deferred || self.settled() {
            return None;
        }
        let raw = match sample {
            TransitionSample::Spring { step, dt, timeout } => {
                self.age += dt;
                if self.age >= timeout {
                    self.from = self.to;
                    self.velocity = [0.0; 4];
                } else {
                    let tol = |from: f64, to: f64, v: f64| {
                        let resizing =
                            self.slide.is_none() && ((from - to).abs() > 0.5 || v != 0.0);
                        if resizing && allow_early_resize_settle {
                            RESIZE_SETTLE_TOLERANCE
                        } else {
                            SETTLE_TOLERANCE
                        }
                    };
                    let tolerance = [
                        tol(self.from.size.width, self.to.size.width, self.velocity[2]),
                        tol(self.from.size.height, self.to.size.height, self.velocity[3]),
                    ];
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
                    interpolate_frame(
                        self.from,
                        self.to,
                        ease(easing, self.age.as_secs_f64() / duration.as_secs_f64()),
                    )
                }
            }
            TransitionSample::Finish => {
                self.from = self.to;
                self.velocity = [0.0; 4];
                self.to
            }
        };
        let frame = if self.at_target() {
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
        if matches!(sample, TransitionSample::Curve { .. }) && frame == self.to {
            self.from = self.to;
        }
        // Stationary retargets still publish once to acknowledge their transaction.
        if frame == self.frame && (self.announced || frame != self.to) {
            return None;
        }
        let set_size = frame.size != self.frame.size;
        self.frame = frame;
        self.announced = true;
        Some((self.wid, frame, set_size, self.txid, FrameSource::Ordinary))
    }
}

impl Animation {
    pub(super) fn new(fps: f64, duration: f64, easing: AnimationEasing) -> Self {
        let now = Instant::now();
        Self {
            easing,
            interval: animation_interval(fps),
            duration: Duration::from_secs_f64(duration),
            display: 0,
            started: now,
            sampled: now,
            next_sample: now,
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
            slide: None,
            deferred: false,
            leased: false,
        });
    }

    pub(super) fn mark_handled(&mut self, wid: WindowId) { self.handled_windows.push(wid); }

    pub(super) fn is_empty(&self) -> bool { self.windows.is_empty() }

    pub(super) fn is_complete(&self) -> bool {
        self.windows.iter().all(|w| w.settled() || !w.handle.can_write_frames())
    }

    pub(super) fn activate(mut self, previous: Option<Self>) -> Option<Self> {
        let now = Instant::now();
        let (sampled, next_sample) = if let Some(prev) = previous {
            let same_profile = prev.easing == self.easing && prev.duration == self.duration;
            let springs =
                prev.easing == AnimationEasing::Spring && self.easing == AnimationEasing::Spring;
            for mut old in prev.windows {
                if !old.leased && !old.deferred {
                    continue;
                }
                if let Some(window) = self.windows.iter_mut().find(|w| w.wid == old.wid) {
                    if old.deferred {
                        window.from = old.from;
                        window.frame = old.from;
                        window.slide = None;
                    } else if window.deferred {
                        old.cancel();
                        window.from = old.frame;
                        window.frame = old.frame;
                    } else {
                        window.leased = true;
                        window.frame = old.frame;
                        let unchanged = same_profile && window.to == old.to;
                        window.slide = old.slide.filter(|_| unchanged);
                        if old.slide.is_some() && window.slide.is_none() {
                            // The app still shows the held size, not the sampled one.
                            window.from = old.frame;
                            if springs {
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
                    }
                } else if self.handled_windows.contains(&old.wid) {
                    old.cancel();
                } else {
                    if !old.deferred && !same_profile {
                        old.from = old.frame;
                        old.velocity = [0.0; 4];
                        old.age = Duration::ZERO;
                    }
                    self.windows.push(old);
                }
            }
            let next_sample = if prev.interval == self.interval {
                prev.next_sample
            } else {
                now + fallback_interval(self.interval)
            };
            (prev.sampled, next_sample)
        } else {
            (now, now + fallback_interval(self.interval))
        };
        if self.windows.is_empty() {
            return None;
        }
        self.windows.sort_unstable_by_key(|w| w.wid.pid);
        for window in &mut self.windows {
            window.begin();
        }
        self.started = now;
        self.sampled = sampled;
        self.next_sample = next_sample;
        Some(self)
    }

    pub(super) fn tick(
        &mut self,
        now: Instant,
        refresh: Option<Duration>,
        frames: &mut FrameBatch,
    ) -> Option<Duration> {
        if self.is_complete() {
            return None;
        }
        if let Some(wait) = sample_delay(now, self.next_sample, self.interval, refresh) {
            let end = self.deadline();
            if now < end {
                return Some(wait.min(end - now));
            }
        }
        if now > self.sampled {
            self.next_sample = advance_sample(now, self.next_sample, self.interval, refresh);
            self.send_frame(now, frames);
        }
        (!self.is_complete())
            .then(|| self.next_sample.min(self.deadline()).saturating_duration_since(now))
    }

    fn deadline(&self) -> Instant {
        if self.easing == AnimationEasing::Spring {
            return self.next_sample;
        }
        let remaining = self
            .windows
            .iter()
            .filter(|w| !w.deferred && !w.settled())
            .map(|w| self.duration.saturating_sub(w.age))
            .min()
            .unwrap_or_default();
        self.sampled + remaining
    }

    fn sample_into(&mut self, sample: TransitionSample, frames: &mut FrameBatch) {
        let allow_early_resize_settle = self.windows.iter().filter(|w| !w.deferred).count() == 1;
        for window in &mut self.windows {
            if let Some(frame) = window.sample(sample, allow_early_resize_settle) {
                frames.push(&window.handle, frame);
            }
        }
    }

    pub(super) fn send_frame(&mut self, now: Instant, frames: &mut FrameBatch) {
        let limit = MAX_STEP.max(self.interval.saturating_mul(2));
        let dt = now.saturating_duration_since(self.sampled).min(limit);
        let sample = if self.duration.is_zero() {
            TransitionSample::Finish
        } else if dt.is_zero() {
            return;
        } else if self.easing == AnimationEasing::Spring {
            TransitionSample::Spring {
                step: SpringStep::new(dt, self.duration),
                dt,
                timeout: self.duration.saturating_mul(4).max(Duration::from_secs(1)),
            }
        } else {
            TransitionSample::Curve {
                easing: self.easing,
                dt,
                duration: self.duration,
            }
        };
        self.sampled = now;
        self.sample_into(sample, frames);
    }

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

    pub(super) fn finish_all(&mut self) {
        let mut frames = FrameBatch::default();
        self.sample_into(TransitionSample::Finish, &mut frames);
        frames.flush();
        self.end_settled();
    }

    pub(super) fn end_settled(&mut self) {
        // Reconcile only after flushing the final frame. Keep readbacks off an
        // app's critical path while another of its tiles is still in motion.
        for group in self.windows.chunk_by_mut(|a, b| a.wid.pid == b.wid.pid) {
            if group.iter().all(|w| w.deferred || w.settled() || !w.handle.can_write_frames()) {
                for window in group.iter_mut().filter(|w| !w.deferred) {
                    window.end();
                }
                for window in group.iter_mut().filter(|w| w.deferred) {
                    window.deferred = false;
                    window.from = window.to;
                    window.frame = window.to;
                    window.announced = true;
                    let _ = window.handle.send(Request::set_window_frame(
                        window.wid,
                        window.to,
                        window.txid,
                        true,
                    ));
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
            shared.publish(w.wid, &w.handle, w.frame, initialize);
        }
    }
}

#[cfg(test)]
pub(super) fn get_frame(a: CGRect, b: CGRect, t: f64) -> CGRect {
    interpolate_frame(a, b, ease(AnimationEasing::EaseInOut, t))
}

fn interpolate_frame(a: CGRect, b: CGRect, s: f64) -> CGRect {
    let blend = |x: f64, y: f64| if x == y { x } else { x + (y - x) * s };
    CGRect::new(
        CGPoint::new(blend(a.origin.x, b.origin.x), blend(a.origin.y, b.origin.y)),
        CGSize::new(
            blend(a.size.width, b.size.width),
            blend(a.size.height, b.size.height),
        ),
    )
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
