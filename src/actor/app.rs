//! The app actor manages messaging to an application using the system
//! accessibility APIs.
//!
//! These APIs support reading and writing window states like position and size.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Debug;
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSRunningApplication;
use objc2_application_services::AXError;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use serde::{Deserialize, Serialize};
use tokio::select;
use tracing::{Span, debug, info, instrument, trace, warn};

use crate::actor;
use crate::actor::reactor::focus::{FocusAuthority, FocusExecution, FocusMode};
use crate::actor::reactor::{self, Event, Requested};
use crate::actor::wm_controller::{self, WmEvent};
use crate::common::collections::{HashMap, HashSet};
use crate::model::hidden_window_placement::ScrollingDisplayBounds;
use crate::model::tx_store::{TransactionId, WindowTxStore};
pub use crate::sys::app::{AppInfo, WindowInfo, pid_t};
use crate::sys::app::{AxWindowObservation, NativeWindowIdentity};
use crate::sys::axuielement::{AXUIElement, Error as AxError};
use crate::sys::enhanced_ui::EnhancedUi;
use crate::sys::event;
use crate::sys::executor::Executor;
use crate::sys::geometry::SameAs;
use crate::sys::observer::Observer;
use crate::sys::process::{ProcessInfo, ProcessSerialNumber};
use crate::sys::window_server::{self, WindowServerId, WindowServerInfo};

const kAXApplicationActivatedNotification: &str = "AXApplicationActivated";
const kAXApplicationDeactivatedNotification: &str = "AXApplicationDeactivated";
const kAXApplicationHiddenNotification: &str = "AXApplicationHidden";
const kAXApplicationShownNotification: &str = "AXApplicationShown";
const kAXMainWindowChangedNotification: &str = "AXMainWindowChanged";
const kAXWindowCreatedNotification: &str = "AXWindowCreated";
const kAXMenuOpenedNotification: &str = "AXMenuOpened";
const kAXMenuClosedNotification: &str = "AXMenuClosed";
const kAXUIElementDestroyedNotification: &str = "AXUIElementDestroyed";
const kAXWindowMovedNotification: &str = "AXWindowMoved";
const kAXWindowResizedNotification: &str = "AXWindowResized";
const kAXWindowMiniaturizedNotification: &str = "AXWindowMiniaturized";
const kAXWindowDeminiaturizedNotification: &str = "AXWindowDeminiaturized";
const kAXTitleChangedNotification: &str = "AXTitleChanged";

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum AxNotificationKind {
    ApplicationActivated = 1,
    ApplicationDeactivated,
    ApplicationHidden,
    ApplicationShown,
    MainWindowChanged,
    WindowCreated,
    MenuOpened,
    MenuClosed,
    WindowDestroyed,
    WindowMoved,
    WindowResized,
    WindowMiniaturized,
    WindowDeminiaturized,
    TitleChanged,
}

const APP_NOTIFICATIONS: &[AxNotificationKind] = &[
    AxNotificationKind::ApplicationActivated,
    AxNotificationKind::ApplicationDeactivated,
    AxNotificationKind::ApplicationHidden,
    AxNotificationKind::ApplicationShown,
    AxNotificationKind::MainWindowChanged,
    AxNotificationKind::WindowCreated,
    AxNotificationKind::MenuOpened,
    AxNotificationKind::MenuClosed,
    AxNotificationKind::TitleChanged,
];

const WINDOW_NOTIFICATIONS: &[AxNotificationKind] = &[
    AxNotificationKind::WindowDestroyed,
    AxNotificationKind::WindowMoved,
    AxNotificationKind::WindowResized,
    AxNotificationKind::WindowMiniaturized,
    AxNotificationKind::WindowDeminiaturized,
];

const WINDOW_ANIMATION_NOTIFICATIONS: &[AxNotificationKind] = &[
    AxNotificationKind::WindowMoved,
    AxNotificationKind::WindowResized,
];

const POST_ANIMATION_ECHO_GRACE: Duration = Duration::from_millis(150);

/// An identifier representing a window.
///
/// This identifier is only valid for the lifetime of the process that owns it.
/// It is not stable across restarts of the window manager.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct WindowId {
    pub pid: pid_t,
    pub idx: NonZeroU32,
}

impl Serialize for WindowId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        rift_protocol::WindowId::from(*self).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for WindowId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let id = rift_protocol::WindowId::deserialize(deserializer)?;
        Ok(Self::new(id.pid, id.idx))
    }
}

impl WindowId {
    pub fn new(pid: pid_t, idx: u32) -> WindowId {
        WindowId {
            pid,
            idx: NonZeroU32::new(idx).unwrap(),
        }
    }

    /// Parse a WindowId from its string representation (format: "WindowId { pid: 123, idx: 456 }")
    pub fn from_debug_string(s: &str) -> Option<WindowId> {
        let id: rift_protocol::WindowId = s.parse().ok()?;
        Some(Self::new(id.pid, id.idx))
    }

    pub fn to_debug_string(&self) -> String {
        rift_protocol::WindowId::from(*self).to_debug_string()
    }
}

impl AxNotificationKind {
    fn from_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            1 => Self::ApplicationActivated,
            2 => Self::ApplicationDeactivated,
            3 => Self::ApplicationHidden,
            4 => Self::ApplicationShown,
            5 => Self::MainWindowChanged,
            6 => Self::WindowCreated,
            7 => Self::MenuOpened,
            8 => Self::MenuClosed,
            9 => Self::WindowDestroyed,
            10 => Self::WindowMoved,
            11 => Self::WindowResized,
            12 => Self::WindowMiniaturized,
            13 => Self::WindowDeminiaturized,
            14 => Self::TitleChanged,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::ApplicationActivated => kAXApplicationActivatedNotification,
            Self::ApplicationDeactivated => kAXApplicationDeactivatedNotification,
            Self::ApplicationHidden => kAXApplicationHiddenNotification,
            Self::ApplicationShown => kAXApplicationShownNotification,
            Self::MainWindowChanged => kAXMainWindowChangedNotification,
            Self::WindowCreated => kAXWindowCreatedNotification,
            Self::MenuOpened => kAXMenuOpenedNotification,
            Self::MenuClosed => kAXMenuClosedNotification,
            Self::WindowDestroyed => kAXUIElementDestroyedNotification,
            Self::WindowMoved => kAXWindowMovedNotification,
            Self::WindowResized => kAXWindowResizedNotification,
            Self::WindowMiniaturized => kAXWindowMiniaturizedNotification,
            Self::WindowDeminiaturized => kAXWindowDeminiaturizedNotification,
            Self::TitleChanged => kAXTitleChangedNotification,
        }
    }
}

fn encode_notification_data(kind: AxNotificationKind, wid: Option<WindowId>) -> usize {
    const KIND_BITS: usize = 8;
    let idx = wid.map_or(0, |wid| wid.idx.get()) as usize;
    (idx << KIND_BITS) | kind as usize
}

fn decode_notification_data(
    pid: pid_t,
    data: usize,
) -> Option<(AxNotificationKind, Option<WindowId>)> {
    const KIND_MASK: usize = (1 << 8) - 1;
    let kind = AxNotificationKind::from_tag((data & KIND_MASK) as u8)?;
    let idx = NonZeroU32::new((data >> 8) as u32);
    let wid = idx.map(|idx| WindowId { pid, idx });
    Some((kind, wid))
}

#[derive(Clone)]
pub struct AppThreadHandle {
    finder_psn: Option<ProcessSerialNumber>,
    requests_tx: actor::Sender<Request>,
    interactive_frames: InteractiveFrameQueue,
    frame_authority: FrameAuthority,
}

/// The topology accepted when this producer was created. Clones held by an old
/// presenter retain their revision even after the reactor accepts a new one.
#[derive(Clone, Debug, Default)]
#[doc(hidden)]
pub struct FrameAuthority(
    Option<(crate::actor::spaces::TopologyGuard, u64)>,
    Option<ScrollingDisplayBounds>,
    Option<f64>,
);

impl FrameAuthority {
    fn is_older_than(&self, other: &Self) -> bool {
        self.0.as_ref().map(|(_, revision)| *revision)
            < other.0.as_ref().map(|(_, revision)| *revision)
    }

    pub(crate) fn is_current(&self) -> bool {
        self.0
            .as_ref()
            .is_none_or(|(guard, revision)| guard.invalidated_revision() <= *revision)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameSource {
    #[default]
    Ordinary,
    Drag,
    Viewport,
}

#[derive(Default)]
struct InteractiveFrames {
    wake_pending: bool,
    sequence: u64,
    latest: HashMap<WindowId, (CGRect, bool, TransactionId, FrameSource, u64, FrameAuthority)>,
}

#[derive(Clone, Default)]
#[doc(hidden)]
/// Actor-local latest-value transport used by [`AppThreadHandle`].
///
/// This is public only because it is carried by the public [`Request`] enum;
/// it is not domain state or a general-purpose queue.
pub struct InteractiveFrameQueue(Arc<Mutex<InteractiveFrames>>);

impl Debug for InteractiveFrameQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InteractiveFrameQueue(...)")
    }
}

impl InteractiveFrameQueue {
    pub(crate) fn drain_with(
        &self,
        mut consume: impl FnMut(WindowId, CGRect, bool, TransactionId, FrameSource, u64, FrameAuthority),
    ) {
        let mut frames = self.0.lock().unwrap();
        frames.wake_pending = false;
        for (wid, (frame, set_size, txid, source, sequence, authority)) in frames.latest.drain() {
            if authority.is_current() {
                consume(wid, frame, set_size, txid, source, sequence, authority);
            }
        }
    }
}

#[cfg(test)]
mod interactive_frame_tests {
    use super::*;

    #[test]
    fn drain_keeps_capacity_and_rearms_one_wake_for_latest_frames() {
        let (handle, mut rx) = AppThreadHandle::channel();
        let window = WindowId::new(1, 1);
        let first = CGRect::new(CGPoint::new(1.0, 0.0), Default::default());
        let latest = CGRect::new(CGPoint::new(2.0, 0.0), Default::default());
        handle.interactive_frames.0.lock().unwrap().latest.reserve(8);
        let capacity = handle.interactive_frames.0.lock().unwrap().latest.capacity();

        handle.send_interactive_frame(
            window,
            first,
            true,
            TransactionId::default(),
            FrameSource::Drag,
        );
        handle.send_interactive_frame(
            window,
            latest,
            false,
            TransactionId::default(),
            FrameSource::Drag,
        );
        let (_, Request::InteractiveFramesPending(queue)) = rx.try_recv().unwrap() else {
            panic!("expected one interactive frame wake");
        };
        assert!(rx.try_recv().is_err());
        let mut received = Vec::new();
        queue.drain_with(|wid, frame, set_size, _, _, _, _| received.push((wid, frame, set_size)));
        assert_eq!(received, vec![(window, latest, true)]);
        assert_eq!(queue.0.lock().unwrap().latest.capacity(), capacity);

        handle.send_interactive_frame(
            window,
            first,
            false,
            TransactionId::default(),
            FrameSource::Drag,
        );
        let (_, Request::InteractiveFramesPending(old_wake)) = rx.try_recv().unwrap() else {
            panic!("wake");
        };
        let through = handle.cancel_interactive_frame(window);
        handle.send_interactive_frame(
            window,
            latest,
            false,
            TransactionId::default(),
            FrameSource::Viewport,
        );
        assert!(rx.try_recv().is_err(), "reuse the outstanding wake");
        old_wake.drain_with(|wid, frame, _, _, source, sequence, _| {
            assert_eq!(wid, window);
            assert_eq!(frame, latest);
            assert_eq!(source, FrameSource::Viewport);
            assert!(
                sequence > through,
                "old cancellation must preserve this newer frame"
            );
        });
        drop(rx);
        handle.send_interactive_frame(
            window,
            first,
            false,
            TransactionId::default(),
            FrameSource::Viewport,
        );
        let pending = handle.interactive_frames.0.lock().unwrap();
        assert!(!pending.wake_pending);
        assert!(pending.latest.is_empty(), "shutdown must discard pending frames");
    }
}

/// Identifies the world snapshot for which an AX window inventory was requested.
///
/// AX window enumeration is asynchronous and space-filtered. A response is only
/// safe to reconcile while both this request and its topology revision are still
/// current in the reactor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WindowInventoryToken {
    pub request_id: u64,
    pub topology_revision: u64,
}

impl AppThreadHandle {
    pub(crate) fn finder_psn(&self) -> Option<ProcessSerialNumber> {
        self.finder_psn.filter(|_| !self.requests_tx.is_closed())
    }

    pub(crate) fn new_for_test(requests_tx: actor::Sender<Request>) -> Self {
        Self::new(requests_tx)
    }

    fn new(requests_tx: actor::Sender<Request>) -> Self {
        AppThreadHandle {
            requests_tx,
            finder_psn: None,
            interactive_frames: Default::default(),
            frame_authority: Default::default(),
        }
    }

    pub fn channel() -> (Self, actor::Receiver<Request>) {
        let (requests_tx, rx) = actor::channel();
        (Self::new(requests_tx), rx)
    }

    pub(crate) fn can_write_frames(&self) -> bool { self.frame_authority.is_current() }

    pub(crate) fn same_actor(&self, other: &Self) -> bool {
        self.requests_tx.same_channel(&other.requests_tx)
    }

    pub(crate) fn set_topology_authority(
        &mut self,
        guard: &crate::actor::spaces::TopologyGuard,
        revision: u64,
    ) {
        self.frame_authority = FrameAuthority(Some((guard.clone(), revision)), None, None);
    }

    pub(crate) fn with_scrolling_bounds(&self, bounds: Option<ScrollingDisplayBounds>) -> Self {
        let mut handle = self.clone();
        handle.frame_authority.1 = bounds;
        handle
    }

    pub(crate) fn with_free_right_edge(&self, edge: Option<f64>) -> Self {
        let mut handle = self.clone();
        handle.frame_authority.2 = edge;
        handle
    }

    pub(crate) fn constrains_scrolling(&self) -> bool { self.frame_authority.1.is_some() }

    pub(crate) fn free_right_edge(&self) -> Option<f64> { self.frame_authority.2 }

    pub fn send(&self, req: Request) -> anyhow::Result<()> {
        let mut req = req;
        match &mut req {
            Request::SetWindowFrames(frames, transaction, mode, _, authority) => {
                trace!(
                    count = frames.len(),
                    ?transaction,
                    ?mode,
                    "Submitting native frame request"
                );
                *authority = self.frame_authority.clone();
            }
            Request::BeginWindowAnimation(_, _, authority)
            | Request::EndWindowAnimation(_, authority) => {
                *authority = self.frame_authority.clone()
            }
            Request::Focus(..) | Request::Stack(..) => {
                return self
                    .requests_tx
                    .try_send(req)
                    .map_err(|_| anyhow::anyhow!("app actor request channel closed"));
            }
            _ => (),
        }
        self.requests_tx.send(req);
        Ok(())
    }

    pub(crate) fn cancel_interactive_frame(&self, wid: WindowId) -> u64 {
        let mut frames = self.interactive_frames.0.lock().unwrap();
        if self.frame_authority.is_current() {
            frames.latest.remove(&wid);
        }
        frames.sequence
    }

    pub(crate) fn cancel_window_animation(&self, wid: WindowId) {
        let through = self.cancel_interactive_frame(wid);
        let _ = self.send(Request::CancelWindowAnimation(
            wid,
            through,
            self.frame_authority.clone(),
        ));
    }

    /// Publish a high-frequency interactive frame without growing the actor queue.
    /// Only the newest frame for each window is retained until the app actor drains it.
    pub(crate) fn send_interactive_frame(
        &self,
        wid: WindowId,
        frame: CGRect,
        set_size: bool,
        txid: TransactionId,
        source: FrameSource,
    ) {
        self.send_interactive_frames([(wid, frame, set_size, txid, source)]);
    }

    /// Publish one application's refresh under one lock and one wake.
    pub(crate) fn send_interactive_frames(
        &self,
        frames: impl IntoIterator<Item = (WindowId, CGRect, bool, TransactionId, FrameSource)>,
    ) {
        let mut pending = self.interactive_frames.0.lock().unwrap();
        if !self.frame_authority.is_current() {
            return;
        }
        let mut changed = false;
        for (wid, frame, set_size, txid, source) in frames {
            trace!(?wid, ?txid, ?source, "Publishing interactive native frame");
            let set_size = set_size
                || pending
                    .latest
                    .get(&wid)
                    .is_some_and(|(_, size, _, old, _, _)| *size && *old == source);
            pending.sequence = pending.sequence.wrapping_add(1);
            let sequence = pending.sequence;
            pending.latest.insert(
                wid,
                (
                    frame,
                    set_size,
                    txid,
                    source,
                    sequence,
                    self.frame_authority.clone(),
                ),
            );
            changed = true;
        }
        if !changed {
            return;
        }
        // Enqueue the wake before releasing the publication lock. Otherwise a
        // second producer could enqueue EndWindowAnimation ahead of this wake.
        if !std::mem::replace(&mut pending.wake_pending, true)
            && self
                .requests_tx
                .try_send(Request::InteractiveFramesPending(
                    self.interactive_frames.clone(),
                ))
                .is_err()
        {
            pending.wake_pending = false;
            pending.latest.clear();
        }
    }
}

impl Debug for AppThreadHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThreadHandle").finish()
    }
}

