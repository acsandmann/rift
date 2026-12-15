//! Display cadence for a locked screen.
//!
//! `NSScreen::displayLinkWithTarget:selector:` is created on the main thread
//! (AppKit requirement), then transferred immediately to a dedicated
//! `QOS_CLASS_USER_INTERACTIVE` run-loop thread (`rift-display-link`) so vblank
//! ticks and pause/resume calls are never blocked by main-thread UI or SkyLight work.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use dispatchr::queue;
use dispatchr::time::Time;
use objc2::rc::{Retained, autoreleasepool};
use objc2::{AnyThread, DeclaredClass, MainThreadMarker, define_class, msg_send, sel};
use objc2_app_kit::NSScreen;
use objc2_core_foundation::CFRunLoop;
use objc2_foundation::{NSObject, NSObjectProtocol, NSRunLoop, NSRunLoopCommonModes};
use objc2_quartz_core::{CADisplayLink, CAFrameRateRange};
use parking_lot::Mutex;

use super::dispatch::{DispatchExt, set_current_thread_user_interactive};
use super::run_loop::WakeupHandle;
use super::screen::{NSScreenExt, ScreenId};

thread_local! {
    static LINKS: RefCell<HashMap<u64, Retained<CADisplayLink>>> = RefCell::new(HashMap::new());
}
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Transfers a newly created, unscheduled `CADisplayLink` once from the main
/// thread to the dedicated `rift-display-link` run-loop thread, which owns all
/// subsequent mutations (`addToRunLoop:`, `setPaused:`, `invalidate`).
struct SendLink(Retained<CADisplayLink>);

// SAFETY: Created on main before scheduling on any run loop, transferred once
// to `rift-display-link`, and exclusively accessed from that thread afterwards.
unsafe impl Send for SendLink {}

enum LinkCmd {
    Attach {
        id: u64,
        link: SendLink,
        state: Arc<State>,
    },
    SetPaused {
        id: u64,
        state: Arc<State>,
    },
    Invalidate {
        id: u64,
    },
}

struct DisplayLinkThread {
    commands: Arc<Mutex<Vec<LinkCmd>>>,
    wakeup: WakeupHandle,
}

impl DisplayLinkThread {
    fn global() -> &'static Self {
        static THREAD: OnceLock<DisplayLinkThread> = OnceLock::new();
        THREAD.get_or_init(Self::spawn)
    }

    fn spawn() -> Self {
        let commands: Arc<Mutex<Vec<LinkCmd>>> = Arc::new(Mutex::new(Vec::new()));
        let (ready_tx, ready_rx) = crossbeam_channel::bounded(1);
        let worker_commands = Arc::clone(&commands);
        std::thread::Builder::new()
            .name("rift-display-link".into())
            .spawn(move || {
                set_current_thread_user_interactive();
                let wakeup = WakeupHandle::for_current_thread(0, move || {
                    let pending = std::mem::take(&mut *worker_commands.lock());
                    if pending.is_empty() {
                        return;
                    }
                    autoreleasepool(|_| {
                        for cmd in pending {
                            apply_link_cmd(cmd);
                        }
                    });
                });
                let _ = ready_tx.send(wakeup);
                CFRunLoop::run();
            })
            .expect("display link thread");
        let wakeup = ready_rx.recv().expect("display link thread ready");
        Self { commands, wakeup }
    }

    fn send(&self, cmd: LinkCmd) {
        self.commands.lock().push(cmd);
        self.wakeup.wake();
    }
}

fn apply_link_cmd(cmd: LinkCmd) {
    match cmd {
        LinkCmd::Attach {
            id,
            link: SendLink(link),
            state,
        } => {
            if state.cancelled.load(Ordering::Acquire) {
                link.invalidate();
                return;
            }
            link.setPaused(state.paused.load(Ordering::Acquire));
            unsafe {
                link.addToRunLoop_forMode(&NSRunLoop::currentRunLoop(), NSRunLoopCommonModes);
            }
            LINKS.with(|links| {
                links.borrow_mut().insert(id, link);
            });
        }
        LinkCmd::SetPaused { id, state } => {
            LINKS.with(|links| {
                if let Some(link) = links.borrow().get(&id) {
                    link.setPaused(state.paused.load(Ordering::Acquire));
                }
            });
        }
        LinkCmd::Invalidate { id } => {
            LINKS.with(|links| {
                if let Some(link) = links.borrow_mut().remove(&id) {
                    link.invalidate();
                }
            });
        }
    }
}

