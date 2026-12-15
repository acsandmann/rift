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

/// Calibrates critically damped natural frequency so `duration` represents the
/// full visual settle time (~99.88% complete at `t = duration`, matching Rift's
/// `CameraSpring` stiffness ~800 at the default `0.3s` duration).
const SPRING_OMEGA_PER_DURATION: f64 = 9.0;
const MIN_DURATION_SECS: f64 = 0.001;
const SETTLE_SIZE_PT: f64 = 0.5;
const SETTLE_VELOCITY_PT_PER_SEC: f64 = 10.0;

/// Closed-form critically damped harmonic spring (`damping_ratio = 1.0`).
///
/// Compute one transition matrix per display sample, then advance every window's
/// geometry using the exact elapsed time — zero overshoot on cold starts,
/// bit-for-bit framerate-independent, and momentum-preserving across retargets.
#[derive(Clone, Copy, Debug)]
pub(super) struct SpringStep {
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
        let pos_tol = 0.25 / scale.max(1.0);
        let mut next = frame;
        let mut settled = true;
        for ((value, goal, tol), v) in [
            (&mut next.origin.x, target.origin.x, pos_tol),
            (&mut next.origin.y, target.origin.y, pos_tol),
            (&mut next.size.width, target.size.width, SETTLE_SIZE_PT),
            (&mut next.size.height, target.size.height, SETTLE_SIZE_PT),
        ]
        .into_iter()
        .zip(velocity.iter_mut())
        {
            let delta = *value - goal;
            let offset = self.xx * delta + self.xv * *v;
            *v = self.vx * delta + self.vv * *v;
            *value = goal + offset;
            // Crossing the target at speed is not the same as coming to rest.
            settled &= offset.abs() < tol && v.abs() < SETTLE_VELOCITY_PT_PER_SEC;
        }
        if settled {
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

/// Aligns a spring frame for display without introducing size jitter or sub-point
/// resize churn:
/// - Non-resizing axes align origin to physical pixels (`1 / scale`) so pure moves
///   glide at full Retina 120 Hz smoothness with zero `AXSize` writes.
/// - Resizing axes align both edges to whole points so adjacent tiles share the
///   exact same divider pixel without 1 pt gaps, screen-edge overshoot, or
///   sub-point `AXSize` reflows.
pub(super) fn align_spring_frame(
    frame: CGRect,
    target: CGRect,
    velocity: [f64; 4],
    scale: f64,
) -> CGRect {
    let scale = scale.max(1.0);
    let pixel = |v: f64| (v * scale).round() / scale;
    let (x, width) = if frame.size.width == target.size.width && velocity[2] == 0.0 {
        (pixel(frame.origin.x), target.size.width)
    } else {
        let min = frame.origin.x.round();
        let max = (frame.origin.x + frame.size.width).round();
        (min, (max - min).max(0.0))
    };
    let (y, height) = if frame.size.height == target.size.height && velocity[3] == 0.0 {
        (pixel(frame.origin.y), target.size.height)
    } else {
        let min = frame.origin.y.round();
        let max = (frame.origin.y + frame.size.height).round();
        (min, (max - min).max(0.0))
    };
    CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
}

/// Aligns both edges of resizing axes to whole points on fixed-duration curves so
/// adjacent tiles stay locked to the exact same divider pixel without 1 pt gaps,
/// screen-edge overshoot, or sub-point `AXSize` churn.
fn align_curve_frame(frame: CGRect, from: CGRect, to: CGRect) -> CGRect {
    let (x, width) = if from.size.width == to.size.width {
        (frame.origin.x, to.size.width)
    } else {
        let min = frame.origin.x.round();
        let max = (frame.origin.x + frame.size.width).round();
        (min, (max - min).max(0.0))
    };
    let (y, height) = if from.size.height == to.size.height {
        (frame.origin.y, to.size.height)
    } else {
        let min = frame.origin.y.round();
        let max = (frame.origin.y + frame.size.height).round();
        (min, (max - min).max(0.0))
    };
    CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
}

#[derive(Debug)]
pub(super) struct ActiveAnimation {
    pub(super) animation: Animation,
    pub(super) started: Instant,
    pub(super) sampled: Instant,
    pub(super) next_sample: Instant,
    pub(super) complete: bool,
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
    // Elapsed spring time since this window's target last changed.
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
        eased: f64,
        finished: bool,
    },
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

    pub(super) fn spring_settled(&self) -> bool {
        self.from == self.to && self.velocity == [0.0; 4]
    }

    pub(super) fn sample(&mut self, sample: TransitionSample) -> Option<Frame> {
        let (frame, set_size, force) = match sample {
            TransitionSample::Spring { step, dt, timeout, scale } => {
                if self.announced && self.spring_settled() {
                    return None;
                }
                self.age = self.age.saturating_add(dt);
                if self.age >= timeout {
                    self.from = self.to;
                    self.velocity = [0.0; 4];
                } else {
                    self.from = step.advance(self.from, self.to, &mut self.velocity, scale);
                }
                let settled = self.spring_settled();
                let frame = if settled {
                    self.to
                } else {
                    align_spring_frame(self.from, self.to, self.velocity, scale)
                };
                let force = settled && !self.announced;
                (frame, frame.size != self.frame.size || force, force)
            }
            TransitionSample::Curve { eased, finished } => {
                // Easing origin and size together keeps every edge between its
                // endpoints. Whole-point edge alignment on resizing axes locks
                // shared dividers and prevents sub-point AXSize churn while exact
                // final frames reconcile cleanly.
                let frame = if finished {
                    self.to
                } else {
                    align_curve_frame(
                        interpolate_frame(self.from, self.to, eased),
                        self.from,
                        self.to,
                    )
                };
                let set_size = finished || frame.size != self.frame.size;
                (frame, set_size, finished)
            }
        };
        if !force && frame == self.frame {
            return None;
        }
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
            complete: false,
        })
    }

    pub(super) fn replace_with(self, mut next: Animation) -> Self {
        let continuing_spring = self.animation.easing == AnimationEasing::Spring
            && next.easing == AnimationEasing::Spring;
        for window in &mut next.windows {
            if let Some(old) = self.animation.windows.iter().find(|old| old.wid == window.wid) {
                window.from = old.frame;
                window.frame = old.frame;
                if continuing_spring {
                    window.from = old.from;
                    window.velocity = old.velocity;
                    window.age = if window.to == old.to {
                        old.age
                    } else {
                        Duration::ZERO
                    };
                }
                window.leased = old.leased;
                if !window.leased {
                    window.begin();
                }
            } else {
                window.begin();
            }
        }
        for mut old in self.animation.windows {
            if !next.handled_windows.contains(&old.wid) {
                if !continuing_spring {
                    old.from = old.frame;
                    old.velocity = [0.0; 4];
                    old.age = Duration::ZERO;
                }
                if !old.leased {
                    continue;
                }
                next.windows.push(old);
            } else if !next.windows.iter().any(|w| w.wid == old.wid) {
                old.cancel();
            }
        }
        next.windows.sort_unstable_by_key(|w| w.wid.pid);
        let started = Instant::now();
        // Preserve the display cadence under rapid retargets so repeated layout
        // commands never starve frame publication.
        let next_sample = if (continuing_spring || next.interval.is_zero())
            && self.animation.interval == next.interval
        {
            self.next_sample
        } else {
            started + fallback_interval(next.interval)
        };
        Self {
            animation: next,
            started,
            sampled: if continuing_spring {
                self.sampled
            } else {
                started
            },
            next_sample,
            complete: false,
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        if self.animation.easing == AnimationEasing::Spring {
            self.started + spring_timeout(self.animation.duration)
        } else {
            self.started + self.animation.duration
        }
    }

    pub(super) fn send_frame(&mut self, now: Instant, frames: &mut FrameBatch) {
        let duration = self.animation.duration;
        if duration.is_zero() {
            self.animation.stage_frame(1.0, frames);
            self.complete = true;
            return;
        }
        if self.animation.easing == AnimationEasing::Spring {
            let dt = now.saturating_duration_since(self.sampled);
            if dt.is_zero() {
                return;
            }
            let step = SpringStep::new(dt, duration);
            let timeout = spring_timeout(duration);
            stage_transition_windows(
                &mut self.animation.windows,
                TransitionSample::Spring {
                    step,
                    dt,
                    timeout,
                    scale: self.animation.scale,
                },
                frames,
            );
            self.sampled = now;
            self.complete = self.animation.windows.iter().all(TransitionWindow::spring_settled);
            return;
        }
        let elapsed = now.saturating_duration_since(self.started);
        if elapsed >= duration {
            self.animation.stage_frame(1.0, frames);
            self.complete = true;
        } else if now > self.sampled {
            self.animation
                .stage_frame(elapsed.as_secs_f64() / duration.as_secs_f64(), frames);
            self.sampled = now;
        }
    }

    pub(super) fn is_complete(&self) -> bool { self.complete }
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
        self.mark_handled(wid);
    }

    pub(super) fn mark_handled(&mut self, wid: WindowId) {
        if !self.handled_windows.contains(&wid) {
            self.handled_windows.push(wid);
        }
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

    pub(super) fn is_empty(&self) -> bool { self.windows.is_empty() }

    fn begin(&mut self) {
        for window in &mut self.windows {
            window.begin();
        }
    }

    pub(super) fn finish_all(&mut self) {
        let mut frames = FrameBatch::default();
        self.stage_frame(1.0, &mut frames);
        frames.flush();
        self.end();
    }

    fn stage_frame(&mut self, t: f64, frames: &mut FrameBatch) {
        stage_transition_windows(
            &mut self.windows,
            TransitionSample::Curve {
                eased: ease(self.easing, t),
                finished: t == 1.0,
            },
            frames,
        );
    }

    pub(super) fn end(&mut self) {
        for window in &mut self.windows {
            window.end();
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