#[derive(Debug, strum_macros::IntoStaticStr)]
pub enum Request {
    Terminate,
    RefreshWindowInventory(WindowInventoryToken),
    /// Reconcile the authoritative Carbon front-process change with AX state.
    ///
    /// Carbon supplies the activation edge, while the app thread resolves the
    /// focused/main window and the quiet marker before notifying the reactor.
    ApplicationGloballyActivated(pid_t),
    CloseWindow(WindowId),

    SetWindowFrames(
        Vec<(WindowId, CGRect)>,
        TransactionId,
        FrameMode,
        bool,
        FrameAuthority,
    ),
    #[doc(hidden)]
    InteractiveFramesPending(InteractiveFrameQueue),

    BeginWindowAnimation(WindowId, FrameSource, FrameAuthority),
    EndWindowAnimation(WindowId, FrameAuthority),
    CancelWindowAnimation(WindowId, u64, FrameAuthority),

    Focus(WindowId, FocusAuthority, FocusMode),
    Stack(Vec<WindowId>, FocusAuthority),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameMode {
    Full,
    Position,
}

impl Request {
    pub(crate) fn authorized(self) -> Option<(Self, FrameAuthority)> {
        let authority = match &self {
            Self::SetWindowFrames(_, _, _, _, authority)
            | Self::BeginWindowAnimation(_, _, authority)
            | Self::EndWindowAnimation(_, authority)
            | Self::CancelWindowAnimation(_, _, authority) => authority.clone(),
            _ => FrameAuthority::default(),
        };
        (authority.is_current()
            || matches!(
                self,
                Self::EndWindowAnimation(..) | Self::CancelWindowAnimation(..)
            ))
        .then_some((self, authority))
    }

    pub fn set_window_frame(wid: WindowId, frame: CGRect, txid: TransactionId, eui: bool) -> Self {
        Self::SetWindowFrames(
            vec![(wid, frame)],
            txid,
            FrameMode::Full,
            eui,
            Default::default(),
        )
    }

    #[inline]
    fn disables_enhanced_ui(&self) -> bool {
        match self {
            Self::SetWindowFrames(_, _, _, enabled, _) => *enabled,
            _ => false,
        }
    }
}

#[derive(Debug, Copy, Clone, Default, PartialEq, Serialize, Deserialize)]
pub enum Quiet {
    Yes,
    #[default]
    No,
}

struct ExitGuard(wm_controller::Sender, pid_t, AppThreadHandle);
impl Drop for ExitGuard {
    fn drop(&mut self) { self.0.send(WmEvent::AppExited(self.1, self.2.clone())); }
}

pub fn spawn_app_thread(
    pid: pid_t,
    info: AppInfo,
    events_tx: reactor::Sender,
    tx_store: Option<WindowTxStore>,
    wm_tx: wm_controller::Sender,
    handle: AppThreadHandle,
    requests_rx: actor::Receiver<Request>,
) {
    let guard = ExitGuard(wm_tx.clone(), pid, handle.clone());
    if let Err(err) = thread::Builder::new()
        .name(format!("{}({pid})", info.bundle_id.as_deref().unwrap_or("")))
        .spawn(move || {
            let _guard = guard; // Also reports early initialization failures and panics.
            crate::sys::dispatch::set_current_thread_user_interactive();
            let actor = handle.clone();
            let _exit_watch = crate::sys::dispatch::on_proc_exit(pid, move || {
                wm_tx.send(WmEvent::AppTerminated(pid, actor));
            });
            Executor::run(run_app(pid, info, events_tx, tx_store, handle, requests_rx));
        })
    {
        warn!(pid, ?err, "Failed to spawn app thread");
    }
}

const DISCOVERY_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_millis(50),
    Duration::from_millis(150),
    Duration::from_millis(400),
    Duration::from_millis(1000),
];

#[derive(Default)]
struct DiscoveryRetry {
    deadline: Option<Instant>,
    attempts: usize,
    active: bool,
}

impl DiscoveryRetry {
    fn deadline(&self) -> Option<Instant> { self.deadline }

    fn arm(&mut self, now: Instant) {
        self.active = true;
        if self.deadline.is_none() || self.attempts > 0 {
            self.attempts = 0;
            self.deadline = Some(now + DISCOVERY_RETRY_DELAYS[0]);
        }
    }

    fn fire(&mut self, now: Instant) -> bool {
        if self.deadline.is_some_and(|at| at <= now) {
            self.deadline = None;
            self.attempts += 1;
            true
        } else {
            false
        }
    }

    fn on_inventory_result(&mut self, now: Instant, saw_unready: bool, registered_any: bool) {
        if registered_any && !saw_unready {
            self.clear();
            return;
        }
        if !saw_unready && !self.active {
            return;
        }
        if self.deadline.is_some() {
            return;
        }
        if let Some(&delay) = DISCOVERY_RETRY_DELAYS.get(self.attempts) {
            self.active = true;
            self.deadline = Some(now + delay);
        } else {
            self.clear();
        }
    }

    fn clear(&mut self) {
        self.deadline = None;
        self.attempts = 0;
        self.active = false;
    }
}

enum RegisterWindow {
    Registered(WindowInfo, WindowId, Option<WindowServerInfo>),
    Retry,
    Ignored,
}

// AppKit can accept the new origin and height but clip a growing window
// to the old display's right edge until the display change settles.
struct WidthRetry {
    at: Instant,
    wid: WindowId,
    txid: TransactionId,
    observed: CGRect,
    target: CGRect,
    authority: FrameAuthority,
    eui: bool,
}

fn clipped_transfer(
    bounds: Option<ScrollingDisplayBounds>,
    from: CGRect,
    to: CGRect,
    actual: CGRect,
) -> bool {
    actual.size.width + 0.5 < to.size.width
        && actual.size.width > from.size.width
        && actual.origin.same_as(to.origin)
        && (actual.size.height - to.size.height).abs() < 0.5
        && bounds.is_some_and(|b| b.moved_onto_screen(from, to))
}

struct State {
    pid: pid_t,
    bundle_id: Option<String>,
    running_app: Retained<NSRunningApplication>,
    app: AXUIElement,
    observer: Observer,
    events_tx: reactor::Sender,
    windows: HashMap<WindowId, AppWindowState>,
    elem_to_wid: HashMap<AXUIElement, WindowId>,
    main_window: Option<WindowId>,
    activate_on_show: bool,
    is_hidden: bool,
    is_frontmost: bool,
    enhanced_ui: EnhancedUi,
    discovery_retry: DiscoveryRetry,
    width_retries: VecDeque<WidthRetry>,
    tx_store: Option<WindowTxStore>,
    // Shared with the observer callback, which drops echoes of Rift's own writes.
    animating_windows: Rc<RefCell<HashSet<WindowId>>>,
}

struct AppWindowState {
    pub elem: AXUIElement,
    notifications_registered: bool,
    last_seen_txid: TransactionId,
    window_server_id: Option<WindowServerId>,
    title: String,
    is_animating: bool,
    observers_suppressed: bool,
    animation_ended_at: Option<Instant>,
    animation_eui_held: bool,
    animation_authority: FrameAuthority,
    last_animation_frame: Option<(CGRect, FrameAuthority)>,
    // Latest observed or intended geometry; only a hint for choosing AX setters.
    last_known_frame: CGRect,
    frame_source: FrameSource,
}

/// The AX geometry operations used to place a window.
trait FrameTarget {
    fn scrolling_bounds(&self) -> Option<ScrollingDisplayBounds> { None }
    fn free_right_edge(&self) -> Option<f64> { None }
    fn cgs_frame(&self) -> Option<CGRect> { None }
    fn frame(&self) -> Result<CGRect, AxError>;
    fn set_position(&self, origin: CGPoint) -> Result<(), AxError>;
    fn set_size(&self, size: CGSize) -> Result<(), AxError>;
}

impl FrameTarget for AXUIElement {
    fn frame(&self) -> Result<CGRect, AxError> { AXUIElement::frame(self) }

    fn set_position(&self, origin: CGPoint) -> Result<(), AxError> {
        AXUIElement::set_position(self, origin)
    }

    fn set_size(&self, size: CGSize) -> Result<(), AxError> { AXUIElement::set_size(self, size) }
}

/// Fence each setter, including hint-correction and animation-end repairs.
/// Revocation cannot recall an AX call already in flight, but prevents the next
/// setter from starting with coordinates from that topology.
struct AuthorizedFrameTarget<'a, T> {
    target: &'a T,
    authority: &'a FrameAuthority,
    wsid: Option<WindowServerId>,
}

impl<T: FrameTarget> FrameTarget for AuthorizedFrameTarget<'_, T> {
    fn scrolling_bounds(&self) -> Option<ScrollingDisplayBounds> { self.authority.1 }

    fn free_right_edge(&self) -> Option<f64> { self.authority.2 }

    fn cgs_frame(&self) -> Option<CGRect> { self.wsid.and_then(window_server::get_window_frame) }

    fn frame(&self) -> Result<CGRect, AxError> { self.target.frame() }

    fn set_position(&self, origin: CGPoint) -> Result<(), AxError> {
        if self.authority.is_current() {
            self.target.set_position(origin)
        } else {
            Ok(())
        }
    }

    fn set_size(&self, size: CGSize) -> Result<(), AxError> {
        if self.authority.is_current() {
            self.target.set_size(size)
        } else {
            Ok(())
        }
    }
}

/// The AX setters needed to move a window from one frame to another.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct FrameWrites {
    position: bool,
    size: bool,
}

impl FrameWrites {
    fn between(current: CGRect, target: CGRect, mode: FrameMode) -> Self {
        Self {
            position: !current.origin.same_as(target.origin),
            size: mode == FrameMode::Full && !current.size.same_as(target.size),
        }
    }

    fn without(self, done: Self) -> Self {
        Self {
            position: self.position && !done.position,
            size: self.size && !done.size,
        }
    }

    fn any(self) -> bool { self.position || self.size }
}

/// For horizontal rightward shrinks anchored to a free display right edge,
/// moves before shrinking so the temporary overhang clips off-screen right
/// instead of pulling the right edge inward during slow `AXSize` reflows (#763).
fn is_free_right_edge_shrink(elem: &impl FrameTarget, current: CGRect, target: CGRect) -> bool {
    elem.free_right_edge().is_some_and(|edge| {
        target.origin.x > current.origin.x + 0.5
            && target.size.width < current.size.width - 0.5
            && (current.origin.y - target.origin.y).abs() <= 0.5
            && (current.size.height - target.size.height).abs() <= 0.5
            && current.max().x >= edge - 24.0
            && (target.max().x - edge).abs() <= 24.0
    })
}

/// Issues each requested setter independently, since apps may reject one and
/// honor the other. Returns the setters that failed, or `CannotComplete` if the
/// app did not answer. Every setter is still issued in that case: a timed-out
/// setter remains queued and applies once the app recovers.
fn write_frame(
    elem: &impl FrameTarget,
    current: CGRect,
    mut target: CGRect,
    mut writes: FrameWrites,
) -> Result<FrameWrites, AxError> {
    // Moving before growing avoids clamping at a screen edge; shrinking first
    // avoids it in the opposite direction. A frame that grows on one axis and
    // shrinks on the other needs both: still oversized on arrival, the window
    // is clamped against the destination's edge and keeps that origin (#598).
    let grows = target.size.width > current.size.width + 0.5
        || target.size.height > current.size.height + 0.5;
    let shrinks = target.size.width < current.size.width - 0.5
        || target.size.height < current.size.height - 0.5;
    let right_edge_shrink = !grows && is_free_right_edge_shrink(elem, current, target);
    let mut unresponsive = false;
    let mut failed_with = |result: Result<(), AxError>| {
        unresponsive |= matches!(result, Err(AxError::Ax(AXError::CannotComplete)));
        result.is_err()
    };
    let mut failed = FrameWrites::default();
    if writes.size
        && let Some(bounds) = elem.scrolling_bounds()
        && let Some(origin) = bounds.pre_resize_origin(current, target)
    {
        if let Some(origin) = origin {
            failed.position = failed_with(elem.set_position(origin));
            target.origin = origin;
        }
        writes.position = false;
    }
    if writes.position && writes.size && grows && shrinks {
        let shrunk = CGSize::new(
            target.size.width.min(current.size.width),
            target.size.height.min(current.size.height),
        );
        failed.size = failed_with(elem.set_size(shrunk));
    }
    let move_first = grows || right_edge_shrink;
    if writes.position && move_first {
        failed.position = failed_with(elem.set_position(target.origin));
    }
    if writes.size {
        failed.size |= failed_with(elem.set_size(target.size));
    }
    if writes.position && !move_first {
        failed.position = failed_with(elem.set_position(target.origin));
    }
    if unresponsive {
        return Err(AxError::Ax(AXError::CannotComplete));
    }
    Ok(failed)
}

/// Writes `target` and returns the frame observed afterwards.
///
/// `hint` is the last observed or intended frame. It only selects setters: AX
/// notifications are asynchronous, so it may be stale. A full write that
/// WindowServer already confirms skips the AX readback; anything else is read
/// back, unless the app did not answer a setter: the readback would queue behind
/// it and wait out the same timeout. `before_write` runs before each group of
/// setters, including position-only writes.
fn reconcile_frame(
    elem: &impl FrameTarget,
    hint: CGRect,
    target: CGRect,
    mode: FrameMode,
    mut before_write: impl FnMut(),
) -> Result<CGRect, AxError> {
    let bounds = elem.scrolling_bounds();
    let constrain = |frame| bounds.map_or(frame, |bounds| bounds.apply(frame));
    let mut target = constrain(target);
    if mode == FrameMode::Position {
        target.origin = constrain(CGRect::new(target.origin, hint.size)).origin;
    }
    let planned = FrameWrites::between(hint, target, mode);
    let mut failed = FrameWrites::default();
    if planned.any() {
        before_write();
        failed = write_frame(elem, hint, target, planned)?;
    }
    let mut frame = if !failed.any()
        && mode == FrameMode::Full
        && let Some(observed) = elem.cgs_frame()
        && observed.same_as(target)
    {
        observed
    } else {
        elem.frame()?
    };
    // AppKit can snap a small height reduction back to the full display
    // height while accepting the new width. Break that snap once, only on
    // confirmed mismatch, before clamping the origin to the observed size.
    const SNAP_CLEARANCE: f64 = 24.0;
    if planned.size
        && !failed.any()
        && frame.size.height > target.size.height + 0.5
        && frame.size.height - target.size.height <= SNAP_CLEARANCE
        && target.size.height > SNAP_CLEARANCE
        && bounds.is_some_and(|b| b.retained_full_height(frame, target))
    {
        before_write();
        elem.set_size(CGSize::new(
            target.size.width,
            target.size.height - SNAP_CLEARANCE,
        ))?;
        elem.set_size(target.size)?;
        elem.set_position(target.origin)?;
        frame = elem.frame()?;
    }
    let target = CGRect::new(
        constrain(CGRect::new(target.origin, frame.size)).origin,
        target.size,
    );
    // A dimension the hint skipped is wrong, so the hint was stale. Correct it as
    // a full write from the observed frame would, rewriting position with any
    // size correction because some apps move the origin while resizing. A size
    // that was already attempted and a rejected position are not retried.
    let missed = FrameWrites::between(frame, target, mode).without(planned);
    if missed.any() {
        let fix = FrameWrites {
            position: !failed.position,
            size: missed.size,
        };
        before_write();
        let fix_failed = write_frame(elem, frame, target, fix)?;
        failed.position |= fix_failed.position;
        failed.size |= fix_failed.size;
        frame = elem.frame()?;
    }
    // The accepted size may differ (Terminal character cells, app minima).
    // Reuse the readback already required by reconciliation, never requested size.
    let constrained = constrain(CGRect::new(target.origin, frame.size));
    if !failed.position && !constrained.origin.same_as(frame.origin) && bounds.is_some() {
        before_write();
        elem.set_position(constrained.origin)?;
        frame = elem.frame()?;
    }
    if failed.any() {
        debug!(
            ?failed,
            ?frame,
            ?target,
            "AX frame setter failed; reporting observed frame"
        );
    }
    Ok(frame)
}

/// The outcome of a frame write fenced by a topology authority.
#[derive(Debug, PartialEq)]
enum AuthorizedWrite {
    /// Every setter ran under the authority, so the readback acknowledges the write.
    Completed(CGRect),
    /// The authority was revoked during the write. Fenced setters are skipped
    /// without error, so the readback may hold only part of the write and must
    /// not settle it: the next arrange under the new topology rewrites it.
    Revoked(CGRect),
}

fn reconcile_authorized_frame<T: FrameTarget>(
    elem: &AuthorizedFrameTarget<'_, T>,
    hint: CGRect,
    target: CGRect,
    mode: FrameMode,
    before_write: impl FnMut(),
) -> Result<AuthorizedWrite, AxError> {
    let frame = reconcile_frame(elem, hint, target, mode, before_write)?;
    // Revocation never reverts, so any fenced setter leaves the authority stale here.
    Ok(if elem.authority.is_current() {
        AuthorizedWrite::Completed(frame)
    } else {
        AuthorizedWrite::Revoked(frame)
    })
}

impl AuthorizedWrite {
    fn frame(&self) -> CGRect {
        match *self {
            AuthorizedWrite::Completed(frame) | AuthorizedWrite::Revoked(frame) => frame,
        }
    }
}