/// One replaceable tick, never a queue. CA and Rust monotonic clocks are bridged
/// on the presenter, so the display-link callback only publishes native timing.
#[derive(Clone, Copy, Debug)]
pub struct DisplayTick {
    pub timestamp: f64,
    pub target_timestamp: f64,
}

#[derive(Default)]
struct LatestTick(Option<DisplayTick>);
impl LatestTick {
    fn publish(&mut self, timestamp: f64, target_timestamp: f64) {
        self.0 = Some(DisplayTick { timestamp, target_timestamp });
    }

    fn take(&mut self) -> Option<DisplayTick> { self.0.take() }
}

struct State {
    wake: Box<dyn Fn() + Send + Sync>,
    pending: AtomicBool,
    latest: Mutex<LatestTick>,
    clock_anchor: Mutex<Option<(Instant, f64)>>,
    refresh_nanos: AtomicU64,
    cancelled: AtomicBool,
    paused: AtomicBool,
}

define_class! {
    // NSObject has no subclassing requirements; the selector matches CADisplayLink's callback.
    #[unsafe(super(NSObject))]
    #[ivars = Arc<State>]
    struct DisplayLinkTarget;

    impl DisplayLinkTarget {
        #[unsafe(method(tick:))]
        fn tick(&self, link: &CADisplayLink) {
            let state = self.ivars();
            if state.cancelled.load(Ordering::Acquire) {
                link.invalidate();
                return;
            }
            let timestamp = link.timestamp();
            let target_timestamp = link.targetTimestamp();
            if state.paused.load(Ordering::Acquire) { return; }
            state.latest.lock().publish(timestamp, target_timestamp);
            if !state.pending.swap(true, Ordering::AcqRel) { (state.wake)(); }
        }
    }
}

/// Sendable lifetime handle; creation queries `NSScreen` on main, then all
/// run-loop ticks and pause/invalidate transitions run on `rift-display-link`.
pub struct DisplayLink {
    id: u64,
    state: Arc<State>,
}

impl DisplayLink {
    pub fn for_display(display: u32, wake: Sender<()>) -> Self {
        Self::create(display, false, move || {
            let _ = wake.try_send(());
        })
    }

    /// Creates a pre-warmed link that stays paused until work arrives, so
    /// `refresh_period()` is populated and the link is already scheduled before
    /// the first animation starts.
    pub fn for_display_paused(display: u32, wake: Sender<()>) -> Self {
        Self::create(display, true, move || {
            let _ = wake.try_send(());
        })
    }

    pub fn for_display_callback(display: u32, wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self::create(display, false, wake)
    }

    fn create(
        display: u32,
        initially_paused: bool,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let state = Arc::new(State {
            wake: Box::new(wake),
            pending: AtomicBool::new(false),
            latest: Mutex::default(),
            clock_anchor: Mutex::new(None),
            refresh_nanos: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            paused: AtomicBool::new(initially_paused),
        });
        queue::main().after_f_s(
            Time::NOW,
            (id, display, state.clone()),
            |(id, display, state)| {
                if state.cancelled.load(Ordering::Acquire) {
                    return;
                }
                let mtm = MainThreadMarker::new().expect("main dispatch queue");
                let Some(screen) = NSScreen::screens(mtm)
                    .iter()
                    .find(|screen| screen.get_number() == Ok(ScreenId::new(display)))
                else {
                    return;
                };
                // Older macOS releases keep the same sampler with a timer clock.
                if !screen.respondsToSelector(sel!(displayLinkWithTarget:selector:)) {
                    return;
                }
                let fps = screen.maximumFramesPerSecond() as f32;
                if fps > 0.0 {
                    let period = Duration::from_secs_f64(1.0 / f64::from(fps));
                    state
                        .refresh_nanos
                        .store(period.as_nanos().min(u64::MAX as u128) as u64, Ordering::Relaxed);
                }
                let target = DisplayLinkTarget::alloc().set_ivars(state.clone());
                let target: Retained<DisplayLinkTarget> = unsafe { msg_send![super(target), init] };
                // The target is retained by the link. It does not retain the link in return.
                let link = unsafe { screen.displayLinkWithTarget_selector(&target, sel!(tick:)) };
                if fps > 0.0 {
                    link.setPreferredFrameRateRange(CAFrameRateRange::new(fps, fps, fps));
                }
                DisplayLinkThread::global().send(LinkCmd::Attach {
                    id,
                    link: SendLink(link),
                    state,
                });
            },
        );
        Self { id, state }
    }