/// Reports a write's outcome. A revoked write is never acknowledged: the reactor
/// rewrites it once the topology that revoked it is accepted.
fn frame_write_event(wid: WindowId, txid: Option<TransactionId>, write: AuthorizedWrite) -> Event {
    match write {
        AuthorizedWrite::Completed(frame) => {
            Event::WindowFrameChanged(wid, frame, txid, Requested(true), None)
        }
        AuthorizedWrite::Revoked(_) => {
            Event::WindowFrameWriteRevoked(vec![(wid, txid.unwrap_or_default())])
        }
    }
}

/// Intermediate AX writes can be clamped while a growing column still overlaps
/// the screen edge. The intended-frame cache is only a hint: repair against the
/// observed `frame` once motion ends, while EUI is still suppressed. A frame left
/// short of a target whose authority was revoked is not acknowledged either.
fn repair_animation_end<T: FrameTarget>(
    elem: &T,
    wsid: Option<WindowServerId>,
    frame: CGRect,
    (target, authority): (CGRect, FrameAuthority),
    before_write: impl FnMut(),
) -> Result<AuthorizedWrite, AxError> {
    if frame.same_as(target) {
        return Ok(AuthorizedWrite::Completed(frame));
    }
    if !authority.is_current() {
        return Ok(AuthorizedWrite::Revoked(frame));
    }
    reconcile_authorized_frame(
        &AuthorizedFrameTarget {
            target: elem,
            authority: &authority,
            wsid,
        },
        frame,
        target,
        FrameMode::Full,
        before_write,
    )
}

/// Writes a high-frequency interactive frame without AX readback.
///
/// Tiling transitions (`Ordinary`) move before resizing on grows and resize
/// before moving on shrinks to avoid macOS display-edge clamping.
fn write_interactive_frame(
    elem: &impl FrameTarget,
    hint: &mut CGRect,
    mut frame: CGRect,
    mut set_size: bool,
    source: FrameSource,
) {
    if let Some(bounds) = elem.scrolling_bounds() {
        frame = if source == FrameSource::Viewport {
            set_size = false;
            bounds.apply(CGRect::new(frame.origin, hint.size))
        } else {
            bounds.apply(frame)
        };
    }
    if source == FrameSource::Ordinary {
        // A coalesced resize flag describes skipped samples. Compare against
        // the last actor write, including for stationary terminal transactions.
        let writes = FrameWrites::between(*hint, frame, FrameMode::Full);
        let move_first = is_free_right_edge_shrink(elem, *hint, frame)
            || (frame.size.width >= hint.size.width && frame.size.height >= hint.size.height);
        if writes.position && move_first {
            let _ = elem.set_position(frame.origin);
        }
        if writes.size {
            let _ = elem.set_size(frame.size);
        }
        if writes.position && !move_first {
            let _ = elem.set_position(frame.origin);
        }
        *hint = frame;
    } else if set_size || (source != FrameSource::Drag && !hint.size.same_as(frame.size)) {
        let both = FrameWrites { position: true, size: true };
        let _ = write_frame(elem, *hint, frame, both);
        *hint = frame;
    } else {
        let _ = elem.set_position(frame.origin);
        hint.origin = frame.origin;
    }
}

/// Orders `FrameSource::Ordinary` windows within a single app batch so shrinking
/// tiles release space before growing tiles expand into it, avoiding overlap
/// flicker while keeping every window of the app synchronized on the same tick.
fn transition_batch_rank(current: Option<CGRect>, frame: &PendingFrame) -> u8 {
    if frame.source != FrameSource::Ordinary {
        return 1;
    }
    let Some(current) = current else {
        return 1;
    };
    let shrinks = frame.frame.size.width < current.size.width - 0.5
        || frame.frame.size.height < current.size.height - 0.5;
    let grows = frame.frame.size.width > current.size.width + 0.5
        || frame.frame.size.height > current.size.height + 0.5;
    match (shrinks, grows) {
        (true, false) => 0,
        (false, true) => 2,
        _ => 1,
    }
}

/// Drops superseded `WindowMoved` / `WindowResized` notifications for the same
/// window within a single drained batch so bursts read `AXFrame` at most once.
fn coalesce_frame_notifications<E: PartialEq>(
    batch: &mut Vec<(Span, (E, AxNotificationKind, Option<WindowId>, Instant))>,
) {
    let mut i = 0;
    while i < batch.len() {
        if matches!(
            batch[i].1.1,
            AxNotificationKind::WindowMoved | AxNotificationKind::WindowResized
        ) {
            let elem = &batch[i].1.0;
            let mut superseded = false;
            for (_, (other, kind, _, _)) in &batch[i + 1..] {
                if other != elem {
                    continue;
                }
                match kind {
                    AxNotificationKind::WindowMoved | AxNotificationKind::WindowResized => {
                        superseded = true;
                        break;
                    }
                    AxNotificationKind::WindowDestroyed => break,
                    _ => {}
                }
            }
            if superseded {
                batch.remove(i);
                continue;
            }
        }
        i += 1;
    }
}

fn should_drop_pre_end_notification(
    is_animating: bool,
    frame_source: FrameSource,
    animation_ended_at: Option<Instant>,
    observed_at: Instant,
) -> bool {
    is_animating
        || frame_source == FrameSource::Viewport
        || animation_ended_at.is_some_and(|ended| observed_at <= ended)
}

fn is_post_animation_echo(
    animation_ended_at: Option<Instant>,
    observed_at: Instant,
    mouse_down: bool,
    observed_frame: CGRect,
    last_known_frame: CGRect,
) -> bool {
    !mouse_down
        && animation_ended_at.is_some_and(|ended| {
            observed_at.saturating_duration_since(ended) <= POST_ANIMATION_ECHO_GRACE
        })
        && observed_frame.same_as(last_known_frame)
}

/// Reads post-animation geometry for non-viewport transitions via WindowServer
/// (`CGSGetWindowBounds`) so ending a transition avoids synchronous target-app
/// AX readbacks when the window already landed on target (or was cancelled).
/// Falls back to AX `elem.frame()` whenever WindowServer bounds are unavailable
/// or disagree with the intended target so reconciliation always verifies real
/// AX geometry before repairing.
fn read_animation_end_frame(
    elem: &impl FrameTarget,
    target: Option<CGRect>,
    cgs_frame: Option<CGRect>,
) -> Result<CGRect, AxError> {
    if let Some(observed) = cgs_frame
        && target.is_none_or(|desired| observed.same_as(desired))
    {
        return Ok(observed);
    }
    elem.frame()
}

/// Batch-scoped Enhanced UI suppression, acquired before the batch's first frame write.
#[derive(Debug, PartialEq, Eq)]
enum BatchEui {
    NotRequested,
    Deferred,
    Held,
}

impl BatchEui {
    fn new(requested: bool) -> Self {
        if requested {
            Self::Deferred
        } else {
            Self::NotRequested
        }
    }

    /// Returns true exactly once, when a deferred lease must be acquired.
    fn take_deferred(&mut self) -> bool {
        let deferred = *self == Self::Deferred;
        if deferred {
            *self = Self::Held;
        }
        deferred
    }
}

struct PendingFrame {
    span: Span,
    frame: CGRect,
    set_size: bool,
    txid: TransactionId,
    source: FrameSource,
    sequence: u64,
    authority: FrameAuthority,
}

/// Some AX bridges (notably Qt's) surface menu elements through window discovery.
/// They are never valid layout targets, even when they have a WindowServer peer.
fn is_transient_menu_role(role: Option<&str>) -> bool {
    matches!(role, Some("AXPopover" | "AXMenu" | "AXMenuItem"))
}

fn is_menu_backing_window(elem: &AXUIElement, info: &WindowInfo) -> bool {
    if info.ax_role.as_deref() != Some("AXWindow") || info.ax_subrole.as_deref() != Some("AXDialog")
    {
        return false;
    }

    elem.children().is_ok_and(|children| {
        children
            .into_iter()
            .any(|child| child.role().is_ok_and(|role| role == "AXMenu"))
    })
}

impl State {
    fn refresh_window_inventory(&mut self, token: WindowInventoryToken) -> Result<(), AxError> {
        let window_elems = match self.app.windows() {
            Ok(elems) => elems,
            Err(e) => {
                if matches!(e, AxError::Ax(AXError::CannotComplete)) {
                    self.discovery_retry.on_inventory_result(Instant::now(), true, false);
                }
                self.send_event(Event::WindowsDiscovered {
                    pid: self.pid,
                    token,
                    successful: false,
                    new: Default::default(),
                    known_visible: Default::default(),
                });
                return Err(e);
            }
        };
        let mut window_elems: Vec<_> = window_elems
            .into_iter()
            .map(|elem| (elem, NativeWindowIdentity::default()))
            .collect();
        let server_info_by_id = self.visible_window_server_info_map(&mut window_elems);
        let mut new = Vec::with_capacity(window_elems.len());
        let mut known_visible = Vec::with_capacity(window_elems.len());
        let mut seen_wids = HashSet::default();
        let mut observations = Vec::with_capacity(window_elems.len());
        let mut saw_unready = false;
        let mut registered_any = false;

        for (elem, mut identity) in window_elems {
            let wsid = identity.resolve(|| WindowServerId::try_from(&elem).ok());
            let hint = wsid.and_then(|id| server_info_by_id.get(&id).copied());
            let AxWindowObservation {
                mut info,
                parent_id,
                server_info,
            } = match WindowInfo::from_ax_element_with_identity(&elem, hint, &mut identity) {
                Ok(observation) => observation,
                Err(err) => {
                    let id = self.id_with_identity(&elem, &mut identity).ok();
                    trace!(?id, ?err, "Failed to refresh window info; will retry later");
                    saw_unready = true;
                    continue;
                }
            };
            if self.should_ignore_window_info(&elem, &info) {
                continue;
            }
            // Registration needs a real peer or AX minimization before app hiding is applied.
            let can_register = info.is_minimized || server_info.is_some();
            self.normalize_window_info(&elem, &mut info, parent_id);
            if !Self::has_visible_cg_peer(wsid, hint) && !info.is_minimized {
                trace!(pid = ?self.pid, ?wsid, "Ignoring AX window without a visible CG window");
                if wsid.is_some_and(|id| window_server::window_ordered_in(id) != Some(false)) {
                    saw_unready = true;
                }
                continue;
            }
            observations.push((info, (elem, identity, can_register)));
        }

        for (info, (elem, mut identity, can_register)) in
            select_inventory_observations(observations)
        {
            let wid = if let Ok(wid) = self.id_with_identity(&elem, &mut identity) {
                // Aliases can resolve to the same window, whose AX handle may change after sleep.
                if !seen_wids.insert(wid) {
                    continue;
                }
                self.rebind_window_element(wid, elem, &info);
                wid
            } else {
                let Some(idx) =
                    info.sys_id.filter(|_| can_register).and_then(WindowServerId::as_nonzero)
                else {
                    saw_unready = true;
                    continue;
                };
                let wid = WindowId { pid: self.pid, idx };
                self.insert_window(wid, elem, &info);
                seen_wids.insert(wid);
                registered_any = true;
                wid
            };

            if !info.is_minimized {
                known_visible.push(wid);
            }
            new.push((wid, info));
        }

        self.discovery_retry
            .on_inventory_result(Instant::now(), saw_unready, registered_any);
        self.send_event(Event::WindowsDiscovered {
            pid: self.pid,
            token,
            successful: true,
            new,
            known_visible,
        });
        Ok(())
    }

    fn frame_write_is_current(&self, server: Option<WindowServerId>, txid: TransactionId) -> bool {
        server
            .and_then(|id| self.tx_store.as_ref()?.get(&id))
            .is_none_or(|record| record.txid == txid)
    }

    fn some_txid(txid: TransactionId) -> Option<TransactionId> {
        if txid == TransactionId::default() {
            None
        } else {
            Some(txid)
        }
    }

    async fn run(
        mut self,
        info: AppInfo,
        handle: AppThreadHandle,
        requests_rx: actor::Receiver<Request>,
        notifications_rx: actor::Receiver<(
            AXUIElement,
            AxNotificationKind,
            Option<WindowId>,
            Instant,
        )>,
    ) {
        if !self.init(handle.clone(), info) {
            return;
        }

        self.handle_incoming(requests_rx, notifications_rx).await;
    }

    async fn handle_incoming(
        &mut self,
        mut requests_rx: actor::Receiver<Request>,
        mut notifications_rx: actor::Receiver<(
            AXUIElement,
            AxNotificationKind,
            Option<WindowId>,
            Instant,
        )>,
    ) {
        let mut batch = Vec::new();
        let mut pending_frames = HashMap::default();
        let mut ordered = Vec::new();
        let mut notif_batch = Vec::new();
        let mut timer = crate::sys::timer::Timer::manual();
        let mut armed_deadline = None;
        loop {
            let eui_deadline = self.enhanced_ui.restore_deadline();
            let next_deadline = [
                eui_deadline,
                self.discovery_retry.deadline(),
                self.width_retries.front().map(|retry| retry.at),
            ]
            .into_iter()
            .flatten()
            .min();
            if next_deadline != armed_deadline {
                timer.set_next_fire(
                    next_deadline
                        .map_or(Duration::MAX, |at| at.saturating_duration_since(Instant::now())),
                );
                armed_deadline = next_deadline;
            }
            select! {
                biased;
                req = requests_rx.recv() => {
                    let Some(req) = req else { break };
                    batch.push(req);
                    while let Ok(req) = requests_rx.try_recv() {
                        batch.push(req);
                    }
                }
                notif = notifications_rx.recv() => {
                    let Some(notif) = notif else { break };
                    notif_batch.push(notif);
                    while let Ok(notif) = notifications_rx.try_recv() {
                        notif_batch.push(notif);
                    }
                    coalesce_frame_notifications(&mut notif_batch);
                    for (_, (elem, notif, hinted_wid, observed_at)) in notif_batch.drain(..) {
                        autoreleasepool(|_| {
                            self.handle_notification(elem, notif, hinted_wid, observed_at)
                        });
                    }
                    continue;
                }
                _ = &mut timer, if next_deadline.is_some() => {
                    armed_deadline = None;
                    let now = Instant::now();
                    if eui_deadline.is_some_and(|at| at <= now) {
                        autoreleasepool(|_| {
                            self.enhanced_ui.flush_deferred_restore(&self.app, now);
                        });
                    }
                    if self.discovery_retry.fire(now) {
                        self.send_event(Event::WindowInventoryRefreshRequested(self.pid));
                    }
                    while self.width_retries.front().is_some_and(|retry| retry.at <= now) {
                        let retry = self.width_retries.pop_front().unwrap();
                        // Respect newer transactions, user moves and topology changes.
                        if retry.authority.is_current()
                            && let Ok(window) = self.window(retry.wid)
                            && window.last_seen_txid == retry.txid
                            && !window.is_animating
                            && window.last_known_frame.same_as(retry.observed)
                            && self.frame_write_is_current(window.window_server_id, retry.txid)
                            && window
                                .window_server_id
                                .and_then(window_server::get_window_frame)
                                .is_some_and(|frame| frame.same_as(retry.observed))
                        {
                            let request = Request::SetWindowFrames(
                                vec![(retry.wid, retry.target)],
                                retry.txid,
                                FrameMode::Full,
                                retry.eui,
                                retry.authority,
                            );
                            batch.push((Span::current(), request));
                        }
                    }
                    if batch.is_empty() {
                        continue;
                    }
                }
            };
            if autoreleasepool(|_| {
                self.handle_request_batch(&mut batch, &mut pending_frames, &mut ordered)
            }) {
                break;
            }
        }
    }

    fn handle_request_batch(
        &mut self,
        batch: &mut Vec<(Span, Request)>,
        pending_frames: &mut HashMap<WindowId, PendingFrame>,
        ordered: &mut Vec<(WindowId, PendingFrame)>,
    ) -> bool {
        // All requests in this actor target the same application. Coalesce EUI
        // suppression across the entire drained burst instead of toggling the
        // app-level attribute once per window/request, and only once a write is
        // needed. Animation leases nest with this batch lease through the same
        // refcount.
        let mut eui = BatchEui::new(batch.iter().any(|(_, req)| req.disables_enhanced_ui()));

        let mut should_terminate = false;
        let mut drained = batch.drain(..);
        while let Some((span, request)) = drained.next() {
            if matches!(&request,
                Request::Stack(_, authority)
                    if !authority.is_current()
            ) {
                continue;
            }
            if let Request::EndWindowAnimation(wid, auth) = &request
                && !pending_frames.is_empty()
            {
                let rest = drained.as_slice();
                ordered.extend(pending_frames.extract_if(|id, f| {
                    if id == wid {
                        return !auth.is_older_than(&f.authority);
                    }
                    rest.iter()
                        .map_while(|(_, r)| match r {
                            Request::EndWindowAnimation(o, a) => Some((o, a)),
                            _ => None,
                        })
                        .any(|(o, a)| o == id && !a.is_older_than(&f.authority))
                }));
                self.flush_ordered_frames(ordered, &mut eui);
            }
            let _guard = span.enter();
            if !matches!(&request, Request::InteractiveFramesPending(_)) {
                debug!(?self.bundle_id, ?self.pid, ?request, "Got request");
            }
            let request_kind: &'static str = (&request).into();
            match self.handle_request(request, pending_frames, &mut eui) {
                Ok(true) => {
                    should_terminate = true;
                    break;
                }
                Ok(false) => (),
                Err(AxError::Ax(AXError::CannotComplete)) if self.running_app.isTerminated() => {
                    warn!(?self.bundle_id, ?self.pid, "Application terminated without notification");
                    should_terminate = true;
                    break;
                }
                Err(err) => {
                    warn!(?self.bundle_id, ?self.pid, request = request_kind, "Error handling request: {:?}", err);
                }
            }
        }
        drop(drained);

        if !should_terminate && !pending_frames.is_empty() {
            // Drain both buffers each batch, retaining capacity only. The
            // window ID breaks every tie, so sorting needs no scratch buffer.
            ordered.extend(pending_frames.drain());
            self.flush_ordered_frames(ordered, &mut eui);
        }

        if eui == BatchEui::Held {
            self.enhanced_ui.release_deferred();
        }

        should_terminate
    }

    fn flush_ordered_frames(
        &mut self,
        ordered: &mut Vec<(WindowId, PendingFrame)>,
        eui: &mut BatchEui,
    ) {
        if ordered.len() > 1 {
            ordered.sort_unstable_by_key(|(wid, frame)| {
                let current = self.windows.get(wid).map(|w| w.last_known_frame);
                (transition_batch_rank(current, frame), *wid)
            });
        }
        for (wid, frame) in ordered.drain(..) {
            if let Err(err) = self.apply_interactive_frame(wid, frame, eui) {
                warn!(?wid, ?err, "Failed to apply animation frame");
            }
        }
    }

    fn hold_batch_eui(&mut self, eui: &mut BatchEui) {
        if eui.take_deferred() {
            self.enhanced_ui.acquire(&self.app);
        }
    }

    fn require_batch_eui(&mut self, eui: &mut BatchEui) {
        if *eui == BatchEui::NotRequested {
            *eui = BatchEui::Deferred;
        }
        self.hold_batch_eui(eui);
    }

    fn apply_interactive_frame(
        &mut self,
        wid: WindowId,
        pending: PendingFrame,
        eui: &mut BatchEui,
    ) -> Result<(), AxError> {
        if !pending.authority.is_current()
            || !self.frame_write_is_current(self.window(wid)?.window_server_id, pending.txid)
        {
            return Ok(());
        }
        let PendingFrame {
            authority,
            span,
            frame,
            set_size,
            txid,
            source,
            ..
        } = pending;
        let _guard = span.enter();
        // Position samples need suppression too. Acquire through the batch so
        // a failed attempt can be retried on the next sample batch.
        self.require_batch_eui(eui);
        let window = self.windows.get_mut(&wid).ok_or(AxError::NotFound)?;
        if window.is_animating && !window.animation_eui_held {
            self.enhanced_ui.retain();
            window.animation_eui_held = true;
        }
        window.last_seen_txid = txid;
        window.frame_source = source;
        // Release reapplies this frame, including position-only viewport writes.
        window.last_animation_frame = Some((frame, authority.clone()));
        write_interactive_frame(
            &AuthorizedFrameTarget {
                target: &window.elem,
                authority: &authority,
                wsid: None,
            },
            &mut window.last_known_frame,
            frame,
            set_size,
            source,
        );
        Ok(())
    }

    #[instrument(skip_all, fields(?info))]
    #[must_use]
    fn init(&mut self, handle: AppThreadHandle, info: AppInfo) -> bool {
        let extended_timeout_prefixes = ["com.jetbrains.", "org.gnu.Emacs"];
        let timeout = Instant::now()
            + match info.bundle_id.as_deref() {
                Some(id)
                    if extended_timeout_prefixes.iter().any(|prefix| id.starts_with(prefix)) =>
                {
                    Duration::from_secs(60)
                }

                // Busy apps can reject the first AX requests.
                _ => Duration::from_secs(2),
            };
        let mut sleep_dur = Duration::from_millis(20);
        let mut sleep = || {
            let now = Instant::now();
            let Some(remaining) = timeout.checked_duration_since(now) else {
                return false;
            };
            thread::sleep(Duration::min(sleep_dur, remaining));
            sleep_dur = Duration::min(sleep_dur * 2, Duration::from_secs(1));
            true
        };
        for &kind in APP_NOTIFICATIONS {
            let notif = kind.name();
            // App-level notifications are not tied to a specific window, but the
            // observer callback still recovers the notification kind by decoding
            // the refcon hint (see `decode_notification_data`). Registering with the
            // plain `add_notification` would attach a zero hint, which decodes to an
            // invalid tag and causes the notification to be silently dropped - so
            // encode the kind here just like the per-window registrations do.
            let data = encode_notification_data(kind, None);
            loop {
                match self.observer.try_add_notification_with_data(&self.app, notif, data) {
                    Ok(()) => break,
                    Err(AxError::Ax(AXError::NotificationAlreadyRegistered)) => {
                        debug!(
                            pid = ?self.pid,
                            "Watching app for {notif} was already registered; continuing"
                        );
                        break;
                    }
                    Err(err) => {
                        debug!(pid = ?self.pid, ?err, "Watching app for {notif} failed");
                        if !sleep() {
                            return false;
                        }
                    }
                }
            }
        }

        // Electron and Chromium apps (Discord, Slack, VS Code) keep their
        // accessibility tree off until an assistive app asks, so their windows
        // are invisible here and never get hidden with their workspace. Ask now
        // that the app answers AX requests and app notifications are attached.
        while matches!(
            self.app.set_bool_attribute("AXManualAccessibility", true),
            Err(AxError::Ax(AXError::CannotComplete))
        ) {
            if !sleep() {
                break;
            }
        }

        let initial_windows = loop {
            match self.app.windows() {
                Ok(elems) => break elems,
                Err(AxError::Ax(AXError::CannotComplete)) if sleep() => {}
                Err(_) => {
                    self.discovery_retry.arm(Instant::now());
                    break Vec::new();
                }
            }
        };
        let mut initial_window_elements: Vec<_> = initial_windows
            .into_iter()
            .map(|elem| (elem, NativeWindowIdentity::default()))
            .collect();
        let server_info_by_id = self.visible_window_server_info_map(&mut initial_window_elements);

        let window_count = initial_window_elements.len();
        self.windows.reserve(window_count);
        self.elem_to_wid.reserve(window_count);
        let mut windows = Vec::with_capacity(window_count);
        let mut window_server_info = Vec::with_capacity(window_count);

        for (elem, mut identity) in initial_window_elements {
            let wsid = identity.resolve(|| WindowServerId::try_from(&elem).ok());
            let hint = wsid.and_then(|id| server_info_by_id.get(&id).copied());
            if let Some(info) = hint {
                window_server_info.push(info);
            }
            if !Self::has_visible_cg_peer(wsid, hint) {
                trace!(pid = ?self.pid, ?wsid, "Ignoring AX window without a visible CG window");
                if wsid.is_some_and(|id| window_server::window_ordered_in(id) != Some(false)) {
                    self.discovery_retry.arm(Instant::now());
                }
                continue;
            }
            match self.register_window_with_identity(elem, hint, &mut identity) {
                RegisterWindow::Registered(info, wid, _) => windows.push((wid, info)),
                RegisterWindow::Retry => self.discovery_retry.arm(Instant::now()),
                RegisterWindow::Ignored => {}
            }
        }

        self.main_window = self.app.main_window().ok().and_then(|w| self.id(&w).ok());
        self.is_frontmost = self.app.frontmost().unwrap_or(false);

        self.events_tx.send(Event::ApplicationLaunched {
            pid: self.pid,
            handle,
            info,
            is_frontmost: self.is_frontmost,
            main_window: self.main_window,
            visible_windows: windows,
            window_server_info,
        });

        true
    }

    #[instrument(skip_all, fields(app = ?self.app, ?request))]
    fn handle_request(
        &mut self,
        request: Request,
        pending_frames: &mut HashMap<WindowId, PendingFrame>,
        eui: &mut BatchEui,
    ) -> Result<bool, AxError> {
        if let Request::SetWindowFrames(frames, txid, _, _, authority) = &request
            && !authority.is_current()
        {
            self.send_event(Event::WindowFrameWriteRevoked(
                frames.iter().map(|&(wid, _)| (wid, *txid)).collect(),
            ));
            return Ok(false);
        }
        let Some((request, authority)) = request.authorized() else {
            return Ok(false);
        };
        match request {
            Request::Terminate => {
                return Ok(true);
            }
            Request::CloseWindow(wid) => {
                let window = self.window(wid)?;
                if let Some(button) = window.elem.close_button()? {
                    button.press()?;
                    return Ok(false);
                }
                if let Some(wsid) = window.window_server_id
                    && let Err(err) = window_server::make_key_window(self.pid, wsid)
                {
                    warn!(?wid, ?err, "Failed to focus close target");
                    return Ok(false);
                }
                if !event::post_command_w(self.pid) {
                    warn!(?wid, "Failed to post Command-W");
                }
            }
            Request::RefreshWindowInventory(token) => {
                self.refresh_window_inventory(token)?;
            }
            Request::ApplicationGloballyActivated(pid) => {
                if pid == self.pid {
                    self.on_global_activation();
                }
            }
            Request::InteractiveFramesPending(frames) => {
                frames.drain_with(|wid, frame, set_size, txid, source, sequence, authority| {
                    pending_frames.insert(wid, PendingFrame {
                        span: Span::current(),
                        frame,
                        set_size,
                        txid,
                        source,
                        sequence,
                        authority,
                    });
                });
            }
            Request::SetWindowFrames(frames, txid, mode, disable_eui, _) => {
                let mut revoked = Vec::new();
                for (wid, desired) in frames {
                    if !authority.is_current() {
                        revoked.push((wid, txid));
                        continue;
                    }
                    if let Ok(window) = self.window(wid)
                        && !self.frame_write_is_current(window.window_server_id, txid)
                    {
                        continue;
                    }
                    let Ok(window) = self.window_mut(wid) else {
                        self.send_event(Event::WindowFrameWriteFailed(wid, txid));
                        continue;
                    };
                    window.last_seen_txid = txid;
                    window.frame_source = FrameSource::Ordinary;
                    let (elem, wsid, hint) = (
                        window.elem.clone(),
                        window.window_server_id,
                        window.last_known_frame,
                    );

                    // The acknowledgment always carries observed geometry.
                    let result = trace("set_frame", &elem, || {
                        reconcile_authorized_frame(
                            &AuthorizedFrameTarget {
                                target: &elem,
                                authority: &authority,
                                wsid,
                            },
                            hint,
                            desired,
                            mode,
                            || self.hold_batch_eui(eui),
                        )
                    });
                    let write = match self.handle_frame_result(wid, txid, result) {
                        Ok(Some(write)) => write,
                        Ok(None) => continue,
                        Err(error) => {
                            warn!(?wid, ?error, "Failed to reconcile frame");
                            continue;
                        }
                    };
                    let frame = write.frame();
                    let Ok(window) = self.window_mut(wid) else {
                        continue;
                    };
                    window.last_known_frame = frame;
                    if !self.width_retries.is_empty() {
                        self.width_retries.retain(|retry| retry.wid != wid);
                    }
                    if matches!(write, AuthorizedWrite::Completed(_))
                        && mode == FrameMode::Full
                        && clipped_transfer(authority.1, hint, desired, frame)
                    {
                        // Reuse the actor timer. The retry starts on the destination,
                        // so it cannot enqueue itself even for a fixed-width window.
                        self.width_retries.push_back(WidthRetry {
                            at: Instant::now() + Duration::from_millis(32),
                            wid,
                            txid,
                            observed: frame,
                            target: desired,
                            authority: authority.clone(),
                            eui: disable_eui,
                        });
                    }

                    match frame_write_event(wid, Some(txid), write) {
                        Event::WindowFrameWriteRevoked(writes) => revoked.extend(writes),
                        event => self.send_event(event),
                    }
                }
                if !revoked.is_empty() {
                    self.send_event(Event::WindowFrameWriteRevoked(revoked));
                }
            }
            Request::BeginWindowAnimation(wid, source, _) => {
                // Scrolling (`Viewport`) keeps its exact observer teardown path;
                // tiling transitions (`Ordinary`) keep AX observers attached so
                // Frame 1 never stalls on synchronous AXObserverRemoveNotification
                // IPCs, filtering owned notifications in-process instead.
                let (elem, suppress_observers) = {
                    let window = self.window_mut(wid)?;
                    window.animation_authority = authority;
                    let started_animation = !std::mem::replace(&mut window.is_animating, true);
                    if started_animation {
                        window.last_animation_frame = None;
                        window.animation_ended_at = None;
                    }
                    let suppress = source == FrameSource::Viewport
                        && !std::mem::replace(&mut window.observers_suppressed, true);
                    (window.elem.clone(), suppress)
                };
                self.animating_windows.borrow_mut().insert(wid);
                if suppress_observers {
                    self.stop_notifications_for_animation(&elem);
                }
            }
            request @ (Request::EndWindowAnimation(_, _) | Request::CancelWindowAnimation(..)) => {
                let (wid, through) = match request {
                    Request::EndWindowAnimation(wid, _) => (wid, None),
                    Request::CancelWindowAnimation(wid, through, _) => (wid, Some(through)),
                    _ => unreachable!(),
                };
                // An old presenter may retire after a replacement has begun.
                // It can clean up its own lease, never the replacement's lease.
                if self
                    .window_mut(wid)
                    .is_ok_and(|window| authority.is_older_than(&window.animation_authority))
                {
                    return Ok(false);
                }
                if let Some(through) = through {
                    if pending_frames.get(&wid).is_some_and(|frame| {
                        frame.sequence <= through && !authority.is_older_than(&frame.authority)
                    }) {
                        pending_frames.remove(&wid);
                    }
                    if let Ok(window) = self.window_mut(wid)
                        && window
                            .last_animation_frame
                            .as_ref()
                            .is_some_and(|(_, owner)| !authority.is_older_than(owner))
                    {
                        window.last_animation_frame = None;
                    }
                }
                if through.is_none()
                    && pending_frames
                        .get(&wid)
                        .is_some_and(|frame| !authority.is_older_than(&frame.authority))
                    && let Some(frame) = pending_frames.remove(&wid)
                    && let Err(err) = self.apply_interactive_frame(wid, frame, eui)
                {
                    warn!(?wid, ?err, "Failed to flush animation frame on end");
                }
                self.animating_windows.borrow_mut().remove(&wid);
                let Ok(window) = self.window_mut(wid) else {
                    return Ok(false);
                };
                let elem = window.elem.clone();
                let wsid = window.window_server_id;
                let anim_source =
                    std::mem::replace(&mut window.frame_source, FrameSource::Ordinary);
                window.is_animating = false;
                let restore_observers = std::mem::take(&mut window.observers_suppressed);
                let eui_held = std::mem::take(&mut window.animation_eui_held);
                let last_seen_txid = window.last_seen_txid;
                let last_animation_frame = window
                    .last_animation_frame
                    .take_if(|(_, owner)| !authority.is_older_than(owner));
                // A newer target may already be in the shared store. Report the
                // transaction actually written by this actor, including on normal end.
                let txid = Self::some_txid(last_seen_txid);
                let finish_result = (|| -> Result<Option<AuthorizedWrite>, AxError> {
                    let cgs_frame = (anim_source != FrameSource::Viewport)
                        .then_some(wsid)
                        .flatten()
                        .and_then(window_server::get_window_frame);
                    let target_hint = last_animation_frame.as_ref().map(|(target, _)| *target);
                    let result = trace("frame", &elem, || {
                        read_animation_end_frame(&elem, target_hint, cgs_frame)
                    });
                    let frame = match self.handle_frame_result(wid, last_seen_txid, result)? {
                        Some(frame) => frame,
                        None => return Ok(None),
                    };
                    let Some(last_animation_frame) = last_animation_frame else {
                        return Ok(Some(AuthorizedWrite::Completed(frame)));
                    };
                    if !self
                        .frame_write_is_current(self.window(wid)?.window_server_id, last_seen_txid)
                    {
                        return Ok(Some(AuthorizedWrite::Completed(frame)));
                    }
                    let result = trace("set_frame", &elem, || {
                        repair_animation_end(&elem, wsid, frame, last_animation_frame, || {
                            self.require_batch_eui(eui)
                        })
                    });
                    self.handle_frame_result(wid, last_seen_txid, result)
                })();
                if eui_held {
                    self.enhanced_ui.release_deferred();
                }
                if restore_observers {
                    self.restart_notifications_after_animation(&elem);
                }
                let ended_at = Instant::now();
                if let Ok(window) = self.window_mut(wid) {
                    window.animation_ended_at = Some(ended_at);
                }
                let Some(write) = finish_result? else {
                    return Ok(false);
                };
                self.window_mut(wid)?.last_known_frame = write.frame();
                self.send_event(frame_write_event(wid, txid, write));
            }
            Request::Focus(window, authority, mode) => {
                self.flush_focus_frames(pending_frames, eui, &authority, &[window]);
                let result = self.focus_window(window, &authority, mode);
                self.send_event(Event::FocusExecuted(window, authority.generation, result));
            }
            Request::Stack(windows, authority) => {
                self.flush_focus_frames(pending_frames, eui, &authority, &windows);
                for window in windows {
                    if !authority.try_issue() {
                        break;
                    }
                    if let Err(error) = self.window(window).and_then(|w| w.elem.raise()) {
                        debug!(?window, ?error, "AX stacking failed");
                    }
                }
                if authority.is_current() {
                    self.send_event(Event::StackFinished(authority.generation));
                }
            }
        }
        Ok(false)
    }