    pub fn set_paused(&self, paused: bool) {
        if self.state.paused.swap(paused, Ordering::AcqRel) == paused {
            return;
        }
        self.state.latest.lock().take();
        self.state.pending.store(false, Ordering::Release);
        DisplayLinkThread::global().send(LinkCmd::SetPaused {
            id: self.id,
            state: self.state.clone(),
        });
    }

    pub fn has_update(&self) -> bool { self.state.pending.load(Ordering::Acquire) }

    pub fn refresh_period(&self) -> Option<Duration> {
        let nanos = self.state.refresh_nanos.load(Ordering::Relaxed);
        (nanos > 0).then(|| Duration::from_nanos(nanos))
    }

    pub fn latest(&self) -> Option<(DisplayTick, Instant)> {
        self.state.pending.store(false, Ordering::Release);
        let tick = self.state.latest.lock().take()?;
        let now = Instant::now();
        let ca_now = objc2_quartz_core::CACurrentMediaTime();
        let target = bridge_ca_timestamp(
            &mut self.state.clock_anchor.lock(),
            now,
            ca_now,
            tick.target_timestamp,
        );
        Some((tick, target))
    }
}

/// Maps a Core Animation `CFTimeInterval` onto Rust's monotonic `Instant` using
/// a stable anchor so consecutive `CADisplayLink` ticks preserve exact frame
/// spacing without per-frame preemption jitter between two clock reads.
fn bridge_ca_timestamp(
    anchor: &mut Option<(Instant, f64)>,
    now: Instant,
    ca_now: f64,
    target_timestamp: f64,
) -> Instant {
    const MAX_ANCHOR_DRIFT_SECS: f64 = 0.05;
    if !ca_now.is_finite() || !target_timestamp.is_finite() {
        return now;
    }
    let (anchor_instant, anchor_ca) = match *anchor {
        Some((inst, ca)) => {
            let expected_ca = ca + now.saturating_duration_since(inst).as_secs_f64();
            if (ca_now - expected_ca).abs() <= MAX_ANCHOR_DRIFT_SECS {
                (inst, ca)
            } else {
                *anchor = Some((now, ca_now));
                (now, ca_now)
            }
        }
        None => {
            *anchor = Some((now, ca_now));
            (now, ca_now)
        }
    };
    let offset = target_timestamp - anchor_ca;
    if !offset.is_finite() || offset.abs() > 86_400.0 {
        return now;
    }
    if offset >= 0.0 {
        anchor_instant + Duration::from_secs_f64(offset)
    } else {
        anchor_instant.checked_sub(Duration::from_secs_f64(-offset)).unwrap_or(now)
    }
}

impl Drop for DisplayLink {
    fn drop(&mut self) {
        self.state.cancelled.store(true, Ordering::Release);
        DisplayLinkThread::global().send(LinkCmd::Invalidate { id: self.id });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_replaces_stale_ticks_and_never_replays_a_sample() {
        let mut ticks = LatestTick::default();
        assert!(ticks.take().is_none());
        for timestamp in [1.0, 2.0, 3.0] {
            ticks.publish(timestamp, timestamp + 0.008);
        }
        let newest = ticks.take().unwrap();
        assert_eq!(newest.timestamp, 3.0);
        assert_eq!(newest.target_timestamp, 3.008);
        assert!(ticks.take().is_none());
        ticks.publish(4.0, 4.008);
        assert_eq!(ticks.take().unwrap().timestamp, 4.0);
        assert!(ticks.take().is_none());
    }

    #[test]
    fn clock_bridge_preserves_exact_cadisplaylink_frame_spacing() {
        let mut anchor = None;
        let base = Instant::now();
        let period = 1.0 / 120.0;

        let t1 = bridge_ca_timestamp(&mut anchor, base, 100.0, 100.0 + period);
        let t2 = bridge_ca_timestamp(
            &mut anchor,
            base + Duration::from_micros(9_500),
            100.0 + period,
            100.0 + 2.0 * period,
        );
        let dt = t2.duration_since(t1).as_secs_f64();
        assert!(
            (dt - period).abs() < 1e-6,
            "anchored bridge must preserve exact CADisplayLink spacing: dt={dt}, period={period}"
        );
    }
}