    #[instrument(skip_all, fields(app = ?self.app, ?notif))]
    fn handle_notification(
        &mut self,
        elem: AXUIElement,
        notif: AxNotificationKind,
        hinted_wid: Option<WindowId>,
        observed_at: Instant,
    ) {
        trace!(?notif, ?elem, "Got notification");
        match notif {
            AxNotificationKind::ApplicationHidden => self.on_application_hidden(),
            AxNotificationKind::ApplicationShown => self.on_application_shown(),
            AxNotificationKind::ApplicationActivated
            | AxNotificationKind::ApplicationDeactivated => _ = self.on_ax_activation_changed(),
            AxNotificationKind::MainWindowChanged => {
                // `AXWindows` is filtered to the current macOS space, so using it as
                // a membership list here will incorrectly "destroy" windows that
                // merely live on another space. This fallback therefore only prunes
                // windows whose AX element has actually gone invalid.
                self.remove_stale_windows();
                // Some apps (notably Java-based ones like IBKR) can report a new
                // main window before AXWindowCreated or before we have fully
                // registered it. Treat main-window changes as a valid discovery
                // path so the new primary window gets tracked immediately.
                self.on_main_window_changed(None, true);
            }
            AxNotificationKind::WindowCreated => {
                if self.id(&elem).is_ok() {
                    return;
                }
                match self.register_window(elem, None) {
                    RegisterWindow::Registered(window, wid, window_server_info) => {
                        let window_server_info = window_server_info
                            .or_else(|| window.sys_id.and_then(window_server::get_window));
                        self.send_event(Event::WindowCreated(
                            wid,
                            window,
                            window_server_info,
                            Some(event::get_mouse_state()),
                        ));
                    }
                    RegisterWindow::Retry => self.discovery_retry.arm(Instant::now()),
                    RegisterWindow::Ignored => {}
                }
            }
            AxNotificationKind::MenuOpened => self.send_event(Event::MenuOpened(self.pid)),
            AxNotificationKind::MenuClosed => self.send_event(Event::MenuClosed(self.pid)),
            AxNotificationKind::WindowDestroyed => {
                #[cfg(feature = "disable-axuielement-destroyed")]
                return;
                #[cfg(not(feature = "disable-axuielement-destroyed"))]
                {
                    let Ok(wid) = self.wid_for_notification(&elem, hinted_wid) else {
                        return;
                    };
                    // A refreshed AXUIElement can reuse the same stable WindowServer-backed
                    // WindowId. Removing by the callback's encoded wid would then let a late
                    // destroy notification for the superseded element tear down the replacement.
                    // Only the element currently bound to this wid owns its lifetime.
                    if !self.is_current_window_element(wid, &elem) {
                        trace!(?wid, "Ignoring destroy notification for superseded AX element");
                        return;
                    }
                    if self.remove_window(wid).is_none() {
                        return;
                    }
                    self.send_event(Event::WindowInvalidated(
                        wid,
                        crate::actor::reactor::WindowInvalidationSource::AxDestroyedNotification,
                    ));

                    self.on_main_window_changed(Some(wid), false);
                }
            }
            AxNotificationKind::WindowMoved | AxNotificationKind::WindowResized => {
                let Ok(wid) = self.wid_for_notification(&elem, hinted_wid) else {
                    return;
                };
                if !self.is_current_window_element(wid, &elem) {
                    trace!(?wid, ?notif, "Ignoring notification for superseded AX element");
                    return;
                }

                let Ok(window) = self.window_mut(wid) else { return };
                if should_drop_pre_end_notification(
                    window.is_animating,
                    window.frame_source,
                    window.animation_ended_at,
                    observed_at,
                ) {
                    trace!(?wid, ?notif, "Ignoring notification during owned frame writes");
                    return;
                }
                let txid = Self::some_txid(window.last_seen_txid);
                let source = window.frame_source;
                let animation_ended_at = window.animation_ended_at;
                let last_known_frame = window.last_known_frame;
                let mouse_state = event::get_mouse_state();
                let mouse_down =
                    mouse_state == event::MouseState::Down || event::is_right_mouse_down();
                if source == FrameSource::Drag && mouse_down {
                    trace!(?wid, ?notif, "Ignoring interactive drag notification");
                    return;
                }
                window.frame_source = FrameSource::Ordinary;
                let frame = match elem.frame() {
                    Ok(frame) => frame,
                    // During display teardown, macOS can send AXWindowMoved after
                    // the old AX element has been invalidated. This is not a
                    // destruction notification. Only AXUIElementDestroyed is
                    // authoritative for removing the app's window record; treating
                    // this transient read failure as a destroy drops manual
                    // workspace ownership before the window is rediscovered.
                    Err(AxError::Ax(AXError::InvalidUIElement)) => {
                        trace!(
                            ?wid,
                            ?notif,
                            "Ignoring invalid AX element from move/resize notification"
                        );
                        return;
                    }
                    Err(AxError::Ax(AXError::CannotComplete)) => return,
                    Err(err) => {
                        debug!(?wid, ?err, "Failed to read frame for window");
                        return;
                    }
                };
                if is_post_animation_echo(
                    animation_ended_at,
                    observed_at,
                    mouse_down,
                    frame,
                    last_known_frame,
                ) {
                    trace!(?wid, ?notif, "Ignoring post-animation echo notification");
                    return;
                }
                if let Some(window) = self.windows.get_mut(&wid) {
                    window.last_known_frame = frame;
                    window.animation_ended_at = None;
                }
                self.send_event(Event::WindowFrameChanged(
                    wid,
                    frame,
                    txid,
                    Requested(false),
                    Some(mouse_state),
                ));
            }
            AxNotificationKind::WindowMiniaturized | AxNotificationKind::WindowDeminiaturized => {
                let Ok(wid) = self.wid_for_notification(&elem, hinted_wid) else {
                    return;
                };
                if !self.is_current_window_element(wid, &elem) {
                    return;
                }
                // A queued notification may predate a newer inventory observation.
                let minimized = if self.is_hidden {
                    Ok(true)
                } else {
                    trace("minimized", &elem, || elem.minimized())
                };
                self.send_event(match minimized {
                    Ok(true) => Event::WindowMinimized(wid),
                    Ok(false) => Event::WindowDeminiaturized(wid),
                    Err(_) => Event::WindowInventoryRefreshRequested(self.pid),
                });
            }
            AxNotificationKind::TitleChanged => {
                let Ok(wid) = self.wid_for_notification(&elem, hinted_wid) else {
                    return;
                };
                if !self.is_current_window_element(wid, &elem) {
                    trace!(?wid, "Ignoring title change for superseded AX element");
                    return;
                }
                let wsid = self.windows.get(&wid).and_then(|window| window.window_server_id);
                let sls_title = wsid
                    .and_then(window_server::window_title)
                    .filter(|(pid, _)| *pid == self.pid)
                    .map(|(_, title)| title);
                match sls_title.map(Ok).unwrap_or_else(|| elem.title()) {
                    Ok(title) => {
                        let Ok(window) = self.window_mut(wid) else {
                            return;
                        };
                        if window.title == title {
                            return;
                        }
                        window.title = title.clone();
                        self.send_event(Event::WindowTitleChanged(wid, title));
                    }
                    Err(err) => debug!(
                        ?wid,
                        ?err,
                        "Failed to read title for WindowTitleChanged notification"
                    ),
                }
            }
        }
    }
}

impl State {
    fn flush_focus_frames(
        &mut self,
        frames: &mut HashMap<WindowId, PendingFrame>,
        eui: &mut BatchEui,
        authority: &FocusAuthority,
        windows: &[WindowId],
    ) {
        for &window in windows {
            if !authority.is_current() {
                break;
            }
            if let Some(frame) = frames.remove(&window)
                && let Err(error) = self.apply_interactive_frame(window, frame, eui)
            {
                warn!(?window, ?error, "Failed to apply frame before focus");
            }
        }
    }

    fn focus_window(
        &mut self,
        wid: WindowId,
        authority: &FocusAuthority,
        mode: FocusMode,
    ) -> FocusExecution {
        let result = (|| {
            if !authority.is_current() {
                return Ok(FocusExecution::Cancelled);
            }
            let window = self.window(wid)?;
            if matches!(mode, FocusMode::AlreadyFocused) {
                return Ok(FocusExecution::AlreadyFocused);
            }
            let server =
                window.window_server_id.or_else(|| WindowServerId::try_from(&window.elem).ok());
            if !authority.try_issue() {
                return Ok(FocusExecution::Cancelled);
            }
            // Select AXMain before make-key so activation doesn't restore another
            // window on a different display.
            if let Err(error) = window.elem.set_bool_attribute("AXMain", true) {
                debug!(?wid, ?error, "Failed to select AX main window");
            }
            if !authority.is_current() {
                return Ok(FocusExecution::Cancelled);
            }
            let made_key = server.is_some_and(|server| {
                trace!(?wid, age = ?authority.focus_age(), "Invoking native make-key");
                let start = Instant::now();
                let result = window_server::make_key_window_while(self.pid, server, || {
                    authority.is_current()
                });
                trace!(?wid, elapsed = ?start.elapsed(), ?result, "Focus make-key returned");
                result.is_ok()
            });
            if !authority.is_current() {
                return Ok(FocusExecution::Cancelled);
            }
            if made_key && matches!(mode, FocusMode::NativeFirst) {
                // Activation can already bring the destination to the front.
                // The reactor will request an AX raise if verification disagrees.
                return Ok(FocusExecution::NativeOnly);
            }
            if let Err(error) = window.elem.raise() {
                if !made_key || matches!(error, AxError::Ax(AXError::InvalidUIElement)) {
                    return Err(error);
                }
                debug!(?wid, ?error, "AXRaise failed after make-key");
            }
            if server.is_none() {
                // AX fallback is limited to windows without a native identity.
                let observed = self
                    .app
                    .frontmost()
                    .unwrap_or(false)
                    .then(|| self.on_main_window_changed(Some(wid), true))
                    .flatten();
                Ok(FocusExecution::AxFallback(observed))
            } else {
                Ok(FocusExecution::Issued)
            }
        })();
        match result {
            Ok(result) => result,
            Err(error) => {
                debug!(?wid, ?error, "Focus mutation failed");
                match error {
                    AxError::NotFound | AxError::Ax(AXError::InvalidUIElement) => {
                        FocusExecution::Missing
                    }
                    _ => FocusExecution::Failed,
                }
            }
        }
    }

    fn on_main_window_changed(
        &mut self,
        quiet_if: Option<WindowId>,
        allow_register: bool,
    ) -> Option<WindowId> {
        let elem = match trace("main_window", &self.app, || self.app.main_window()) {
            Ok(elem) => elem,
            Err(e) => {
                if self.windows.is_empty() {
                    trace!("Failed to read main window (no windows): {e:?}");
                } else {
                    warn!("Failed to read main window: {e:?}");
                }
                return None;
            }
        };

        let wid = match self.id(&elem).ok() {
            Some(wid) => wid,
            None => {
                if !allow_register {
                    info!(?self.pid, "Got MainWindowChanged on unknown window; clearing main window");
                    if self.main_window.take().is_some() {
                        self.send_event(Event::ApplicationMainWindowChanged(
                            self.pid,
                            None,
                            Quiet::No,
                        ));
                    }
                    return None;
                }
                let (info, wid, window_server_info) = match self.register_window(elem, None) {
                    RegisterWindow::Registered(info, wid, window_server_info) => {
                        (info, wid, window_server_info)
                    }
                    RegisterWindow::Retry => {
                        self.discovery_retry.arm(Instant::now());
                        debug!(?self.pid, "Got MainWindowChanged on unready window; will retry");
                        return None;
                    }
                    RegisterWindow::Ignored => {
                        debug!(?self.pid, "Got MainWindowChanged on unknown window");
                        return None;
                    }
                };
                let window_server_info =
                    window_server_info.or_else(|| info.sys_id.and_then(window_server::get_window));
                self.send_event(Event::WindowCreated(
                    wid,
                    info,
                    window_server_info,
                    Some(event::get_mouse_state()),
                ));
                wid
            }
        };

        if self.main_window == Some(wid) {
            return Some(wid);
        }
        self.main_window = Some(wid);
        let quiet = match quiet_if {
            Some(id) if id == wid => Quiet::Yes,
            _ => Quiet::No,
        };
        self.send_event(Event::ApplicationMainWindowChanged(self.pid, Some(wid), quiet));
        Some(wid)
    }

    fn on_ax_activation_changed(&mut self) -> Result<(), AxError> {
        let is_frontmost = trace("is_frontmost", &self.app, || self.app.frontmost())?;
        let old_frontmost = std::mem::replace(&mut self.is_frontmost, is_frontmost);
        if !is_frontmost && old_frontmost {
            self.send_event(Event::ApplicationDeactivated(self.pid));
        } else if is_frontmost && !old_frontmost && !self.is_hidden {
            self.on_main_window_changed(None, true);
        }
        Ok(())
    }

    fn on_global_activation(&mut self) {
        // Carbon owns the activation edge. Resolve it after AX unhide.
        self.is_frontmost = true;
        self.activate_on_show = self.is_hidden;
        if !self.is_hidden {
            self.finish_activation();
        }
    }

    fn finish_activation(&mut self) {
        if self.on_main_window_changed(None, true).is_none() && self.main_window.take().is_some() {
            self.send_event(Event::ApplicationMainWindowChanged(self.pid, None, Quiet::No));
        }
        self.send_event(Event::ApplicationActivated(self.pid, Quiet::No));
    }

    fn on_application_hidden(&mut self) {
        if self.is_hidden {
            return;
        }

        self.is_hidden = true;
        for &wid in self.windows.keys() {
            self.send_event(Event::WindowMinimized(wid));
        }
    }

    fn on_application_shown(&mut self) {
        if !std::mem::take(&mut self.is_hidden) {
            return;
        }
        let mut refresh_inventory = false;
        for (&wid, window) in &self.windows {
            match trace("minimized", &window.elem, || window.elem.minimized()) {
                Ok(false) => self.send_event(Event::WindowDeminiaturized(wid)),
                Ok(true) => {}
                Err(err) => {
                    debug!(?wid, ?err, "Failed to read minimized state after app shown");
                    refresh_inventory = true;
                }
            }
        }
        if refresh_inventory {
            self.send_event(Event::WindowInventoryRefreshRequested(self.pid));
        }
        if std::mem::take(&mut self.activate_on_show) {
            self.finish_activation();
        }
    }

    #[must_use]
    fn register_window(
        &mut self,
        elem: AXUIElement,
        server_info_hint: Option<WindowServerInfo>,
    ) -> RegisterWindow {
        self.register_window_with_identity(
            elem,
            server_info_hint,
            &mut NativeWindowIdentity::default(),
        )
    }

    fn register_window_with_identity(
        &mut self,
        elem: AXUIElement,
        server_info_hint: Option<WindowServerInfo>,
        identity: &mut NativeWindowIdentity,
    ) -> RegisterWindow {
        // Resolve the WindowServer id before building the WindowInfo so that
        // every id-derived field (sys_id, is_root, min/max size, bundle path)
        // is computed from the same identity that keys the window.
        //
        // An AX window that does not resolve to a WindowServer window cannot be
        // tracked through any of the WindowServer paths (space membership,
        // WindowServerDestroyed, transactions) and would bypass every
        // layer/level filter that keys on the id. System HUDs such as Control
        // Center's volume bezel report AXWindowCreated with window number 0
        // before (or without) a backing CG window; newly-created Chromium/AppKit
        // windows can also race ahead of CG assignment and recover on retry.
        let Some(window_server_id) = server_info_hint
            .map(|hint| hint.id)
            .filter(|id| id.as_nonzero().is_some())
            .or_else(|| identity.resolve(|| WindowServerId::try_from(&elem).ok()))
        else {
            debug!(pid = ?self.pid, ?elem, "Ignoring AX window without a WindowServer id");
            return RegisterWindow::Retry;
        };
        let Some(idx) = window_server_id.as_nonzero() else {
            return RegisterWindow::Retry;
        };

        let wid = WindowId { pid: self.pid, idx };
        if self.windows.contains_key(&wid) {
            trace!(?wid, "Window already registered; skipping duplicate");
            return RegisterWindow::Ignored;
        }

        let Ok(AxWindowObservation {
            mut info,
            server_info,
            parent_id,
        }) = WindowInfo::from_ax_element_with_identity(&elem, server_info_hint, identity)
        else {
            return RegisterWindow::Retry;
        };

        if self.should_ignore_window_info(&elem, &info) {
            return RegisterWindow::Ignored;
        }

        if !Self::has_visible_cg_peer(info.sys_id, server_info) && !info.is_minimized {
            trace!(pid = ?self.pid, sys_id = ?info.sys_id, "Ignoring AX window without a visible CG window");
            return RegisterWindow::Retry;
        }

        self.normalize_window_info(&elem, &mut info, parent_id);
        self.insert_window(wid, elem, &info);
        RegisterWindow::Registered(info, wid, server_info)
    }

    fn insert_window(&mut self, wid: WindowId, elem: AXUIElement, info: &WindowInfo) {
        // Some applications expose real WindowServer-backed windows through a
        // non-AXWindow element (for example Emacs reports AXTextField). Keep
        // those elements registered even when per-window AX notifications are
        // unavailable; app-level discovery remains the lifecycle fallback.
        let notifications_registered = self.register_window_notifications(&elem, wid);

        let old = self.windows.insert(wid, AppWindowState {
            elem: elem.clone(),
            notifications_registered,
            last_seen_txid: TransactionId::default(),
            window_server_id: Some(wid.into()),
            title: info.title.clone(),
            is_animating: false,
            observers_suppressed: false,
            animation_ended_at: None,
            animation_eui_held: false,
            animation_authority: Default::default(),
            last_animation_frame: None,
            last_known_frame: info.frame,
            frame_source: FrameSource::Ordinary,
        });
        debug_assert!(old.is_none(), "Duplicate window id {wid:?}");
        self.elem_to_wid.insert(elem, wid);
        self.enhanced_ui.invalidate_support_cache();
    }

    fn register_window_notifications(&self, elem: &AXUIElement, wid: WindowId) -> bool {
        let mut registered_all = true;
        for &kind in WINDOW_NOTIFICATIONS {
            let notif = kind.name();
            let res = self.observer.add_notification_with_data(
                elem,
                notif,
                encode_notification_data(kind, Some(wid)),
            );
            if let Err(err) = res {
                let is_already_registered = matches!(
                    err,
                    AxError::Ax(code) if code == AXError::NotificationAlreadyRegistered
                );
                if !is_already_registered {
                    trace!("Watching failed with error {err:?} on window {elem:#?}");
                    registered_all = false;
                }
            }
        }
        registered_all
    }

    fn rebind_window_element(&mut self, wid: WindowId, elem: AXUIElement, info: &WindowInfo) {
        let Some((old_elem, was_observers_suppressed, old_notifications_registered)) =
            self.windows.get(&wid).map(|window| {
                (
                    window.elem.clone(),
                    window.observers_suppressed,
                    window.notifications_registered,
                )
            })
        else {
            return;
        };
        if old_elem == elem {
            self.windows.get_mut(&wid).unwrap().last_known_frame = info.frame;
            return;
        }

        // Retire notifications for the superseded element before observing its replacement.
        self.retire_window_notifications(&old_elem);
        let notifications_registered = self.register_window_notifications(&elem, wid);
        if !notifications_registered && old_notifications_registered {
            // Keep the last usable binding and restore its notifications when the
            // replacement cannot yet be observed. A later AXWindows refresh retries.
            self.retire_window_notifications(&elem);
            let _ = self.register_window_notifications(&old_elem, wid);
            return;
        }
        if was_observers_suppressed {
            self.stop_notifications_for_animation(&elem);
        }

        self.elem_to_wid.remove(&old_elem);
        self.elem_to_wid.insert(elem.clone(), wid);
        if let Some(window) = self.windows.get_mut(&wid) {
            window.elem = elem;
            window.last_known_frame = info.frame;
            window.notifications_registered = notifications_registered;
            window.window_server_id = info.sys_id.or(window.window_server_id);
            window.title = info.title.clone();
        }
        debug!(?wid, "Rebound window to refreshed AX element");
    }

    fn retire_window_notifications(&self, elem: &AXUIElement) {
        for &kind in WINDOW_NOTIFICATIONS {
            let notif = kind.name();
            if let Err(err) = self.observer.retire_notification(elem, notif) {
                trace!(
                    ?elem,
                    notif,
                    ?err,
                    "Could not unregister retired AX notification"
                );
            }
        }
    }

    fn visible_window_server_info_map(
        &self,
        window_elements: &mut [(AXUIElement, NativeWindowIdentity)],
    ) -> HashMap<WindowServerId, WindowServerInfo> {
        let wsids: Vec<WindowServerId> = window_elements
            .iter_mut()
            .filter_map(|(elem, identity)| {
                identity.resolve(|| WindowServerId::try_from(&*elem).ok())
            })
            .collect();
        collect_visible_window_server_info(
            window_server::get_windows(&wsids),
            window_server::window_ordered_in,
            |wsid| {
                trace!(
                    pid = ?self.pid,
                    ?wsid,
                    "Ignoring AX window whose WindowServer peer is explicitly ordered out"
                );
            },
        )
    }

    #[inline]
    fn has_visible_cg_peer(wsid: Option<WindowServerId>, hint: Option<WindowServerInfo>) -> bool {
        wsid.is_none() || hint.is_some()
    }

    fn should_ignore_window_info(&self, elem: &AXUIElement, info: &WindowInfo) -> bool {
        let bundle_is_widget = info.bundle_id.as_deref().is_some_and(|id| {
            id.split('.').skip(1).any(|part| part.eq_ignore_ascii_case("widget"))
        });
        let path_is_extension = info.path.as_ref().and_then(|p| p.to_str()).is_some_and(|path| {
            path.split('/').any(|part| {
                part.rsplit_once('.').is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("appex"))
            })
        });

        if bundle_is_widget || path_is_extension {
            trace!(bundle_id = ?info.bundle_id, path = ?info.path, "Ignoring widget/app-extension window");
            return true;
        }

        if is_transient_menu_role(info.ax_role.as_deref()) || is_menu_backing_window(elem, info) {
            trace!(
                role = ?info.ax_role,
                subrole = ?info.ax_subrole,
                "Ignoring non-standard AX window"
            );
            return true;
        }

        false
    }

    fn normalize_window_info(
        &self,
        elem: &AXUIElement,
        info: &mut WindowInfo,
        parent_id: Option<WindowServerId>,
    ) {
        info.is_minimized |= self.is_hidden;
        // TODO: improve this heuristic using ideas from AeroSpace(maybe implement a similar testing architecture based on ax dumps)
        if (self.bundle_id.as_deref() == Some("com.googlecode.iterm2")
            || self.bundle_id.as_deref() == Some("com.apple.TextInputUI.xpc.CursorUIViewService"))
            && elem.attribute("AXTitleUIElement").is_err()
        {
            info.is_standard = false;
        }

        if let Some(wsid) = info.sys_id
            && self.bundle_id.as_deref() == Some("com.google.Chrome")
            && !info.is_standard
            && !info.is_resizable
        {
            trace!(
                ?wsid,
                title = %info.title,
                role = ?info.ax_role,
                subrole = ?info.ax_subrole,
                "Ignoring Chrome non-standard non-resizable window by marking it non-root"
            );
            info.is_root = false;
        } else if !info.is_standard
            && let Some(parent_id) = parent_id
        {
            // Java/Swing and similar toolkits may report a hidden container
            // as the parent. Such a container does not disqualify the child.
            info.is_root = !window_server::get_window(parent_id).is_some_and(|parent| {
                parent.frame.size.width > 1.0 && parent.frame.size.height > 1.0
            });
        }
    }

    fn handle_ax_error(&mut self, wid: WindowId, err: &AXError) -> bool {
        if matches!(*err, AXError::InvalidUIElement) {
            if self.remove_window(wid).is_some() {
                self.send_event(Event::WindowInvalidated(
                    wid,
                    crate::actor::reactor::WindowInvalidationSource::InvalidUiElement,
                ));
                self.on_main_window_changed(Some(wid), false);
            }
            return true;
        }

        false
    }

    fn handle_frame_result<T>(
        &mut self,
        wid: WindowId,
        txid: TransactionId,
        result: Result<T, AxError>,
    ) -> Result<Option<T>, AxError> {
        if result.is_err() {
            self.send_event(Event::WindowFrameWriteFailed(wid, txid));
        }
        self.handle_ax_result(wid, result)
    }

    fn handle_ax_result<T>(
        &mut self,
        wid: WindowId,
        result: Result<T, AxError>,
    ) -> Result<Option<T>, AxError> {
        match result {
            Ok(value) => Ok(Some(value)),
            Err(AxError::Ax(code)) if code == AXError::CannotComplete => {
                trace!(
                    ?wid,
                    "AX request returned CannotComplete; leaving window registered"
                );
                Ok(None)
            }
            Err(AxError::Ax(code)) => {
                if self.handle_ax_error(wid, &code) {
                    Ok(None)
                } else {
                    Err(AxError::Ax(code))
                }
            }
            Err(AxError::NotFound) => Ok(None),
        }
    }

    fn remove_stale_windows(&mut self) {
        let mut to_remove = Vec::new();
        for (&wid, window) in self.windows.iter() {
            // `kAXWindowsAttribute` is space-filtered and cannot be used to decide
            // whether a tracked window still exists globally. Only drop state when
            // the element itself has become invalid.
            match window.elem.role() {
                Err(AxError::Ax(AXError::InvalidUIElement)) => to_remove.push(wid),
                // The app is not answering; every remaining check would wait out
                // the same timeout. A later main-window change checks again.
                Err(AxError::Ax(AXError::CannotComplete)) => break,
                _ => {}
            }
        }

        for wid in to_remove {
            self.remove_tracked_window(wid, "Removed stale window (invalid AX element)");
        }
    }

    fn remove_tracked_window(&mut self, wid: WindowId, reason: &'static str) {
        if self.remove_window(wid).is_some() {
            debug!(?wid, reason);
            self.send_event(Event::WindowInvalidated(
                wid,
                crate::actor::reactor::WindowInvalidationSource::StaleAxElement,
            ));
        }
    }

    fn send_event(&self, event: Event) { self.events_tx.send(event); }

    fn window(&self, wid: WindowId) -> Result<&AppWindowState, AxError> {
        assert_eq!(wid.pid, self.pid);
        self.windows.get(&wid).ok_or(AxError::NotFound)
    }

    fn window_mut(&mut self, wid: WindowId) -> Result<&mut AppWindowState, AxError> {
        assert_eq!(wid.pid, self.pid);
        self.windows.get_mut(&wid).ok_or(AxError::NotFound)
    }

    fn id(&self, elem: &AXUIElement) -> Result<WindowId, AxError> {
        self.id_with_identity(elem, &mut NativeWindowIdentity::default())
    }

    fn id_with_identity(
        &self,
        elem: &AXUIElement,
        identity: &mut NativeWindowIdentity,
    ) -> Result<WindowId, AxError> {
        if let Some(id) = identity.resolve(|| WindowServerId::try_from(elem).ok()) {
            if let Some(idx) = id.as_nonzero() {
                let wid = WindowId { pid: self.pid, idx };
                if self.windows.contains_key(&wid) {
                    return Ok(wid);
                }
            }
        }
        if let Some(&wid) = self.elem_to_wid.get(elem) {
            return Ok(wid);
        }
        Err(AxError::NotFound)
    }

    fn wid_for_notification(
        &self,
        elem: &AXUIElement,
        hinted_wid: Option<WindowId>,
    ) -> Result<WindowId, AxError> {
        hinted_wid
            .filter(|wid| wid.pid == self.pid)
            .or_else(|| self.id(elem).ok())
            .ok_or(AxError::NotFound)
    }

    fn is_current_window_element(&self, wid: WindowId, elem: &AXUIElement) -> bool {
        self.windows.get(&wid).is_some_and(|window| window.elem == *elem)
    }

    fn stop_notifications_for_animation(&self, elem: &AXUIElement) {
        for &kind in WINDOW_ANIMATION_NOTIFICATIONS {
            let res = self.observer.remove_notification(elem, kind.name());
            if let Err(err) = res {
                debug!(
                    notif = kind.name(),
                    ?elem,
                    "Removing notification failed with error {err}"
                );
            }
        }
    }

    fn restart_notifications_after_animation(&self, elem: &AXUIElement) {
        let hinted_wid = self.id(elem).ok();
        for &kind in WINDOW_ANIMATION_NOTIFICATIONS {
            let res = self.observer.add_notification_with_data(
                elem,
                kind.name(),
                encode_notification_data(kind, hinted_wid),
            );
            if let Err(err) = res {
                debug!(
                    notif = kind.name(),
                    ?elem,
                    "Adding notification failed with error {err}"
                );
            }
        }
    }

    fn remove_window(&mut self, wid: WindowId) -> Option<AppWindowState> {
        let window = self.windows.remove(&wid)?;
        self.animating_windows.borrow_mut().remove(&wid);
        self.elem_to_wid.remove(&window.elem);
        self.retire_window_notifications(&window.elem);
        if window.animation_eui_held {
            self.enhanced_ui.release_deferred();
        }
        Some(window)
    }
}

/// An ID-targeted WindowServer query can return a retained record even after the user closes an
/// Electron window and WindowServer orders it out. Treat only an explicit negative ordering result
/// as authoritative: a failed private query remains inconclusive during display/lifecycle churn.
fn window_server_peer_is_visible(ordered_in: Option<bool>) -> bool {
    !matches!(ordered_in, Some(false))
}

fn collect_visible_window_server_info(
    infos: Vec<WindowServerInfo>,
    mut ordered_in: impl FnMut(WindowServerId) -> Option<bool>,
    mut on_ordered_out: impl FnMut(WindowServerId),
) -> HashMap<WindowServerId, WindowServerInfo> {
    let mut info_by_id = HashMap::with_capacity_and_hasher(infos.len(), Default::default());
    for info in infos {
        if window_server_peer_is_visible(ordered_in(info.id)) {
            info_by_id.insert(info.id, info);
        } else {
            on_ordered_out(info.id);
        }
    }
    info_by_id
}

/// Choose a root/standard AX description before rebinding a shared native window identity.
/// Keep enumeration order between distinct windows, and the first handle for equivalent aliases.
fn select_inventory_observations<T>(observations: Vec<(WindowInfo, T)>) -> Vec<(WindowInfo, T)> {
    let mut selected: Vec<(WindowInfo, T)> = Vec::with_capacity(observations.len());
    let mut by_server: HashMap<WindowServerId, usize> = HashMap::default();
    for observation in observations {
        if let Some(server) = observation.0.sys_id {
            if let Some(&index) = by_server.get(&server) {
                // AXWindows can expose a transient alias before its standard root window.
                // Select the canonical description before rebinding the actor's AX handle.
                let current = &selected[index].0;
                let incoming = &observation.0;
                if (incoming.is_root, incoming.is_standard) > (current.is_root, current.is_standard)
                {
                    selected[index] = observation;
                }
                continue;
            }
            by_server.insert(server, selected.len());
        }
        selected.push(observation);
    }
    selected
}

impl Drop for State {
    fn drop(&mut self) { self.enhanced_ui.restore_if_needed(&self.app); }
}

pub(crate) async fn run_app(
    pid: pid_t,
    info: AppInfo,
    events_tx: reactor::Sender,
    tx_store: Option<WindowTxStore>,
    mut handle: AppThreadHandle,
    requests_rx: actor::Receiver<Request>,
) {
    let app = AXUIElement::application(pid);
    let Some(running_app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
    else {
        info!(?pid, "Making NSRunningApplication failed; exiting app thread");
        return;
    };

    let bundle_id = running_app.bundleIdentifier();

    let Ok(process_info) = ProcessInfo::for_pid(pid) else {
        info!(?pid, ?bundle_id, "Could not get ProcessInfo; exiting app thread");
        return;
    };
    if process_info.is_xpc {
        // XPC processes are not supposed to have windows so at best they are
        // extra work and noise. Worse, Apple's QuickLookUIService reports
        // having standard windows (these seem to be for Finder previews), but
        // they are non-standard and unmanageable.
        debug!(?pid, ?bundle_id, "Filtering out XPC process");
        return;
    }

    let Ok(observer) = Observer::new(pid) else {
        info!(?pid, ?bundle_id, "Making observer failed; exiting app thread");
        return;
    };
    let (notifications_tx, notifications_rx) = actor::channel();
    let animating_windows = Rc::new(RefCell::new(HashSet::default()));
    let observer_animating = Rc::clone(&animating_windows);
    let Some(observer) = observer.install(move |elem, data| {
        if let Some((notif, wid)) = decode_notification_data(pid, data) {
            if matches!(
                notif,
                AxNotificationKind::WindowMoved | AxNotificationKind::WindowResized
            ) && wid.is_some_and(|w| observer_animating.borrow().contains(&w))
            {
                return;
            }
            _ = notifications_tx.send((elem, notif, wid, Instant::now()));
        }
    }) else {
        warn!(pid, "No current run loop for accessibility observer");
        return;
    };

    let mut info = info;
    if info.bundle_id.is_none() {
        info.bundle_id = bundle_id.as_deref().map(ToString::to_string);
    }
    if info.localized_name.is_none() {
        info.localized_name = running_app.localizedName().as_deref().map(ToString::to_string);
    }

    let state = State {
        pid,
        running_app,
        bundle_id: info.bundle_id.clone(),
        app: app.clone(),
        observer,
        events_tx,
        windows: HashMap::default(),
        elem_to_wid: HashMap::default(),
        main_window: None,
        activate_on_show: false,
        is_hidden: false,
        is_frontmost: false,
        enhanced_ui: EnhancedUi::default(),
        discovery_retry: DiscoveryRetry::default(),
        width_retries: VecDeque::new(),
        tx_store,
        animating_windows,
    };

    if info.bundle_id.as_deref() == Some("com.apple.finder") {
        handle.finder_psn = Some(process_info.psn);
    }
    state.run(info, handle, requests_rx, notifications_rx).await;
}

fn trace<T>(
    desc: &str,
    elem: &AXUIElement,
    f: impl FnOnce() -> Result<T, AxError>,
) -> Result<T, AxError> {
    let start = Instant::now();
    let out = f();
    let end = Instant::now();
    // FIXME: ?elem here can change system behavior because it sends requests
    // to the app.
    trace!(time = ?(end - start), /*?elem,*/ "{desc:12}");
    if let Err(err) = &out {
        match err {
            AxError::Ax(ax_err)
                if matches!(
                    *ax_err,
                    AXError::CannotComplete | AXError::InvalidUIElement | AXError::Failure
                ) =>
            {
                debug!("{desc} failed with {err} - app may have quit or become unresponsive");
            }
            _ => {
                // AXParent is another round trip to the app, so it is only
                // requested when this event is actually logged.
                debug!(
                    "{desc} failed with {err} for element {elem:#?} with parent {:#?}",
                    elem.parent().ok().flatten()
                );
            }
        }
    }
    out
}

#[cfg(test)]
mod frame_tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    /// Records AX calls against a window that may clamp, reject, or not answer.
    #[derive(Default)]
    struct FakeWindow {
        frame: Cell<CGRect>,
        server_frame: Option<CGRect>,
        min_size: CGSize,
        size_step: f64,
        snap_height: bool,
        placements: RefCell<Vec<CGRect>>,
        // Like WindowServer, keeps the bottom edge on this display by moving
        // the window up, but never above the display's top.
        display: Option<CGRect>,
        rejects_position: bool,
        unresponsive: bool,
        calls: RefCell<Vec<&'static str>>,
    }

    impl FrameTarget for FakeWindow {
        fn cgs_frame(&self) -> Option<CGRect> { self.server_frame }

        fn frame(&self) -> Result<CGRect, AxError> {
            self.calls.borrow_mut().push("frame");
            if self.unresponsive {
                return Err(AxError::Ax(AXError::CannotComplete));
            }
            Ok(self.frame.get())
        }

        fn set_position(&self, origin: CGPoint) -> Result<(), AxError> {
            self.calls.borrow_mut().push("position");
            if self.unresponsive {
                return Err(AxError::Ax(AXError::CannotComplete));
            }
            if self.rejects_position {
                return Err(AxError::Ax(AXError::Failure));
            }
            self.place(CGRect::new(origin, self.frame.get().size));
            Ok(())
        }

        fn set_size(&self, size: CGSize) -> Result<(), AxError> {
            self.calls.borrow_mut().push("size");
            if self.unresponsive {
                return Err(AxError::Ax(AXError::CannotComplete));
            }
            let size = CGSize::new(
                if self.size_step > 0.0 {
                    (size.width / self.size_step).floor() * self.size_step
                } else {
                    size.width
                }
                .max(self.min_size.width),
                if self.snap_height && (self.frame.get().size.height - size.height).abs() <= 8.0 {
                    self.frame.get().size.height
                } else {
                    size.height.max(self.min_size.height)
                },
            );
            self.place(CGRect::new(self.frame.get().origin, size));
            Ok(())
        }
    }

    impl FakeWindow {
        fn place(&self, mut frame: CGRect) {
            if let Some(display) = self.display {
                let bottom = display.origin.y + display.size.height;
                if frame.origin.y + frame.size.height > bottom {
                    frame.origin.y = (bottom - frame.size.height).max(display.origin.y);
                }
            }
            self.placements.borrow_mut().push(frame);
            self.frame.set(frame);
        }
    }

    fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
    }

    fn reconcile(window: &FakeWindow, target: CGRect) -> Result<CGRect, AxError> {
        reconcile_frame(window, window.frame.get(), target, FrameMode::Full, || {})
    }

    #[test]
    fn scrolling_restores_vertical_gaps_only_when_the_app_keeps_full_height() {
        let screen = rect(0., 31., 3440., 1409.);
        let authority =
            FrameAuthority(None, Some(ScrollingDisplayBounds::for_screen(screen, [])), None);
        for gap in [2., 4.] {
            let tile = rect(1149., 31. + gap, 1142., 1409. - 2. * gap);
            for snap_height in [false, true] {
                let window = FakeWindow {
                    frame: Cell::new(screen),
                    display: Some(screen),
                    snap_height,
                    ..Default::default()
                };
                let target = AuthorizedFrameTarget {
                    target: &window,
                    authority: &authority,
                    wsid: None,
                };
                let actual =
                    reconcile_frame(&target, screen, tile, FrameMode::Full, || {}).unwrap();
                assert_eq!(actual, tile);
                let writes = window.calls.borrow().iter().filter(|&&c| c == "size").count();
                assert_eq!(writes, if snap_height { 3 } else { 1 });
            }
        }
    }

    #[test]
    fn only_a_partial_grow_across_displays_can_schedule_a_width_retry() {
        let wide = rect(0., 31., 3440., 1409.);
        let small = rect(847., 1480., 1800., 1129.);
        let bounds = Some(ScrollingDisplayBounds::for_screen(wide, [small]));
        for gap in [0., 4.] {
            let target = rect(gap, 31. + gap, 3440. - gap * 2., 1409. - gap * 2.);
            let mut clipped = target;
            clipped.size.width = 2647. - gap;
            assert!(clipped_transfer(bounds, small, target, clipped));
            assert!(!clipped_transfer(bounds, small, target, target));
            assert!(!clipped_transfer(bounds, clipped, target, clipped));
            assert!(!clipped_transfer(
                bounds,
                rect(4., 35., 1142., 1401.),
                target,
                clipped
            ));
            assert!(!clipped_transfer(None, small, target, clipped));
            assert!(!clipped_transfer(bounds, wide, small, clipped));
        }
    }

    #[test]
    fn scrolling_resize_does_not_teleport_visible_window_to_screen_edge() {
        let screen = rect(0., 0., 1440., 900.);
        let single =
            FrameAuthority(None, Some(ScrollingDisplayBounds::for_screen(screen, [])), None);
        let dual = FrameAuthority(
            None,
            Some(ScrollingDisplayBounds::for_screen(screen, [rect(
                1440., 0., 1440., 900.,
            )])),
            None,
        );
        for (authority, from, to, check_right) in [
            (
                &single,
                rect(700., 0., 900., 800.),
                rect(700., 0., 800., 800.),
                false,
            ),
            (
                &single,
                rect(-100., 0., 900., 800.),
                rect(0., 0., 950., 800.),
                false,
            ),
            (
                &dual,
                rect(700., 0., 740., 800.),
                rect(640., 0., 800., 800.),
                true,
            ),
        ] {
            let window = FakeWindow {
                frame: Cell::new(from),
                ..Default::default()
            };
            let target = AuthorizedFrameTarget {
                target: &window,
                authority,
                wsid: None,
            };
            assert_eq!(
                reconcile_frame(&target, from, to, FrameMode::Full, || {}).unwrap(),
                to
            );
            assert!(
                window.placements.borrow().iter().all(|f| {
                    f.origin.x == to.origin.x && (!check_right || f.max().x <= screen.max().x)
                }),
                "unexpected intermediate jump: {:?}",
                window.placements.borrow()
            );
        }
    }

    #[test]
    fn stepped_sizes_keep_display_intersection_without_animation_reads() {
        let screen = rect(623., 1726., 1728., 1000.);
        for x in [screen.origin.x - 996., screen.max().x - 1.] {
            let window = FakeWindow {
                frame: Cell::new(rect(700., 1726., 1000., 800.)),
                size_step: 10.,
                ..Default::default()
            };
            let authority =
                FrameAuthority(None, Some(ScrollingDisplayBounds::for_screen(screen, [])), None);
            let target = AuthorizedFrameTarget {
                target: &window,
                authority: &authority,
                wsid: None,
            };
            let requested = rect(x, 1726., 997., 800.);
            let mut accepted =
                reconcile_frame(&target, window.frame.get(), requested, FrameMode::Full, || {})
                    .unwrap();
            assert_eq!(accepted, window.frame.get());
            assert_eq!(accepted.size.width, 990.);
            window.calls.borrow_mut().clear();
            for x in [-10000., 623.5, 10000.] {
                write_interactive_frame(
                    &target,
                    &mut accepted,
                    rect(x, 1726., 1103., 800.),
                    true,
                    FrameSource::Viewport,
                );
            }
            assert!(window.calls.borrow().iter().all(|call| *call == "position"));
            for frame in window.placements.borrow().iter() {
                assert!(
                    frame.max().x > screen.origin.x && frame.origin.x < screen.max().x,
                    "lost display: {frame:?}"
                );
            }
        }
    }

    #[test]
    fn topology_revocation_fences_queued_and_drained_frames_until_a_fresh_producer() {
        let (events, mut invalidations) = actor::channel();
        let (wm, _) = actor::channel();
        let (spaces, sender) = crate::actor::spaces::SpacesActor::new_for_tests(events, wm);
        let guard = spaces.topology_guard();
        let (mut handle, mut requests) = AppThreadHandle::channel();
        handle.set_topology_authority(&guard, 0);
        let old_presenter = handle.clone();
        let wid = WindowId::new(1, 1);
        let target = rect(10., 20., 300., 200.);
        handle
            .send(Request::set_window_frame(wid, target, Default::default(), false))
            .unwrap();
        handle.send_interactive_frame(wid, target, true, Default::default(), FrameSource::Viewport);
        let queued = requests.try_recv().unwrap().1;
        let Request::InteractiveFramesPending(queue) = requests.try_recv().unwrap().1 else {
            panic!("frame wake");
        };
        let mut drained = None;
        queue.drain_with(|_, _, _, _, _, _, authority| drained = Some(authority));
        // Invalidation is published before its reactor message is consumed.
        sender.send(crate::actor::spaces::Event::SystemWillSleep);
        let mut running = std::pin::pin!(spaces.run());
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(std::future::Future::poll(running.as_mut(), &mut context).is_pending());
        assert!(invalidations.try_recv().is_ok());
        assert!(queued.authorized().is_none(), "queued ordinary batch is stale");

        let window = FakeWindow::default();
        let authority = drained.unwrap();
        let fenced = AuthorizedFrameTarget {
            target: &window,
            authority: &authority,
            wsid: None,
        };
        write_interactive_frame(
            &fenced,
            &mut CGRect::default(),
            target,
            true,
            FrameSource::Viewport,
        );
        reconcile_frame(&fenced, CGRect::default(), target, FrameMode::Full, || {}).unwrap();
        assert!(
            window.calls.borrow().iter().all(|call| *call == "frame"),
            "drained frames and terminal repair must not write after revocation"
        );
        assert_eq!(window.frame.get(), CGRect::default());

        handle.set_topology_authority(&guard, guard.invalidated_revision());
        for (producer, expected) in [(&old_presenter, false), (&handle, true)] {
            producer
                .send(Request::set_window_frame(wid, target, Default::default(), false))
                .unwrap();
            assert_eq!(requests.try_recv().unwrap().1.authorized().is_some(), expected);
            producer.send_interactive_frame(
                wid,
                target,
                true,
                Default::default(),
                FrameSource::Drag,
            );
            if !expected {
                assert!(
                    requests.try_recv().is_err(),
                    "stale producer must not replace newer pending frames"
                );
                continue;
            }
            let Request::InteractiveFramesPending(queue) = requests.try_recv().unwrap().1 else {
                panic!("frame wake");
            };
            // An obsolete producer cannot clear its replacement's pending frame.
            old_presenter.cancel_window_animation(wid);
            let cancel = requests.try_recv().unwrap().1;
            let (_, authority) = cancel.authorized().unwrap();
            assert!(
                !authority.is_current(),
                "cleanup must retain the old producer's authority"
            );
            let mut delivered = false;
            queue.drain_with(|_, _, _, _, _, _, _| delivered = true);
            assert_eq!(delivered, expected, "old presenters cannot mint fresh authority");
        }
    }

    /// Revokes the topology once the app has applied a position, as a session
    /// lock does when it lands between two setters of one write.
    struct RevokeAfterPosition<'a> {
        window: &'a FakeWindow,
        guard: &'a crate::actor::spaces::TopologyGuard,
    }

    impl FrameTarget for RevokeAfterPosition<'_> {
        fn frame(&self) -> Result<CGRect, AxError> { self.window.frame() }

        fn set_position(&self, origin: CGPoint) -> Result<(), AxError> {
            let result = self.window.set_position(origin);
            self.guard.invalidate_for_tests(1);
            result
        }

        fn set_size(&self, size: CGSize) -> Result<(), AxError> { self.window.set_size(size) }
    }

    fn current_authority(guard: &crate::actor::spaces::TopologyGuard) -> FrameAuthority {
        FrameAuthority(Some((guard.clone(), guard.invalidated_revision())), None, None)
    }

    #[test]
    fn revocation_between_setters_reports_the_partial_write_as_revoked() {
        let strip = rect(1400., 0., 40., 900.);
        let screen = rect(0., 0., 1440., 900.);
        let window = FakeWindow {
            frame: Cell::new(strip),
            ..Default::default()
        };
        let guard = crate::actor::spaces::TopologyGuard::default();
        let authority = current_authority(&guard);
        let revoking = RevokeAfterPosition { window: &window, guard: &guard };
        let fenced = AuthorizedFrameTarget {
            target: &revoking,
            authority: &authority,
            wsid: None,
        };
        let moved_only = rect(0., 0., 40., 900.);
        assert_eq!(
            reconcile_authorized_frame(&fenced, strip, screen, FrameMode::Full, || {}).unwrap(),
            AuthorizedWrite::Revoked(moved_only),
            "a grow that only moved must not be acknowledged as settled"
        );
        assert_eq!(*window.calls.borrow(), ["position", "frame"]);

        let authority = current_authority(&guard);
        let retry = AuthorizedFrameTarget {
            target: &window,
            authority: &authority,
            wsid: None,
        };
        assert_eq!(
            reconcile_authorized_frame(&retry, moved_only, screen, FrameMode::Full, || {}).unwrap(),
            AuthorizedWrite::Completed(screen)
        );
        assert_eq!(window.frame.get(), screen);
    }

    #[test]
    fn revocation_before_the_first_setter_reports_the_unwritten_frame_as_revoked() {
        let strip = rect(1400., 0., 40., 900.);
        let screen = rect(0., 0., 1440., 900.);
        let window = FakeWindow {
            frame: Cell::new(strip),
            ..Default::default()
        };
        let guard = crate::actor::spaces::TopologyGuard::default();
        let authority = current_authority(&guard);
        let fenced = AuthorizedFrameTarget {
            target: &window,
            authority: &authority,
            wsid: None,
        };
        assert_eq!(
            reconcile_authorized_frame(&fenced, strip, screen, FrameMode::Full, || {
                guard.invalidate_for_tests(1)
            })
            .unwrap(),
            AuthorizedWrite::Revoked(strip)
        );
        assert_eq!(*window.calls.borrow(), ["frame"]);

        let authority = current_authority(&guard);
        let retry = AuthorizedFrameTarget {
            target: &window,
            authority: &authority,
            wsid: None,
        };
        assert_eq!(
            reconcile_authorized_frame(&retry, strip, screen, FrameMode::Full, || {}).unwrap(),
            AuthorizedWrite::Completed(screen)
        );
        assert_eq!(window.frame.get(), screen);
    }

    #[test]
    fn current_authority_acknowledges_the_observed_frame() {
        let strip = rect(1400., 0., 40., 900.);
        let screen = rect(0., 0., 1440., 900.);
        let guard = crate::actor::spaces::TopologyGuard::default();
        let authority = current_authority(&guard);
        for size_step in [0., 7.] {
            let window = FakeWindow {
                frame: Cell::new(strip),
                size_step,
                ..Default::default()
            };
            let target = AuthorizedFrameTarget {
                target: &window,
                authority: &authority,
                wsid: None,
            };
            assert_eq!(
                reconcile_authorized_frame(&target, strip, screen, FrameMode::Full, || {}).unwrap(),
                AuthorizedWrite::Completed(window.frame.get())
            );
            assert_eq!(window.frame.get().origin, screen.origin);
            assert_eq!(*window.calls.borrow(), ["position", "size", "frame"]);
        }
    }

    fn is_revocation(event: &Event, wid: WindowId, txid: TransactionId) -> bool {
        matches!(event, Event::WindowFrameWriteRevoked(writes) if writes == &[(wid, txid)])
    }

    fn is_acknowledgement(event: &Event, wid: WindowId, txid: TransactionId) -> bool {
        matches!(
            event,
            Event::WindowFrameChanged(w, _, Some(t), Requested(true), None)
                if *w == wid && *t == txid
        )
    }

    #[test]
    fn requested_write_revoked_between_setters_reports_a_revocation() {
        let (wid, txid) = (WindowId::new(1, 1), TransactionId::new(7));
        let strip = rect(1400., 0., 40., 900.);
        let screen = rect(0., 0., 1440., 900.);
        let window = FakeWindow {
            frame: Cell::new(strip),
            ..Default::default()
        };
        let guard = crate::actor::spaces::TopologyGuard::default();
        let authority = current_authority(&guard);
        let revoking = RevokeAfterPosition { window: &window, guard: &guard };
        let fenced = AuthorizedFrameTarget {
            target: &revoking,
            authority: &authority,
            wsid: None,
        };
        let write =
            reconcile_authorized_frame(&fenced, strip, screen, FrameMode::Full, || {}).unwrap();
        let event = frame_write_event(wid, Some(txid), write);
        assert!(is_revocation(&event, wid, txid), "{event:?}");

        let authority = current_authority(&guard);
        let current = AuthorizedFrameTarget {
            target: &window,
            authority: &authority,
            wsid: None,
        };
        let write = reconcile_authorized_frame(
            &current,
            window.frame.get(),
            screen,
            FrameMode::Full,
            || {},
        )
        .unwrap();
        let event = frame_write_event(wid, Some(txid), write);
        assert!(is_acknowledgement(&event, wid, txid), "{event:?}");
    }

    #[test]
    fn animation_end_repair_revoked_mid_write_reports_a_revocation() {
        let (wid, txid) = (WindowId::new(1, 1), TransactionId::new(7));
        let clamped = rect(1400., 0., 40., 900.);
        let screen = rect(0., 0., 1440., 900.);
        let window = FakeWindow {
            frame: Cell::new(clamped),
            ..Default::default()
        };
        let guard = crate::actor::spaces::TopologyGuard::default();
        let revoking = RevokeAfterPosition { window: &window, guard: &guard };
        let write = repair_animation_end(
            &revoking,
            None,
            clamped,
            (screen, current_authority(&guard)),
            || {},
        )
        .unwrap();
        assert_eq!(write, AuthorizedWrite::Revoked(rect(0., 0., 40., 900.)));
        let event = frame_write_event(wid, Some(txid), write);
        assert!(is_revocation(&event, wid, txid), "{event:?}");
    }

    #[test]
    fn animation_end_under_a_stale_authority_reports_a_revocation_without_writing() {
        let (wid, txid) = (WindowId::new(1, 1), TransactionId::new(7));
        let clamped = rect(1400., 0., 40., 900.);
        let screen = rect(0., 0., 1440., 900.);
        let window = FakeWindow {
            frame: Cell::new(clamped),
            ..Default::default()
        };
        let guard = crate::actor::spaces::TopologyGuard::default();
        let stale = current_authority(&guard);
        guard.invalidate_for_tests(1);
        let write =
            repair_animation_end(&window, None, clamped, (screen, stale.clone()), || {}).unwrap();
        assert_eq!(write, AuthorizedWrite::Revoked(clamped));
        assert!(window.calls.borrow().is_empty());
        let event = frame_write_event(wid, Some(txid), write);
        assert!(is_revocation(&event, wid, txid), "{event:?}");

        // A frame that already reached its target needs no rewrite.
        let write = repair_animation_end(&window, None, screen, (screen, stale), || {}).unwrap();
        assert!(is_acknowledgement(
            &frame_write_event(wid, Some(txid), write),
            wid,
            txid
        ));

        let write = repair_animation_end(
            &window,
            None,
            clamped,
            (screen, current_authority(&guard)),
            || {},
        )
        .unwrap();
        assert_eq!(write, AuthorizedWrite::Completed(screen));
        assert!(is_acknowledgement(
            &frame_write_event(wid, Some(txid), write),
            wid,
            txid
        ));
    }

    #[test]
    fn minimum_size_is_reported_without_retrying() {
        let window = FakeWindow {
            min_size: CGSize::new(600.0, 500.0),
            frame: Cell::new(rect(0.0, 0.0, 800.0, 600.0)),
            ..Default::default()
        };
        let frame = reconcile(&window, rect(0.0, 0.0, 300.0, 200.0)).unwrap();
        assert_eq!(frame, rect(0.0, 0.0, 600.0, 500.0));
        assert_eq!(*window.calls.borrow(), ["size", "frame"]);
    }

    #[test]
    fn unresponsive_app_gets_every_setter_but_no_readback() {
        let window = FakeWindow {
            unresponsive: true,
            ..Default::default()
        };
        let result = reconcile(&window, rect(10.0, 20.0, 300.0, 200.0));
        assert!(matches!(result, Err(AxError::Ax(AXError::CannotComplete))));
        assert_eq!(*window.calls.borrow(), ["position", "size"]);
    }

    #[test]
    fn transition_steps_write_only_changed_attributes_in_expected_order() {
        let mut hint = rect(10., 30., 500., 800.);
        let window = FakeWindow {
            frame: Cell::new(hint),
            ..Default::default()
        };
        for (frame, resize, calls) in [
            (rect(10., 30., 744., 800.), true, &["size"][..]),
            (rect(30., 30., 744., 800.), true, &["position"]),
            (rect(30., 30., 744., 800.), true, &[]),
            (rect(30., 30., 744., 800.), false, &[]),
            // Ordinary shrinks stay size-first so they never overhang interior tiles or neighbor displays.
            (rect(130., 30., 644., 800.), true, &["size", "position"]),
            // Vertical shrink stays size-first to avoid bottom-edge clamping (#598).
            (rect(150., 50., 624., 780.), true, &["size", "position"]),
            // Leftward grow moves before resizing so AppKit does not clamp AXSize at the old origin.
            (rect(10., 30., 764., 800.), true, &["position", "size"]),
            (rect(20., 40., 800., 700.), true, &["size", "position"]),
        ] {
            write_interactive_frame(&window, &mut hint, frame, resize, FrameSource::Ordinary);
            assert_eq!(window.calls.take(), calls);
            assert_eq!(window.frame.get(), frame);
            assert_eq!(hint, frame);
        }

        // Scrolling (Viewport) keeps the full write_frame path untouched.
        let viewport_start = rect(10., 30., 500., 800.);
        let mut viewport_hint = viewport_start;
        let viewport_window = FakeWindow {
            frame: Cell::new(viewport_start),
            ..Default::default()
        };
        let mixed = rect(20., 40., 600., 700.);
        write_interactive_frame(
            &viewport_window,
            &mut viewport_hint,
            mixed,
            true,
            FrameSource::Viewport,
        );
        assert_eq!(viewport_window.calls.take(), ["size", "position", "size"]);

        // Free right edge: rightward shrink (including coalesced slide settle overhang)
        // moves first so temporary overhang clips off-screen right.
        let free_right = FrameAuthority(None, None, Some(1512.));
        for (start, step, calls) in [
            (
                rect(756., 37., 756., 945.),
                rect(520., 37., 992., 945.),
                &["position", "size"][..],
            ),
            (rect(0., 37., 1512., 945.), rect(236., 37., 1276., 945.), &[
                "position", "size",
            ]),
            (rect(680., 37., 1512., 945.), rect(756., 37., 756., 945.), &[
                "position", "size",
            ]),
            // Middle tile away from the right edge keeps standard ordering.
            (rect(0., 37., 1000., 945.), rect(100., 37., 900., 945.), &[
                "size", "position",
            ]),
        ] {
            let mut h = start;
            let w = FakeWindow {
                frame: Cell::new(start),
                ..Default::default()
            };
            let t = AuthorizedFrameTarget {
                target: &w,
                authority: &free_right,
                wsid: None,
            };
            write_interactive_frame(&t, &mut h, step, true, FrameSource::Ordinary);
            assert_eq!(w.calls.take(), calls, "start={start:?} step={step:?}");
        }
    }

    #[test]
    fn animation_end_readback_uses_cgs_when_matched_and_falls_back_to_ax_on_mismatch() {
        let target = rect(100., 50., 800., 600.);
        let clamped = rect(100., 50., 760., 600.);

        // Fast path: CGS bounds match target -> zero AX calls.
        let matched = FakeWindow {
            frame: Cell::new(target),
            ..Default::default()
        };
        assert_eq!(
            read_animation_end_frame(&matched, Some(target), Some(target)).unwrap(),
            target
        );
        assert!(matched.calls.borrow().is_empty());

        // Cancel path (no target): CGS bounds used directly -> zero AX calls.
        assert_eq!(
            read_animation_end_frame(&matched, None, Some(clamped)).unwrap(),
            clamped
        );
        assert!(matched.calls.borrow().is_empty());

        // Mismatch path: falls back to AX `elem.frame()` before any repair decision.
        let mismatch = FakeWindow {
            frame: Cell::new(clamped),
            ..Default::default()
        };
        assert_eq!(
            read_animation_end_frame(&mismatch, Some(target), Some(clamped)).unwrap(),
            clamped
        );
        assert_eq!(*mismatch.calls.borrow(), vec!["frame"]);

        // Missing CGS / scrolling path (`cgs_frame = None`): always reads AX `elem.frame()`.
        let no_cgs = FakeWindow {
            frame: Cell::new(target),
            ..Default::default()
        };
        assert_eq!(
            read_animation_end_frame(&no_cgs, Some(target), None).unwrap(),
            target
        );
        assert_eq!(*no_cgs.calls.borrow(), vec!["frame"]);
    }

    #[test]
    fn full_writes_skip_ax_readback_only_when_window_server_confirms_them() {
        let start = rect(0., 0., 400., 300.);
        let target = rect(100., 50., 800., 600.);
        let moved = rect(100., 50., 400., 300.);

        for (to, mode, server, calls) in [
            (target, FrameMode::Full, target, &["position", "size"][..]),
            (target, FrameMode::Full, start, &["position", "size", "frame"]),
            (moved, FrameMode::Position, moved, &["position", "frame"]),
        ] {
            let window = FakeWindow {
                frame: Cell::new(start),
                server_frame: Some(server),
                ..Default::default()
            };

            assert_eq!(reconcile_frame(&window, start, to, mode, || {}).unwrap(), to);
            assert_eq!(window.calls.take(), calls);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use objc2_core_foundation::{CGPoint, CGRect, CGSize};
    use tracing::Span;

    use super::{
        AxNotificationKind, DISCOVERY_RETRY_DELAYS, DiscoveryRetry, FrameAuthority, FrameSource,
        POST_ANIMATION_ECHO_GRACE, PendingFrame, WindowId, coalesce_frame_notifications,
        is_post_animation_echo, select_inventory_observations, should_drop_pre_end_notification,
        transition_batch_rank,
    };
    use crate::actor::reactor::testing::{make_windows, test_context};
    use crate::common::config::LayoutMode;
    use crate::layout_engine::LayoutCommand;
    use crate::sys::screen::SpaceId;

    #[test]
    fn finder_psn_expires_with_the_app_thread() {
        let (mut handle, rx) = super::AppThreadHandle::channel();
        assert!(handle.finder_psn().is_none());
        handle.finder_psn = Some(Default::default());
        assert!(handle.finder_psn().is_some());
        drop(rx);
        assert!(handle.finder_psn().is_none());
    }

    #[test]
    fn duplicate_inventory_transient_cannot_suspend_the_main_window() {
        for bundle in ["com.apple.iCal", "md.obsidian"] {
            for transient_first in [true, false] {
                let (mut apps, mut reactor) = test_context();
                let screen = CGRect::new(CGPoint::ZERO, CGSize::new(1440., 902.));
                let space = SpaceId::new(1);
                let main = WindowId::new(7, 1);
                apps.make_app_and_settle_on_screen(
                    &mut reactor,
                    screen,
                    space,
                    main.pid,
                    make_windows(1),
                );
                reactor.handle_test_layout_command(LayoutCommand::SetWorkspaceLayout {
                    workspace: None,
                    mode: LayoutMode::Scrolling,
                });
                apps.simulate_until_quiet(&mut reactor);
                let before = reactor.query_window_info(main).unwrap();
                let owner = reactor.test_workspace_for_window(space, main);
                let mut standard = make_windows(1).remove(0);
                standard.sys_id = Some(reactor.test_window_server_id(main));
                standard.bundle_id = Some(bundle.to_string());
                standard.frame = before.info.frame;
                standard.ax_role = Some("AXWindow".to_string());
                standard.ax_subrole = Some("AXStandardWindow".to_string());
                let mut transient = standard.clone();
                transient.is_standard = false;
                transient.is_root = false;
                transient.ax_subrole = Some("AXDialog".to_string());
                transient.frame.size = CGSize::new(180., 80.);
                let candidates = if transient_first {
                    vec![(transient, main), (standard, main)]
                } else {
                    vec![(standard, main), (transient, main)]
                };
                let inventory = select_inventory_observations(candidates)
                    .into_iter()
                    .map(|(info, wid)| (wid, info))
                    .collect();
                reactor.discover_test_windows(main.pid, inventory, vec![main]);
                apps.simulate_until_quiet(&mut reactor);
                let after = reactor.query_window_info(main).unwrap_or_else(|| {
                    panic!("{bundle}: transient_first={transient_first} removed the main window")
                });
                assert_eq!(reactor.test_workspace_for_window(space, main), owner);
                assert_eq!(after.info.frame, before.info.frame);
            }
        }
    }

    #[test]
    fn transition_batch_rank_orders_shrinks_before_moves_before_grows() {
        let current = CGRect::new(CGPoint::new(0., 0.), CGSize::new(500., 500.));
        let make = |frame: CGRect| PendingFrame {
            span: Span::none(),
            frame,
            set_size: true,
            txid: Default::default(),
            source: FrameSource::Ordinary,
            sequence: 1,
            authority: FrameAuthority::default(),
        };
        let shrink = make(CGRect::new(CGPoint::new(0., 0.), CGSize::new(400., 500.)));
        let pure_move = make(CGRect::new(CGPoint::new(50., 0.), CGSize::new(500., 500.)));
        let grow = make(CGRect::new(CGPoint::new(0., 0.), CGSize::new(600., 500.)));

        assert!(
            transition_batch_rank(Some(current), &shrink)
                < transition_batch_rank(Some(current), &pure_move)
        );
        assert!(
            transition_batch_rank(Some(current), &pure_move)
                < transition_batch_rank(Some(current), &grow)
        );
    }

    #[test]
    fn frame_notifications_coalesce_within_a_batch_and_preserve_other_events() {
        let t0 = Instant::now();
        let mut batch = vec![
            (Span::none(), (1u32, AxNotificationKind::WindowMoved, None, t0)),
            (
                Span::none(),
                (
                    1u32,
                    AxNotificationKind::WindowResized,
                    None,
                    t0 + Duration::from_millis(1),
                ),
            ),
            (
                Span::none(),
                (
                    2u32,
                    AxNotificationKind::TitleChanged,
                    None,
                    t0 + Duration::from_millis(2),
                ),
            ),
            (
                Span::none(),
                (
                    1u32,
                    AxNotificationKind::WindowMoved,
                    None,
                    t0 + Duration::from_millis(3),
                ),
            ),
            (
                Span::none(),
                (
                    2u32,
                    AxNotificationKind::WindowMoved,
                    None,
                    t0 + Duration::from_millis(4),
                ),
            ),
            (
                Span::none(),
                (
                    1u32,
                    AxNotificationKind::WindowMoved,
                    None,
                    t0 + Duration::from_millis(5),
                ),
            ),
            (
                Span::none(),
                (
                    1u32,
                    AxNotificationKind::WindowDestroyed,
                    None,
                    t0 + Duration::from_millis(6),
                ),
            ),
        ];
        coalesce_frame_notifications(&mut batch);
        let kept: Vec<_> = batch
            .into_iter()
            .map(|(_, (elem, kind, _, at))| (elem, kind, at.duration_since(t0).as_millis()))
            .collect();
        assert_eq!(kept, vec![
            (2, AxNotificationKind::TitleChanged, 2),
            (2, AxNotificationKind::WindowMoved, 4),
            (1, AxNotificationKind::WindowMoved, 5),
            (1, AxNotificationKind::WindowDestroyed, 6),
        ]);
    }

    #[test]
    fn animation_notification_fence_drops_pre_end_and_unchanged_echoes_only() {
        let ended = Instant::now();
        let known = CGRect::new(CGPoint::new(10., 20.), CGSize::new(800., 600.));
        let moved = CGRect::new(CGPoint::new(50., 20.), CGSize::new(800., 600.));

        assert!(should_drop_pre_end_notification(
            true,
            FrameSource::Ordinary,
            None,
            ended
        ));
        assert!(should_drop_pre_end_notification(
            false,
            FrameSource::Ordinary,
            Some(ended),
            ended
        ));
        assert!(!should_drop_pre_end_notification(
            false,
            FrameSource::Ordinary,
            Some(ended),
            ended + Duration::from_millis(5)
        ));

        let shortly_after = ended + Duration::from_millis(20);
        assert!(is_post_animation_echo(
            Some(ended),
            shortly_after,
            false,
            known,
            known
        ));
        assert!(!is_post_animation_echo(
            Some(ended),
            shortly_after,
            false,
            moved,
            known
        ));
        assert!(!is_post_animation_echo(
            Some(ended),
            shortly_after,
            true,
            known,
            known
        ));
        assert!(!is_post_animation_echo(
            Some(ended),
            ended + POST_ANIMATION_ECHO_GRACE + Duration::from_millis(1),
            false,
            known,
            known
        ));
    }

    #[test]
    fn discovery_retry_backs_off_clears_on_registration_and_stops_at_budget() {
        let mut retry = DiscoveryRetry::default();
        let mut now = Instant::now();

        // Normal clean inventory does not arm retries.
        retry.on_inventory_result(now, false, false);
        assert!(retry.deadline().is_none());

        // Arming schedules the first delay; registering clears immediately.
        retry.arm(now);
        assert_eq!(retry.deadline(), Some(now + DISCOVERY_RETRY_DELAYS[0]));
        retry.on_inventory_result(now + Duration::from_millis(10), false, true);
        assert!(retry.deadline().is_none());

        // Exhausting all retries clears cleanly.
        retry.arm(now);
        for delay in DISCOVERY_RETRY_DELAYS {
            assert_eq!(retry.deadline(), Some(now + delay));
            now += delay;
            assert!(retry.fire(now));
            retry.on_inventory_result(now, false, false);
        }
        assert!(retry.deadline().is_none());
    }
}
