//! Keyboard, mouse and native gesture arbitration on a HID tap, with a
//! Session keyboard fallback for remote-injected and off-console events.

use std::cell::{Cell, RefCell};
use std::panic::AssertUnwindSafe;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant};

use dispatchr::qos::QoS;
use dispatchr::time::Time;
use objc2_app_kit::{NSEvent, NSEventType, NSWorkspace};
use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFRetained, CFString, CFType, CGPoint, CGRect,
};
use objc2_core_graphics::{
    CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventMask, CGEventSource,
    CGEventSourceStateID, CGEventTapLocation as CGTapLoc, CGEventTapOptions as CGTapOpt,
    CGEventTapProxy, CGEventType, CGSessionCopyCurrentDictionary,
};
use tracing::{debug, error, trace, warn};

use super::mission_control::{Event as OverviewEvent, Input as OverviewInput};
use super::reactor::{self, Event, KeyIntent};
use crate::actor;
use crate::actor::drag::MouseButton;
use crate::actor::spaces::ForwardedSpaceState;
use crate::actor::wm_controller::{self, WmCommand, WmEvent};
use crate::common::collections::HashMap;
use crate::common::config::{
    BindingModeSpecs, Config, DragDropSettings, HorizontalMouseWarp, MissionControlSettings,
    MouseAction, MouseModifier, OverviewCommand,
};
use crate::sys::dispatch::DispatchExt;
use crate::sys::event::{self, Hotkey, KeyCode};
use crate::sys::hotkey::{
    hotkey_matches_disable_state, is_modifier_key, key_code_from_event, modifiers_from_flags,
    specific_modifiers_from_flags,
};
use crate::sys::screen::{CoordinateConverter, SpaceId};
use crate::sys::timer::Timer;
use crate::sys::{gesture, power, window_server};

const MOUSE_MOVE_MIN_INTERVAL_NS_NORMAL: u64 = 16_000_000; // 16ms ~= 62 Hz
const MOUSE_MOVE_MIN_INTERVAL_NS_LOW_POWER: u64 = 32_000_000; // 32ms ~= 31 Hz

#[derive(Debug)]
pub enum Request {
    Warp(CGPoint, Option<reactor::focus::FocusAuthority>),
    /// Carry the cursor's position within `from` to the same spot in `to`.
    WarpRelative {
        from: Option<CGRect>,
        to: CGRect,
        authority: Option<reactor::focus::FocusAuthority>,
    },
    HideOnFocus,
    EnforceHidden,
    SpaceStateUpdated(ForwardedSpaceState, CoordinateConverter),
    SetSessionOnConsole(bool),
    AccessibilityChanged,
    SetEventProcessing(bool),
    SetFocusFollowsMouseEnabled(bool),
    EnableHotkeys,
    SetBindingMode(String),
    KeyboardLayoutChanged(MissionControlSettings),
    ConfigUpdated(Arc<Config>),
    /// Complete gesture routes for visible spaces with Rift management enabled.
    LayoutModesChanged(Vec<(SpaceId, crate::common::config::LayoutMode)>),
    SetLowPowerMode(bool),
    SetMissionControlActive(bool, Vec<CGRect>),
    SetMissionControlExiting(bool),
    ReleaseMissionControl,
}

// The IPC acknowledgement is sent only after this store. The input tap therefore
// sees the lease before Settings starts accepting a recorded key. Only foreground
// keys bypass bindings; a crashed or background recorder cannot disable hotkeys.
static SHORTCUT_RECORDER: AtomicI32 = AtomicI32::new(0);

pub(crate) fn set_shortcut_recording(pid: i32, recording: bool) {
    if recording && pid > 0 {
        SHORTCUT_RECORDER.store(pid, Ordering::Release);
    } else {
        let _ = SHORTCUT_RECORDER.compare_exchange(pid, 0, Ordering::AcqRel, Ordering::Acquire);
    }
}

fn shortcut_recorder_is_frontmost() -> bool {
    let pid = SHORTCUT_RECORDER.load(Ordering::Acquire);
    pid > 0
        && NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .is_some_and(|app| app.processIdentifier() == pid)
}

#[derive(Clone, Copy)]
struct OverviewHotkey {
    trigger: Option<KeyCode>,
    flags: CGEventFlags,
}

pub struct Input {
    events_tx: reactor::Sender,
    requests_rx: Option<Receiver>,
    state: RefCell<State>,
    session_on_console: Cell<bool>,
    tap_access: Cell<TapAccess>,
    mission_control_active: Cell<bool>,
    activate_on_hotkey_release: Cell<bool>,
    overview_hotkey: Cell<Option<OverviewHotkey>>,
    overview_keys: RefCell<HashMap<Hotkey, OverviewCommand>>,
    mission_control_bounds: RefCell<Vec<CGRect>>,
    overview_buttons: Cell<u8>,
    mouse_move_last_timestamp: Cell<Option<u64>>,
    mouse_move_min_interval_ticks: Cell<u64>,
    horizontal_mouse_warp: Cell<Option<HorizontalMouseWarp>>,
    warp_screens: RefCell<Vec<CGRect>>,
    mouse_focus_publisher: reactor::MouseFocusPublisher,
    drag_motion_publisher: crate::actor::drag::DragMotionPublisher,
    native_motion_active: Arc<AtomicBool>,
    gesture_control: super::gesture::Control,
    gesture_filter: RefCell<gesture::Filter>,
    taps: [TapSlot; 2],
    disable_hotkey: RefCell<Option<Hotkey>>,
    binding_mode_specs: RefCell<BindingModeSpecs>,
    hotkeys: RefCell<Vec<HashMap<Hotkey, Vec<WmCommand>>>>,
    mode_indices: RefCell<HashMap<String, usize>>,
    active_mode: Cell<usize>,
    hotkeys_active: Cell<bool>,
    wm_sender: wm_controller::Sender,
    mission_control_tx: RefCell<Option<super::mission_control::Sender>>,
}

impl Drop for Input {
    fn drop(&mut self) {
        // Unregister callbacks before their state is destroyed.
        self.gesture_control.stop(&self.events_tx);
        for slot in &mut self.taps {
            slot.tap.get_mut().take();
        }
    }
}

struct State {
    hide_count: u32,
    mouse_hides_on_focus: bool,
    focus_follows_mouse_config_enabled: bool,
    event_processing_enabled: bool,
    focus_follows_mouse_enabled: bool,
    disable_hotkey_active: bool,
    disable_hotkey_key_down: bool,
    low_power_mode: bool,
    current_flags: CGEventFlags,
    screen_spaces: Vec<(CGRect, SpaceId)>,
    layout_mode_by_space: HashMap<SpaceId, crate::common::config::LayoutMode>,
    mouse_features_enabled: bool,
    mouse_settings: DragDropSettings,
    captured_button: Option<MouseButton>,
    gesture_settings: super::gesture::Settings,
}

impl Default for State {
    fn default() -> Self {
        Self {
            hide_count: 0,
            mouse_hides_on_focus: false,
            focus_follows_mouse_config_enabled: false,
            event_processing_enabled: false,
            focus_follows_mouse_enabled: true,
            disable_hotkey_active: false,
            disable_hotkey_key_down: false,
            low_power_mode: power::is_low_power_mode_enabled(),
            current_flags: CGEventFlags::empty(),
            screen_spaces: Vec::new(),
            layout_mode_by_space: HashMap::default(),
            mouse_features_enabled: false,
            mouse_settings: DragDropSettings::default(),
            captured_button: None,
            gesture_settings: super::gesture::Settings::new(&Config::default()),
        }
    }
}

pub type Sender = actor::Sender<Request>;
pub type Receiver = actor::Receiver<Request>;

type RecoverySender = tokio::sync::mpsc::UnboundedSender<Recovery>;

const HID_TAP: usize = 0;
const KEY_TAP: usize = 1;

struct TapSlot {
    location: CGTapLoc,
    tap: RefCell<Option<crate::sys::event_tap::EventTap>>,
    /// Mask of the installed tap. Zero whenever the tap is absent.
    mask: Cell<CGEventMask>,
    generation: Cell<u64>,
}

impl TapSlot {
    fn new(location: CGTapLoc) -> Self {
        Self {
            location,
            tap: RefCell::new(None),
            mask: Cell::new(0),
            generation: Cell::new(0),
        }
    }
}

struct CallbackCtx {
    // Input owns the taps; callbacks cannot outlive it or leave its thread.
    this: *const Input,
    recovery_tx: RecoverySender,
    tap_index: usize,
    tap_generation: u64,
}

#[derive(Clone, Copy, Debug)]
enum Recovery {
    TapInvalidated(usize, u64),
    AccessChecked(bool),
    NativeGestureHeld,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TapAccess {
    Checking,
    CheckAgain,
    Denied,
    Ready,
}

impl TapAccess {
    fn pending(self) -> bool { matches!(self, Self::Checking | Self::CheckAgain) }
}

unsafe fn drop_input_ctx(ptr: *mut std::ffi::c_void) {
    unsafe { drop(Box::from_raw(ptr as *mut CallbackCtx)) };
}

fn session_is_on_console() -> Option<bool> {
    let dict = CGSessionCopyCurrentDictionary()?;
    // SAFETY: The session dictionary has CFString keys and CFType values.
    let dict = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(dict) };
    let value = dict.get(&CFString::from_static_str("kCGSSessionOnConsoleKey"))?;
    Some(value.downcast::<CFBoolean>().ok()?.as_bool())
}

impl Input {
    fn desired_masks(&self) -> [CGEventMask; 2] {
        if self.tap_access.get() != TapAccess::Ready {
            return [0, 0];
        }
        let disable_hotkey = self.disable_hotkey.borrow();
        let keyed_disable =
            disable_hotkey.as_ref().is_some_and(|key| !is_modifier_key(key.key_code));
        let hotkeys_enabled = self.hotkeys.borrow().iter().any(|map| !map.is_empty());
        let overview_release = self.activate_on_hotkey_release.get() && hotkeys_enabled;
        // Keyboard launchers must end wake/unlock suppression even without bindings.
        let mut key_mask = 1u64 << CGEventType::KeyDown.0;
        if disable_hotkey.is_some() || overview_release {
            key_mask |= 1u64 << CGEventType::FlagsChanged.0;
        }
        if keyed_disable || overview_release {
            key_mask |= 1u64 << CGEventType::KeyUp.0;
        }

        if !self.session_on_console.get() {
            return [0, key_mask];
        }
        let state = self.state.borrow();
        // Pre-subscribe so reopening the HID tap cannot cancel the opening gesture.
        let overview =
            self.mission_control_active.get() || state.gesture_settings.mission_control.is_some();
        let enabled = state.event_processing_enabled;
        let warp = enabled && self.horizontal_mouse_warp.get().is_some();
        let right_drag = enabled
            && state.mouse_features_enabled
            && state.mouse_settings.action2 != MouseAction::None;
        let mut hid_mask = key_mask
            | (1u64 << CGEventType::LeftMouseDown.0)
            | (1u64 << CGEventType::LeftMouseUp.0)
            | (1u64 << CGEventType::RightMouseUp.0);
        if overview
            || warp
            || (enabled
                && (state.mouse_hides_on_focus
                    || (state.focus_follows_mouse_config_enabled
                        && state.focus_follows_mouse_enabled)))
        {
            hid_mask |= 1u64 << CGEventType::MouseMoved.0;
        }
        // AX can acquire a drag before optional input processing is enabled.
        if state.mouse_features_enabled || overview || warp {
            hid_mask |= 1u64 << CGEventType::LeftMouseDragged.0;
        }
        if overview || right_drag || (enabled && state.mouse_hides_on_focus) {
            hid_mask |= 1u64 << CGEventType::RightMouseDown.0;
        }
        if overview || right_drag || warp {
            hid_mask |= 1u64 << CGEventType::RightMouseDragged.0;
        }
        if overview {
            hid_mask |= 1u64 << CGEventType::ScrollWheel.0;
        }
        if state.gesture_settings.enabled() || overview {
            hid_mask |= gesture::EVENT_MASK;
        }
        [hid_mask, key_mask]
    }

    fn tap_generations(&self) -> [u64; 2] { self.taps.each_ref().map(|slot| slot.generation.get()) }

    fn needs_tap_retry(&self) -> bool {
        let desired = self.desired_masks();
        self.taps
            .iter()
            .enumerate()
            .any(|(i, slot)| slot.mask.get() == 0 && desired[i] != 0)
    }

    #[cfg_attr(test, allow(unused_variables, unreachable_code))]
    fn create_tap_with_mask(
        &self,
        index: usize,
        mask: CGEventMask,
        recovery_tx: RecoverySender,
    ) -> Option<crate::sys::event_tap::EventTap> {
        #[cfg(test)]
        return None;

        let slot = &self.taps[index];
        let tap_generation = slot.generation.get().wrapping_add(1);
        let ctx = Box::new(CallbackCtx {
            this: self as *const Input,
            recovery_tx,
            tap_index: index,
            tap_generation,
        });
        let ctx_ptr = Box::into_raw(ctx) as *mut std::ffi::c_void;

        let tap = unsafe {
            crate::sys::event_tap::EventTap::new(
                slot.location,
                CGTapOpt::Default,
                mask,
                Some(input_callback),
                ctx_ptr,
                Some(drop_input_ctx),
                Some(event_tap_reenabled),
                Some(event_tap_invalidated),
            )
        };

        if tap.is_some() {
            slot.generation.set(tap_generation);
        } else {
            unsafe { drop(Box::from_raw(ctx_ptr as *mut CallbackCtx)) };
        }
        tap
    }

    fn drop_tap(&self, index: usize) {
        let slot = &self.taps[index];
        if slot.mask.replace(0) == 0 {
            return;
        }
        slot.tap.borrow_mut().take();
        if index == HID_TAP {
            self.reset_gestures();
        }
    }

    fn rebuild_event_tap_mask_if_needed(&self, recovery_tx: &RecoverySender) {
        for (index, next_mask) in self.desired_masks().into_iter().enumerate() {
            let slot = &self.taps[index];
            if next_mask == slot.mask.get() {
                continue;
            }
            self.drop_tap(index);
            if next_mask == 0 {
                continue;
            }
            let Some(new_tap) = self.create_tap_with_mask(index, next_mask, recovery_tx.clone())
            else {
                #[cfg(not(test))]
                warn!(tap = index, "Failed to rebuild event tap with updated mask");
                continue;
            };
            *slot.tap.borrow_mut() = Some(new_tap);
            slot.mask.set(next_mask);
        }
    }

    #[cfg_attr(test, allow(unused_variables, unreachable_code))]
    fn check_access(&self, tx: &RecoverySender) {
        if self.tap_access.get().pending() {
            self.tap_access.set(TapAccess::CheckAgain);
            return;
        }
        // A successful trust check cannot tell us whether existing taps still
        // forward events. Release them before contacting tccd, even on wake.
        for index in 0..self.taps.len() {
            self.drop_tap(index);
        }
        self.tap_access.set(TapAccess::Checking);
        #[cfg(test)]
        return;

        let queue = dispatchr::queue::global(QoS::UserInitiated).unwrap();
        queue.after_f_s(Time::NOW, tx.clone(), |tx| {
            if tx.is_closed() {
                return;
            }
            let granted = crate::sys::accessibility::has_event_tap_access();
            let _ = tx.send(Recovery::AccessChecked(granted));
        });
    }

    fn access_checked(&self, granted: bool, tx: &RecoverySender) {
        let again = self.tap_access.replace(TapAccess::Denied) == TapAccess::CheckAgain;
        if again {
            self.check_access(tx);
        } else if granted {
            let generations = self.tap_generations();
            self.tap_access.set(TapAccess::Ready);
            self.rebuild_event_tap_mask_if_needed(tx);
            if self.needs_tap_retry() {
                self.tap_access.set(TapAccess::Denied);
            } else if generations != self.tap_generations() {
                self.reconcile_after_tap_reenabled();
            }
        }
    }

    fn rebuild_invalidated_event_tap(
        &self,
        index: usize,
        generation: u64,
        recovery_tx: &RecoverySender,
    ) {
        let slot = &self.taps[index];
        if generation != slot.generation.get() || slot.mask.get() == 0 {
            debug!(
                tap = index,
                generation, "Ignoring invalidation from a replaced event tap"
            );
            return;
        }

        self.drop_tap(index);
        self.reconcile_after_tap_reenabled();
        self.rebuild_event_tap_mask_if_needed(recovery_tx);
    }

    pub fn new(
        config: Config,
        events_tx: reactor::Sender,
        requests_rx: Receiver,
        wm_sender: wm_controller::Sender,
        mission_control_tx: Option<super::mission_control::Sender>,
        native_motion_active: Arc<AtomicBool>,
    ) -> Self {
        let disable_hotkey = config
            .settings
            .focus_follows_mouse_disable_hotkey
            .clone()
            .and_then(|spec| spec.to_hotkey());
        let mut state = State::default();
        state.mouse_hides_on_focus = config.settings.mouse_hides_on_focus;
        state.focus_follows_mouse_config_enabled = config.settings.focus_follows_mouse;
        state.mouse_features_enabled = config.settings.drag_drop.enabled;
        state.mouse_settings = config.settings.drag_drop;
        state.disable_hotkey_active = disable_hotkey
            .as_ref()
            .map(|target| state.compute_disable_hotkey_active(target))
            .unwrap_or(false);
        state.gesture_settings = super::gesture::Settings::new(&config);
        if mission_control_tx.is_none() {
            state.gesture_settings.mission_control = None;
        }
        let gesture_control = super::gesture::Control::new(&config);
        gesture_control.set_mission_control_tx(mission_control_tx.clone());
        let mouse_move_min_interval_ticks = mouse_move_sampling_profile(state.low_power_mode);
        let input = Input {
            events_tx,
            requests_rx: Some(requests_rx),
            state: RefCell::new(state),
            session_on_console: Cell::new(true),
            tap_access: Cell::new(TapAccess::Ready),
            mission_control_active: Cell::new(false),
            activate_on_hotkey_release: Cell::new(
                config.settings.ui.mission_control.activate_on_hotkey_release,
            ),
            overview_hotkey: Cell::new(None),
            overview_keys: RefCell::default(),
            mission_control_bounds: RefCell::new(Vec::new()),
            overview_buttons: Cell::new(0),
            mouse_move_last_timestamp: Cell::new(None),
            mouse_move_min_interval_ticks: Cell::new(mouse_move_min_interval_ticks),
            horizontal_mouse_warp: Cell::new(config.settings.horizontal_mouse_warp),
            warp_screens: RefCell::new(Vec::new()),
            mouse_focus_publisher: reactor::MouseFocusPublisher::default(),
            drag_motion_publisher: crate::actor::drag::DragMotionPublisher::default(),
            native_motion_active,
            gesture_control,
            gesture_filter: RefCell::new(gesture::Filter::default()),
            taps: [
                TapSlot::new(CGTapLoc::HIDEventTap),
                TapSlot::new(CGTapLoc::SessionEventTap),
            ],
            disable_hotkey: RefCell::new(disable_hotkey),
            binding_mode_specs: RefCell::new(Vec::new()),
            hotkeys: RefCell::new(Vec::new()),
            mode_indices: RefCell::new(HashMap::default()),
            active_mode: Cell::new(0),
            hotkeys_active: Cell::new(false),
            wm_sender,
            mission_control_tx: RefCell::new(mission_control_tx),
        };
        input.install_binding_specs(config.binding_mode_specs);
        input.rebuild_overview_keys(&config.settings.ui.mission_control);
        input
    }

    pub async fn run(mut self) {
        let mut requests_rx = self.requests_rx.take().unwrap();
        let (recovery_tx, mut recovery_rx) = tokio::sync::mpsc::unbounded_channel();

        let this = Box::new(self);

        this.session_on_console.set(session_is_on_console().unwrap_or(true));
        this.rebuild_event_tap_mask_if_needed(&recovery_tx);
        let _gesture_monitor = this.gesture_control.start(this.events_tx.clone());

        if this.state.borrow().mouse_hides_on_focus {
            if let Err(e) = window_server::allow_hide_mouse() {
                error!(
                    "Could not enable mouse hiding: {e:?}. \
                    mouse_hides_on_focus will have no effect."
                );
            }
        }

        // One timer for gesture holds and tap recovery.
        let mut timer = Timer::manual();
        let mut armed = None;
        let mut tap_deadline = None;
        loop {
            if this.needs_tap_retry() {
                tap_deadline.get_or_insert_with(|| Instant::now() + Duration::from_secs(1));
            } else {
                tap_deadline = None;
            }
            let hold = this.gesture_filter.borrow().hold_deadline();
            let deadline = hold.into_iter().chain(tap_deadline).min();
            if deadline != armed {
                armed = deadline;
                timer.set_next_fire(
                    deadline.map_or(Duration::MAX, |d| d.saturating_duration_since(Instant::now())),
                );
            }
            tokio::select! {
                Some(()) = timer.next(), if armed.is_some() => {
                    armed = None;
                    if deadline != tap_deadline {
                        let owner = *this.gesture_control.ownership_guard();
                        this.gesture_filter.borrow_mut().release_expired(owner);
                        continue;
                    }
                    tap_deadline = None;
                    let generations = this.tap_generations();
                    this.rebuild_event_tap_mask_if_needed(&recovery_tx);
                    if generations != this.tap_generations() {
                        this.reconcile_after_tap_reenabled();
                    }
                }
                maybe_recovery = recovery_rx.recv() => {
                    let Some(recovery) = maybe_recovery else { break };
                    match recovery {
                        Recovery::NativeGestureHeld => {}
                        Recovery::AccessChecked(granted) => this.access_checked(granted, &recovery_tx),
                        Recovery::TapInvalidated(index, generation) => {
                            this.rebuild_invalidated_event_tap(index, generation, &recovery_tx);
                        }
                    }
                }
                maybe_request = requests_rx.recv() => {
                    let Some((span, request)) = maybe_request else { break };
                    let _guard = span.enter();
                    this.on_request(request, &recovery_tx);
                }
            }
        }
    }

    fn on_request(&self, request: Request, recovery_tx: &RecoverySender) {
        let reset_gestures = match &request {
            Request::SpaceStateUpdated(snapshot, _) => !snapshot
                .screens
                .iter()
                .filter_map(|s| s.space.map(|space| (s.frame, space)))
                .eq(self.state.borrow().screen_spaces.iter().copied()),
            Request::LayoutModesChanged(modes) => {
                let state = self.state.borrow();
                modes.len() != state.layout_mode_by_space.len()
                    || modes
                        .iter()
                        .any(|(space, mode)| state.layout_mode_by_space.get(space) != Some(mode))
            }
            Request::SetEventProcessing(enabled) => {
                *enabled != self.state.borrow().event_processing_enabled
            }
            Request::ConfigUpdated(_) | Request::ReleaseMissionControl => true,
            _ => false,
        };
        if reset_gestures {
            self.reset_gestures();
        }
        let configure_gestures =
            reset_gestures || matches!(&request, Request::SpaceStateUpdated(..));
        let mut should_rebuild_mask = false;
        let mut state = self.state.borrow_mut();
        match request {
            Request::AccessibilityChanged => self.check_access(recovery_tx),
            Request::SetSessionOnConsole(on_console) => {
                drop(state);
                match (self.session_on_console.replace(on_console), on_console) {
                    (false, true) => self.check_access(recovery_tx),
                    (true, false) => {
                        self.drop_tap(HID_TAP);
                        self.reconcile_after_tap_reenabled();
                    }
                    _ => {}
                }
                return;
            }
            Request::ReleaseMissionControl => {
                self.overview_hotkey.set(None);
                self.mission_control_tx.borrow_mut().take();
                self.gesture_control.set_mission_control_tx(None);
                self.gesture_control.set_overview_active(false);
                state.gesture_settings.mission_control = None;
                self.mission_control_active.set(false);
                self.mission_control_bounds.borrow_mut().clear();
                self.overview_buttons.set(0);
                should_rebuild_mask = true;
            }
            Request::SetMissionControlExiting(exiting) => {
                self.gesture_control.set_overview_exiting(exiting);
            }
            Request::SetMissionControlActive(active, bounds) => {
                if *self.mission_control_bounds.borrow() != bounds {
                    self.overview_buttons.set(0);
                }
                *self.mission_control_bounds.borrow_mut() = bounds;
                if !active {
                    self.overview_buttons.set(0);
                }
                self.gesture_control.set_overview_active(active);
                self.mission_control_active.set(active);
                if active {
                    // Key releases can precede this asynchronous open acknowledgement.
                    self.finish_overview_hotkey();
                } else {
                    self.overview_hotkey.set(None);
                }
                self.reset_mouse_move_sample_gate();
                if active && state.hide_count > 0 {
                    state.show_mouse();
                }
                should_rebuild_mask = true;
            }
            Request::Warp(..) | Request::WarpRelative { .. } => {
                let (point, authority) = match request {
                    Request::WarpRelative { from, to, authority } => (
                        relative_point(event::current_cursor_location().ok(), from, to),
                        authority,
                    ),
                    Request::Warp(point, authority) => (point, authority),
                    _ => unreachable!(),
                };
                if authority.is_some_and(|authority| !authority.allows_warp()) {
                    return;
                }
                self.mouse_focus_publisher.take_latest();
                if let Err(e) = event::warp_mouse(point) {
                    warn!("Failed to warp mouse: {e:?}");
                }
                if state.mouse_hides_on_focus && state.hide_count == 0 {
                    debug!("Hiding mouse");
                    state.hide_mouse();
                }
            }
            Request::HideOnFocus => {
                if state.mouse_hides_on_focus && state.hide_count == 0 {
                    debug!("Hiding mouse after window focus changed");
                    state.hide_mouse();
                }
            }
            Request::EnforceHidden => {
                if state.hide_count > 0 {
                    state.hide_mouse();
                }
            }
            Request::SpaceStateUpdated(space_state, _) => {
                // ScreenInfo.frame excludes menu bar/Dock areas; cursor edges use raw CG bounds.
                let mut screens = self.warp_screens.borrow_mut();
                *screens = space_state
                    .screens
                    .iter()
                    .map(|screen| CGDisplayBounds(screen.id.as_u32()))
                    .collect();
                sort_warp_screens(&mut screens, self.horizontal_mouse_warp.get());
                state.screen_spaces = space_state
                    .screens
                    .into_iter()
                    .filter_map(|screen| screen.space.map(|space| (screen.frame, space)))
                    .collect();
            }
            Request::SetEventProcessing(enabled) => {
                if state.captured_button.take().is_some() {
                    self.events_tx.send(Event::DragCancel);
                }
                state.event_processing_enabled = enabled;
                if enabled {
                    self.reset_mouse_move_sample_gate();
                }
                should_rebuild_mask = true;
            }
            Request::SetFocusFollowsMouseEnabled(enabled) => {
                debug!(
                    "focus_follows_mouse temporarily {}",
                    if enabled { "enabled" } else { "disabled" }
                );
                state.focus_follows_mouse_enabled = enabled;
                if enabled {
                    self.reset_mouse_move_sample_gate();
                }
                should_rebuild_mask = true;
            }
            Request::EnableHotkeys => {
                if !self.hotkeys_active.replace(true) {
                    self.rebuild_binding_maps();
                    should_rebuild_mask = true;
                }
            }
            Request::SetBindingMode(target) => self.transition_binding_mode(&target),
            Request::KeyboardLayoutChanged(overview) => {
                self.rebuild_overview_keys(&overview);
                if self.hotkeys_active.get() {
                    self.rebuild_binding_maps();
                    should_rebuild_mask = true;
                }
            }
            Request::ConfigUpdated(new_config) => {
                self.rebuild_overview_keys(&new_config.settings.ui.mission_control);
                self.activate_on_hotkey_release
                    .set(new_config.settings.ui.mission_control.activate_on_hotkey_release);
                self.overview_hotkey.set(None);
                if *self.binding_mode_specs.borrow() != new_config.binding_mode_specs {
                    self.install_binding_specs(new_config.binding_mode_specs.clone());
                }
                let cancel_captured_drag = state.captured_button.is_some()
                    && (!new_config.settings.drag_drop.enabled
                        || new_config.settings.drag_drop != state.mouse_settings);
                if cancel_captured_drag {
                    state.captured_button = None;
                    self.events_tx.send(Event::DragCancel);
                }
                state.gesture_settings = super::gesture::Settings::new(&new_config);
                if self.mission_control_tx.borrow().is_none() {
                    state.gesture_settings.mission_control = None;
                }
                let mouse_hides_on_focus = new_config.settings.mouse_hides_on_focus;
                let focus_follows_mouse_config_enabled = new_config.settings.focus_follows_mouse;
                let mouse_features_enabled = new_config.settings.drag_drop.enabled;
                let disable_hotkey = new_config
                    .settings
                    .focus_follows_mouse_disable_hotkey
                    .clone()
                    .and_then(|spec| spec.to_hotkey());
                if *self.disable_hotkey.borrow() != disable_hotkey {
                    state.disable_hotkey_key_down = false;
                    *self.disable_hotkey.borrow_mut() = disable_hotkey;
                }
                let prev_mouse_hides_on_focus = state.mouse_hides_on_focus;
                let prev_focus_follows_mouse_config_enabled =
                    state.focus_follows_mouse_config_enabled;
                state.mouse_hides_on_focus = mouse_hides_on_focus;
                state.focus_follows_mouse_config_enabled = focus_follows_mouse_config_enabled;
                let direction = new_config.settings.horizontal_mouse_warp;
                if self.horizontal_mouse_warp.replace(direction) != direction {
                    sort_warp_screens(&mut self.warp_screens.borrow_mut(), direction);
                }
                state.mouse_features_enabled = mouse_features_enabled;
                state.mouse_settings = new_config.settings.drag_drop;
                let prev_active = state.disable_hotkey_active;
                state.disable_hotkey_active = self
                    .disable_hotkey
                    .borrow()
                    .as_ref()
                    .map(|target| state.compute_disable_hotkey_active(target))
                    .unwrap_or(false);
                if prev_active && !state.disable_hotkey_active {
                    self.reset_mouse_move_sample_gate();
                }
                if prev_focus_follows_mouse_config_enabled
                    != state.focus_follows_mouse_config_enabled
                {
                    self.reset_mouse_move_sample_gate();
                }
                if prev_mouse_hides_on_focus && !state.mouse_hides_on_focus && state.hide_count > 0
                {
                    debug!("Showing mouse after disabling mouse_hides_on_focus");
                    state.show_mouse();
                }
                should_rebuild_mask = true;
            }
            Request::LayoutModesChanged(modes) => {
                state.layout_mode_by_space.clear();
                for (space, mode) in modes {
                    state.layout_mode_by_space.insert(space, mode);
                }
                debug!(
                    "Updated layout modes for {} spaces",
                    state.layout_mode_by_space.len()
                );
            }
            Request::SetLowPowerMode(enabled) => {
                if state.low_power_mode != enabled {
                    debug!("low_power_mode changed in event tap: {}", enabled);
                    state.low_power_mode = enabled;
                    self.mouse_move_min_interval_ticks.set(mouse_move_sampling_profile(enabled));
                    self.reset_mouse_move_sample_gate();
                }
            }
        }
        if configure_gestures {
            self.gesture_control.configure(
                state.gesture_settings,
                state.event_processing_enabled && !state.layout_mode_by_space.is_empty(),
                state
                    .screen_spaces
                    .iter()
                    .filter_map(|&(frame, space)| {
                        // Missing routes are disabled or not ready, rather than
                        // candidates for the configured default layout.
                        let mode = state.layout_mode_by_space.get(&space).copied()?;
                        Some((frame, space, mode))
                    })
                    .collect(),
            );
        }
        drop(state);

        if should_rebuild_mask {
            self.rebuild_event_tap_mask_if_needed(recovery_tx);
        }
    }

    fn refresh_disable_hotkey_state(&self, state: &mut State) {
        if let Some(target) = self.disable_hotkey.borrow().as_ref() {
            self.refresh_disable_hotkey_state_for(target, state);
        }
    }

    fn refresh_disable_hotkey_state_for(&self, target: &Hotkey, state: &mut State) {
        let prev_active = state.disable_hotkey_active;
        state.disable_hotkey_active = state.compute_disable_hotkey_active(target);
        if prev_active && !state.disable_hotkey_active {
            self.reset_mouse_move_sample_gate();
        }
    }

    #[inline]
    fn reset_mouse_move_sample_gate(&self) { self.mouse_move_last_timestamp.set(None); }

    fn reconcile_after_tap_reenabled(&self) {
        // A release may have been lost; do not activate from a later unrelated event.
        self.overview_hotkey.set(None);
        let mut state = self.state.borrow_mut();
        self.reset_gestures();
        state.captured_button = None;
        self.events_tx.send(Event::DragCancel);
        #[cfg(test)]
        let flags = CGEventFlags::empty();
        #[cfg(not(test))]
        let flags = CGEventSource::flags_state(CGEventSourceStateID::CombinedSessionState);
        debug!(?flags, "Reconciling input state after an input interruption");
        state.reconcile_after_event_tap_reenabled(flags);
        self.refresh_disable_hotkey_state(&mut state);
    }

    fn overview_contains(&self, point: CGPoint) -> bool {
        self.mission_control_bounds.borrow().iter().any(|r| {
            point.x >= r.min().x
                && point.y >= r.min().y
                && point.x < r.max().x
                && point.y < r.max().y
        })
    }

    fn on_event(
        &self,
        event_type: CGEventType,
        event: &CGEvent,
        proxy: Option<CGEventTapProxy>,
    ) -> bool {
        if self.mission_control_active.get()
            && matches!(
                event_type,
                CGEventType::LeftMouseDown
                    | CGEventType::LeftMouseUp
                    | CGEventType::LeftMouseDragged
                    | CGEventType::RightMouseDown
                    | CGEventType::RightMouseUp
                    | CGEventType::RightMouseDragged
                    | CGEventType::ScrollWheel
            )
        {
            let point = CGEvent::location(Some(event));
            let inside = self.overview_contains(point);
            let (down, up) = match event_type {
                CGEventType::LeftMouseDown => (1, 0),
                CGEventType::RightMouseDown => (2, 0),
                CGEventType::LeftMouseUp => (0, 1),
                CGEventType::RightMouseUp => (0, 2),
                _ => (0, 0),
            };
            let captured = self.overview_buttons.get() != 0
                && matches!(
                    event_type,
                    CGEventType::LeftMouseDragged
                        | CGEventType::RightMouseDragged
                        | CGEventType::LeftMouseUp
                        | CGEventType::RightMouseUp
                );
            if !inside && !captured {
                if event_type == CGEventType::ScrollWheel {
                    return self.native_gesture_forward(event_type, event, proxy);
                }
                if down != 0 {
                    self.send_overview(super::mission_control::Event::Dismiss);
                }
                return true;
            }
            self.overview_buttons.set((self.overview_buttons.get() | down) & !up);
        }
        match event_type {
            ty if ty.0 == gesture::CGS_EVENT_GESTURE || ty.0 == gesture::CGS_EVENT_DOCK_CONTROL => {
                if self.mission_control_active.get() {
                    if !self.overview_contains(CGEvent::location(Some(event))) {
                        return self.native_gesture_forward(ty, event, proxy);
                    }
                    let owner = *self.gesture_control.ownership_guard();
                    self.gesture_filter.borrow_mut().suppress(ty, event, owner);
                    if ty.0 == gesture::CGS_EVENT_GESTURE
                        && let Some(native) = NSEvent::eventWithCGEvent(event)
                    {
                        let point = CGEvent::location(Some(event));
                        let input = match native.r#type() {
                            NSEventType::Magnify => {
                                let factor = 1. + native.magnification();
                                (factor.is_finite() && factor > 0.).then_some(
                                    super::mission_control::Input::Magnify { point, factor },
                                )
                            }
                            NSEventType::SmartMagnify => {
                                Some(super::mission_control::Input::Click(point))
                            }
                            _ => None,
                        };
                        if let Some(input) = input {
                            self.send_overview(super::mission_control::Event::Input(input));
                        }
                    }
                    false
                } else {
                    self.native_gesture_forward(ty, event, proxy)
                }
            }
            CGEventType::KeyDown | CGEventType::KeyUp | CGEventType::FlagsChanged => {
                if event::is_rift_synthetic_event(event) {
                    return true;
                }
                let flags = CGEvent::flags(Some(event));
                let key_down = event_type == CGEventType::KeyDown;
                if shortcut_recorder_is_frontmost() {
                    if key_down {
                        self.events_tx.send(Event::KeyboardInput(KeyIntent::Typing));
                    }
                    self.state.borrow_mut().reconcile_after_event_tap_reenabled(flags);
                    return true;
                }
                let forward =
                    self.handle_keyboard_event(event_type, event, &mut self.state.borrow_mut());
                if key_down && forward {
                    let key = key_code_from_event(event);
                    let intent = key_intent(flags, key);
                    self.events_tx.send(Event::KeyboardInput(intent));
                    if matches!(intent, KeyIntent::Switch { .. })
                        || (flags.contains(CGEventFlags::MaskCommand)
                            && key == Some(KeyCode::Space))
                    {
                        self.events_tx.send(Event::FocusInput(None));
                    }
                }
                forward
            }
            CGEventType::ScrollWheel if self.mission_control_active.get() => {
                let owner = *self.gesture_control.ownership_guard();
                if self.gesture_filter.borrow_mut().suppress(event_type, event, owner) {
                    return false;
                }
                let continuous = CGEvent::integer_value_field(
                    Some(event),
                    CGEventField::ScrollWheelEventIsContinuous,
                ) != 0;
                let (x, y, scale) = if continuous {
                    (
                        CGEventField::ScrollWheelEventPointDeltaAxis2,
                        CGEventField::ScrollWheelEventPointDeltaAxis1,
                        1.0,
                    )
                } else {
                    (
                        CGEventField::ScrollWheelEventDeltaAxis2,
                        CGEventField::ScrollWheelEventDeltaAxis1,
                        16.0,
                    )
                };
                let flags = CGEvent::flags(Some(event));
                let point = CGEvent::location(Some(event));
                let delta = overview_scroll_delta(
                    CGPoint::new(
                        CGEvent::double_value_field(Some(event), x) * scale,
                        CGEvent::double_value_field(Some(event), y) * scale,
                    ),
                    flags,
                );
                let input =
                    if flags.intersects(CGEventFlags::MaskCommand | CGEventFlags::MaskControl) {
                        super::mission_control::Input::Zoom { point, delta }
                    } else {
                        super::mission_control::Input::Scroll { point, delta }
                    };
                self.send_overview(super::mission_control::Event::Input(input));
                false
            }
            CGEventType::ScrollWheel => self.native_gesture_forward(event_type, event, proxy),
            CGEventType::LeftMouseDragged | CGEventType::RightMouseDragged => {
                let button = mouse_button(event_type);
                if self.mission_control_active.get() {
                    let point = CGEvent::location(Some(event));
                    self.send_overview(OverviewEvent::Input(match button {
                        MouseButton::Left => OverviewInput::PointerDrag(point),
                        MouseButton::Right => OverviewInput::Pan(point),
                    }));
                    // Keep the hardware cursor moving without delivering a drag to apps.
                    CGEvent::set_type(Some(event), CGEventType::MouseMoved);
                    return true;
                }
                let point = self
                    .maybe_horizontal_mouse_warp(event)
                    .unwrap_or_else(|| CGEvent::location(Some(event)));
                let captured = self.state.borrow().captured_button == Some(button);
                if captured
                    || (button == MouseButton::Left
                        && self.native_motion_active.load(Ordering::Acquire))
                {
                    let publisher = &self.drag_motion_publisher;
                    if publisher.publish(crate::actor::drag::DragMotion { point }) {
                        self.events_tx.send(Event::DragMotionPending(publisher.clone()));
                    }
                }
                !captured
            }
            CGEventType::LeftMouseDown | CGEventType::RightMouseDown => {
                let mut state = self.state.borrow_mut();
                if state.hide_count > 0 {
                    state.show_mouse();
                }
                let button = mouse_button(event_type);
                let point = CGEvent::location(Some(event));
                if self.mission_control_active.get() {
                    self.send_overview(OverviewEvent::Input(match button {
                        MouseButton::Left => OverviewInput::PointerDown(point),
                        MouseButton::Right => OverviewInput::BeginPan(point),
                    }));
                    return false;
                }
                let action = match button {
                    MouseButton::Left => state.mouse_settings.action1,
                    MouseButton::Right => state.mouse_settings.action2,
                };
                if state.event_processing_enabled
                    && state.mouse_features_enabled
                    && state.captured_button.is_none()
                    && action != MouseAction::None
                    && mouse_modifier_held(
                        state.mouse_settings.modifier,
                        CGEvent::flags(Some(event)),
                    )
                {
                    state.captured_button = Some(button);
                    self.events_tx.send(Event::ModifierMouseDown { button, point, action });
                    return false;
                }
                if button == MouseButton::Left && !event::is_rift_synthetic_event(event) {
                    let target = CGEvent::integer_value_field(
                        Some(event),
                        CGEventField::MouseEventWindowUnderMousePointerThatCanHandleThisEvent,
                    );
                    let target = u32::try_from(target)
                        .ok()
                        .filter(|&id| id != 0)
                        .map(window_server::WindowServerId::new);
                    self.events_tx.send(Event::FocusInput(Some((target, point))));
                }
                true
            }
            CGEventType::LeftMouseUp | CGEventType::RightMouseUp => {
                let button = mouse_button(event_type);
                if self.mission_control_active.get() {
                    let point = CGEvent::location(Some(event));
                    self.send_overview(OverviewEvent::Input(match button {
                        MouseButton::Left => OverviewInput::PointerUp(point),
                        MouseButton::Right => OverviewInput::EndPan(point),
                    }));
                    return false;
                }
                let captured = self.state.borrow().captured_button == Some(button);
                // Native AX moves/resizes acquire drag state even with drag/drop disabled.
                // Always deliver releases so that state cannot keep layout writes blocked.
                self.events_tx.send(Event::MouseUp(button));
                if captured {
                    self.state.borrow_mut().captured_button = None;
                }
                !captured
            }
            _ => true,
        }
    }

    fn finish_overview_hotkey(&self) {
        let Some(hotkey) = self.overview_hotkey.get() else {
            return;
        };
        let modifiers = CGEventFlags::MaskCommand
            | CGEventFlags::MaskControl
            | CGEventFlags::MaskAlternate
            | CGEventFlags::MaskShift
            | CGEventFlags::MaskSecondaryFn;
        if self.mission_control_active.get()
            && hotkey.trigger.is_none()
            && !hotkey.flags.intersects(modifiers)
        {
            self.overview_hotkey.set(None);
            self.send_overview(super::mission_control::Event::Input(
                super::mission_control::Input::Activate,
            ));
        }
    }

    fn send_overview(&self, event: super::mission_control::Event) {
        if let Some(tx) = &*self.mission_control_tx.borrow() {
            tx.send(event);
        }
    }

    /// Handle mouse moves without running the generic mouse/keyboard path.
    ///
    /// Mouse moves are usually the most frequent events delivered to this tap.
    /// In particular, do not read CGEvent flags for every hardware event: the
    /// keyboard and flags-changed events already maintain modifier state, and
    /// the sampled move path below is sufficient as a recovery check.
    fn on_mouse_moved(&self, event: &CGEvent, loc: CGPoint) -> bool {
        let mut state = self.state.borrow_mut();
        if !state.event_processing_enabled && !self.mission_control_active.get() {
            return true;
        }
        if state.hide_count > 0 {
            state.show_mouse();
        }
        if self.mission_control_active.get() {
            self.send_overview(super::mission_control::Event::Input(
                super::mission_control::Input::Move(loc),
            ));
            return true;
        }

        // Sample modifier flags for focus-follows-mouse suppression rather than
        // tapping every FlagsChanged event during ordinary typing.
        if self.disable_hotkey.borrow().is_some() || state.mouse_features_enabled {
            let flags = CGEvent::flags(Some(event));
            if flags != state.current_flags {
                state.current_flags = flags;
                self.refresh_disable_hotkey_state(&mut state);
            }
        }

        // Publish positions only. WindowServer hit testing and focus eligibility
        // belong on the reactor, outside the synchronous input callback.
        if state.focus_follows_mouse_config_enabled
            && state.focus_follows_mouse_enabled
            && !state.disable_hotkey_active
            && state.captured_button.is_none()
            && !mouse_modifier_held(state.mouse_settings.modifier, state.current_flags)
        {
            // Secondary pointer consumers above do not participate in focus
            // suppression or window resolution.
            drop(state);
            _ = self.mouse_focus_publisher.publish(&self.events_tx, loc);
        }

        true
    }

    fn maybe_horizontal_mouse_warp(&self, event: &CGEvent) -> Option<CGPoint> {
        self.horizontal_mouse_warp.get()?;
        if !self.state.borrow().event_processing_enabled {
            return None;
        }
        let point = CGEvent::location(Some(event));
        let delta = CGEvent::integer_value_field(Some(event), CGEventField::MouseEventDeltaX);
        let target = horizontal_warp_target(&self.warp_screens.borrow(), point, delta)?;
        if let Err(error) = event::warp_mouse(target) {
            warn!(?error, "Horizontal mouse warp failed");
            return None;
        }
        CGEvent::set_location(Some(event), target);
        Some(target)
    }

    #[inline]
    fn should_ignore_session_key_event(&self, event: &CGEvent) -> bool {
        self.taps[HID_TAP].mask.get() != 0
            && CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUnixProcessID)
                == 0
    }

    #[inline]
    fn admit_mouse_move(&self, event: &CGEvent) -> Option<CGPoint> {
        let timestamp = CGEvent::timestamp(Some(event));
        let last_timestamp = self.mouse_move_last_timestamp.get();
        if last_timestamp.is_some_and(|last| {
            timestamp
                .checked_sub(last)
                .is_some_and(|elapsed| elapsed < self.mouse_move_min_interval_ticks.get())
        }) {
            return None;
        }
        self.mouse_move_last_timestamp.set(Some(timestamp));
        Some(CGEvent::location(Some(event)))
    }

    /// Returns whether to forward the key. The caller reports a forwarded key's intent; a
    /// consumed one is reported here, since a command must reach the reactor after its key.
    fn handle_keyboard_event(
        &self,
        event_type: CGEventType,
        event: &CGEvent,
        state: &mut State,
    ) -> bool {
        let key_code_opt = key_code_from_event(event);
        let flags = CGEvent::flags(Some(event));
        state.current_flags = flags;
        if let Some(mut hotkey) = self.overview_hotkey.get() {
            if event_type == CGEventType::KeyUp && hotkey.trigger == key_code_opt {
                hotkey.trigger = None;
            }
            hotkey.flags = flags;
            self.overview_hotkey.set(Some(hotkey));
            self.finish_overview_hotkey();
        }

        if let Some(target) = self.disable_hotkey.borrow().as_ref() {
            if !is_modifier_key(target.key_code) && key_code_opt == Some(target.key_code) {
                match event_type {
                    CGEventType::KeyDown => state.disable_hotkey_key_down = true,
                    CGEventType::KeyUp => state.disable_hotkey_key_down = false,
                    _ => {}
                }
            }
            self.refresh_disable_hotkey_state_for(target, state);
        }

        if event_type == CGEventType::KeyDown {
            let consumed = || self.events_tx.send(Event::KeyboardInput(KeyIntent::Typing));
            let overview_active = self.mission_control_active.get();
            if let Some(key_code) = key_code_opt {
                let hotkey = Hotkey::new(specific_modifiers_from_flags(flags), key_code);
                if overview_active && let Some(command) = self.overview_keys.borrow().get(&hotkey) {
                    consumed();
                    self.send_overview(OverviewEvent::Input(match command {
                        OverviewCommand::ZoomIn => OverviewInput::ZoomStep(1),
                        OverviewCommand::ZoomOut => OverviewInput::ZoomStep(-1),
                        OverviewCommand::ActualSize => OverviewInput::ZoomStep(0),
                        OverviewCommand::FitWorkspace => OverviewInput::FitWorkspace,
                        OverviewCommand::FitAllWorkspaces => OverviewInput::FitAllWorkspaces,
                    }));
                    return false;
                }
                let active_mode = self.active_mode.get();
                let bindings = self.hotkeys.borrow();
                if let Some(commands) = bindings.get(active_mode).and_then(|map| map.get(&hotkey)) {
                    // A held key generates repeated KeyDown events. Hotkeys
                    // are press-triggered, so dispatching those repeats can
                    // execute a command over and over. This is especially
                    // surprising for workspace_auto_back_and_forth, where
                    // each repeat toggles back to the other workspace.
                    let is_repeat = CGEvent::integer_value_field(
                        Some(event),
                        CGEventField::KeyboardEventAutorepeat,
                    ) != 0;
                    if is_repeat {
                        return false;
                    }
                    consumed();
                    if commands.iter().any(|cmd| {
                        matches!(cmd, WmCommand::Wm(wm_controller::WmCmd::ShowMissionControlAll))
                    }) {
                        self.overview_hotkey.set(
                            (self.activate_on_hotkey_release.get()
                                && !self.mission_control_active.get())
                            .then_some(OverviewHotkey { trigger: Some(key_code), flags }),
                        );
                    } else if commands.iter().any(|cmd| {
                        matches!(cmd, WmCommand::Wm(wm_controller::WmCmd::DismissMissionControl))
                    }) {
                        self.overview_hotkey.set(None);
                    }
                    for cmd in commands {
                        if self.mission_control_active.get()
                            && let Some(input) = super::mission_control::Input::from_command(cmd)
                        {
                            self.send_overview(super::mission_control::Event::Input(input));
                            continue;
                        }
                        match cmd {
                            WmCommand::Wm(wm_controller::WmCmd::BindingMode(target)) => {
                                self.transition_binding_mode(target);
                            }
                            WmCommand::ReactorCommand(command) => {
                                self.events_tx.send(Event::Command(command.clone()))
                            }
                            _ => self.wm_sender.send(WmEvent::Command(cmd.clone())),
                        }
                    }
                    return false;
                }
            }
            if overview_active
                && let Some(input) = OverviewInput::from_keycode(
                    CGEvent::integer_value_field(Some(event), CGEventField::KeyboardEventKeycode)
                        as u16,
                    flags,
                )
            {
                consumed();
                if matches!(input, OverviewInput::Dismiss | OverviewInput::Activate) {
                    self.overview_hotkey.set(None);
                }
                self.send_overview(OverviewEvent::Input(input));
                return false;
            }
        }

        true
    }

    fn active_binding_mode(&self) -> String {
        self.binding_mode_specs
            .borrow()
            .get(self.active_mode.get())
            .map(|(name, _)| name.clone())
            .unwrap_or_else(|| "default".into())
    }

    fn notify_binding_mode_changed(&self, previous_mode: String) {
        let mode = self.active_binding_mode();
        if mode != previous_mode {
            self.events_tx.send(Event::BindingModeChanged { mode });
        }
    }

    fn install_binding_specs(&self, specs: BindingModeSpecs) {
        let previous_mode = self.active_binding_mode();
        let indices = specs
            .iter()
            .enumerate()
            .map(|(index, (name, _))| (name.clone(), index))
            .collect();
        *self.binding_mode_specs.borrow_mut() = specs;
        *self.mode_indices.borrow_mut() = indices;
        self.active_mode.set(0);
        self.notify_binding_mode_changed(previous_mode);
        if self.hotkeys_active.get() {
            self.rebuild_binding_maps();
        }
    }

    fn transition_binding_mode(&self, target: &str) {
        if let Some(&index) = self.mode_indices.borrow().get(target) {
            let previous_mode = self.active_binding_mode();
            self.active_mode.set(index);
            self.notify_binding_mode_changed(previous_mode);
        }
    }

    fn rebuild_overview_keys(&self, settings: &MissionControlSettings) {
        let mut bindings = self.overview_keys.borrow_mut();
        bindings.clear();
        if !settings.enabled {
            return;
        }
        for (spec, command) in settings.keymap() {
            let Ok(hotkey) = Hotkey::from_str(spec) else {
                warn!(%spec, "Skipping Overview shortcut that no longer resolves for current keyboard layout");
                continue;
            };
            let modifiers = hotkey.modifiers.expand_to_specific();
            if modifiers
                .iter()
                .any(|&m| bindings.contains_key(&Hotkey::new(m, hotkey.key_code)))
            {
                warn!(%spec, "Skipping overlapping Overview shortcut for current keyboard layout");
                continue;
            }
            bindings
                .extend(modifiers.into_iter().map(|m| (Hotkey::new(m, hotkey.key_code), *command)));
        }
    }

    fn rebuild_binding_maps(&self) {
        let specs = self.binding_mode_specs.borrow();
        let mut maps = Vec::with_capacity(specs.len());
        for (mode, bindings) in specs.iter() {
            let mut map: HashMap<Hotkey, Vec<WmCommand>> = HashMap::default();
            for (spec, command) in bindings {
                let Ok(hotkey) = Hotkey::from_str(spec) else {
                    warn!(%spec, %mode, "Skipping hotkey that no longer resolves for current keyboard layout");
                    continue;
                };
                let mut insert = |hotkey| {
                    let entry = map.entry(hotkey).or_default();
                    if !entry.contains(command) {
                        entry.push(command.clone());
                    }
                };
                if hotkey.modifiers.has_generic_modifiers() {
                    for modifiers in hotkey.modifiers.expand_to_specific() {
                        insert(Hotkey::new(modifiers, hotkey.key_code));
                    }
                } else {
                    insert(hotkey);
                }
            }
            maps.push(map);
        }
        trace!("Updated hotkey maps for current keyboard layout: {}", maps.len());
        *self.hotkeys.borrow_mut() = maps;
    }
}

fn mouse_button(event_type: CGEventType) -> MouseButton {
    match event_type {
        CGEventType::LeftMouseDown | CGEventType::LeftMouseDragged | CGEventType::LeftMouseUp => {
            MouseButton::Left
        }
        _ => MouseButton::Right,
    }
}

/// Classifies a key press for workspace following. Runs in the event tap: no system calls.
pub(crate) fn key_intent(flags: CGEventFlags, key: Option<KeyCode>) -> KeyIntent {
    use KeyCode::*;
    let cmd = flags.contains(CGEventFlags::MaskCommand);
    let switcher = cmd || flags.contains(CGEventFlags::MaskAlternate);
    let ctrl = flags.contains(CGEventFlags::MaskControl);
    match key {
        Some(Escape) => KeyIntent::Typing,
        Some(Tab) if switcher && !ctrl => KeyIntent::Switch { held: true },
        Some(Backquote) if switcher && !ctrl => KeyIntent::Switch { held: false },
        // These only steer a switcher that is already open.
        Some(ArrowLeft | ArrowRight | ArrowUp | ArrowDown | KeyH | KeyQ) if switcher => {
            KeyIntent::SwitcherNav
        }
        Some(Enter | NumpadEnter) => KeyIntent::Submit,
        Some(_) if cmd => KeyIntent::Submit,
        _ => KeyIntent::Typing,
    }
}

fn overview_scroll_delta(delta: CGPoint, flags: CGEventFlags) -> CGPoint {
    if flags.contains(CGEventFlags::MaskShift) {
        CGPoint::new(
            if delta.y.abs() >= delta.x.abs() {
                delta.y
            } else {
                delta.x
            },
            0.0,
        )
    } else {
        delta
    }
}

unsafe extern "C-unwind" fn input_callback(
    proxy: CGEventTapProxy,
    event_type: CGEventType,
    event_ref: core::ptr::NonNull<CGEvent>,
    user_info: *mut std::ffi::c_void,
) -> *mut CGEvent {
    if user_info.is_null() {
        return event_ref.as_ptr();
    }
    let ctx = unsafe { &*(user_info as *const CallbackCtx) };
    let event = unsafe { event_ref.as_ref() };

    // Keep rejected high-frequency mouse events out of catch_unwind and the
    // actor/state path. Edge crossings are checked before sampling so a quick
    // movement cannot stall at the edge.
    let this = unsafe { &*ctx.this };
    // While the HID tap is active it already processes hardware keys (pid == 0)
    // and swallows local hotkeys before macOS session shortcuts see them.
    if ctx.tap_index == KEY_TAP && this.should_ignore_session_key_event(event) {
        return event_ref.as_ptr();
    }
    let mouse_point = if event_type == CGEventType::MouseMoved {
        if event::is_rift_synthetic_event(event) {
            return event_ref.as_ptr();
        }
        let warped = if this.mission_control_active.get() {
            None
        } else {
            this.maybe_horizontal_mouse_warp(event)
        };
        match this.admit_mouse_move(event) {
            Some(point) => Some(warped.unwrap_or(point)),
            None => {
                return event_ref.as_ptr();
            }
        }
    } else {
        None
    };

    let was_holding = this.gesture_filter.borrow().hold_deadline().is_some();
    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        if let Some(point) = mouse_point {
            this.on_mouse_moved(event, point)
        } else {
            this.on_event(event_type, event, Some(proxy))
        }
    }));

    if !was_holding && this.gesture_filter.borrow().hold_deadline().is_some() {
        let _ = ctx.recovery_tx.send(Recovery::NativeGestureHeld);
    }
    match result {
        Ok(true) => event_ref.as_ptr(),
        Ok(false) => core::ptr::null_mut(),
        Err(_) => event_ref.as_ptr(),
    }
}

unsafe extern "C-unwind" fn event_tap_reenabled(user_info: *mut std::ffi::c_void) {
    if user_info.is_null() {
        return;
    }
    let ctx = unsafe { &*(user_info as *const CallbackCtx) };
    if std::panic::catch_unwind(AssertUnwindSafe(|| {
        unsafe { &*ctx.this }.reconcile_after_tap_reenabled()
    }))
    .is_err()
    {
        error!("Panic while reconciling input state after event tap recovery");
    }
}

unsafe extern "C-unwind" fn event_tap_invalidated(user_info: *mut std::ffi::c_void) {
    if user_info.is_null() {
        return;
    }
    let ctx = unsafe { &*(user_info as *const CallbackCtx) };
    let _ = ctx
        .recovery_tx
        .send(Recovery::TapInvalidated(ctx.tap_index, ctx.tap_generation));
}

impl State {
    fn hide_mouse(&mut self) {
        if let Err(e) = event::hide_mouse() {
            warn!("Failed to hide mouse: {e:?}");
        }
        self.hide_count += 1;
    }

    fn show_mouse(&mut self) {
        while self.hide_count > 0 {
            if let Err(e) = event::show_mouse() {
                warn!("Failed to show mouse: {e:?}");
            }
            self.hide_count -= 1;
        }
    }

    fn reconcile_after_event_tap_reenabled(&mut self, flags: CGEventFlags) {
        self.disable_hotkey_key_down = false;
        self.current_flags = flags;
    }

    fn compute_disable_hotkey_active(&self, target: &Hotkey) -> bool {
        hotkey_matches_disable_state(self.current_flags, target, self.disable_hotkey_key_down)
    }
}

/// Single modifiers match while held; combinations reject extra modifiers, including Fn.
/// As with hotkeys, Caps Lock is ignored and either a family or left/right bit counts.
fn mouse_modifier_held(modifier: MouseModifier, flags: CGEventFlags) -> bool {
    match modifier {
        MouseModifier::Fn => flags.contains(CGEventFlags::MaskSecondaryFn),
        MouseModifier::Keys(keys) => {
            let held = modifiers_from_flags(flags);

            if keys.family_count() == 1 {
                held.contains(keys)
            } else {
                held == keys && !flags.contains(CGEventFlags::MaskSecondaryFn)
            }
        }
    }
}

#[inline]
fn mouse_move_sampling_profile(low_power_mode: bool) -> u64 {
    let interval_ns = if low_power_mode {
        MOUSE_MOVE_MIN_INTERVAL_NS_LOW_POWER
    } else {
        MOUSE_MOVE_MIN_INTERVAL_NS_NORMAL
    };
    // HID CGEvent timestamps use Mach ticks, unlike Session timestamps.
    // Convert the interval during configuration, not each hardware event.
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_timebase_info(info: *mut Timebase) -> i32;
    }
    let mut timebase = Timebase { numer: 0, denom: 0 };
    let status = unsafe { mach_timebase_info(&mut timebase) };
    assert!(status == 0 && timebase.numer != 0 && timebase.denom != 0);
    interval_in_ticks(interval_ns, timebase.numer, timebase.denom)
}

const WARP_EDGE_THRESHOLD: f64 = 3.0;
const WARP_LANDING_INSET: f64 = 6.0;

fn sort_warp_screens(screens: &mut [CGRect], direction: Option<HorizontalMouseWarp>) {
    screens.sort_by(|a, b| {
        let order = a
            .origin
            .y
            .total_cmp(&b.origin.y)
            .then_with(|| a.origin.x.total_cmp(&b.origin.x));
        if direction == Some(HorizontalMouseWarp::BottomToTop) {
            order.reverse()
        } else {
            order
        }
    });
}

fn horizontal_warp_target(screens: &[CGRect], point: CGPoint, delta_x: i64) -> Option<CGPoint> {
    if delta_x == 0 {
        return None;
    }
    let index = screens.iter().position(|screen| {
        point.x >= screen.origin.x
            && point.x < screen.origin.x + screen.size.width
            && point.y >= screen.origin.y
            && point.y < screen.origin.y + screen.size.height
    })?;
    let source = screens[index];
    let right = delta_x > 0;
    if right && point.x < source.origin.x + source.size.width - WARP_EDGE_THRESHOLD
        || !right && point.x > source.origin.x + WARP_EDGE_THRESHOLD
    {
        return None;
    }
    let target = *screens.get(if right {
        index.checked_add(1)?
    } else {
        index.checked_sub(1)?
    })?;
    // Keep the same distance from the top; a shorter target has no crossing below its bottom.
    let y = target.origin.y + point.y - source.origin.y;
    if y < target.origin.y || y >= target.origin.y + target.size.height {
        return None;
    }
    // Inset the landing point so a following reverse movement cannot immediately warp back.
    let inset = WARP_LANDING_INSET.min((target.size.width / 2.0).max(0.0));
    Some(CGPoint::new(
        if right {
            target.origin.x + inset
        } else {
            target.origin.x + target.size.width - inset
        },
        y,
    ))
}

fn interval_in_ticks(nanoseconds: u64, numer: u32, denom: u32) -> u64 {
    (nanoseconds * u64::from(denom)).div_ceil(u64::from(numer)).max(1)
}

/// Map `cursor` from its spot in `from` to the same spot in `to`, or `to`'s
/// center when the cursor is not inside `from`.
fn relative_point(cursor: Option<CGPoint>, from: Option<CGRect>, to: CGRect) -> CGPoint {
    use crate::sys::geometry::CGRectExt;
    match (cursor, from) {
        (Some(p), Some(from))
            if from.size.width > 0. && from.size.height > 0. && from.contains(p) =>
        {
            CGPoint::new(
                to.origin.x + (p.x - from.origin.x) / from.size.width * to.size.width,
                to.origin.y + (p.y - from.origin.y) / from.size.height * to.size.height,
            )
        }
        _ => to.mid(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::hotkey::Modifiers;

    fn test_event_source() -> CFRetained<CGEventSource> {
        CGEventSource::new(CGEventSourceStateID::Private).unwrap()
    }

    #[test]
    fn relative_warp_keeps_cursor_spot_or_centers() {
        use objc2_core_foundation::CGSize;
        let from = CGRect::new(CGPoint::new(100., 100.), CGSize::new(200., 100.));
        let to = CGRect::new(CGPoint::new(1000., 0.), CGSize::new(800., 600.));
        let inside = Some(CGPoint::new(150., 175.));
        assert_eq!(relative_point(inside, Some(from), to), CGPoint::new(1200., 450.));
        assert_eq!(relative_point(Some(CGPoint::ZERO), Some(from), to), to.mid());
        assert_eq!(relative_point(inside, None, to), to.mid());
        assert_eq!(relative_point(None, Some(from), to), to.mid());
    }

    #[test]
    fn horizontal_warp_geometry() {
        let rect =
            |x, y, w, h| CGRect::new(CGPoint::new(x, y), objc2_core_foundation::CGSize::new(w, h));
        let top = rect(100.0, 0.0, 100.0, 100.0);
        let middle = rect(-50.0, 100.0, 80.0, 70.0);
        let bottom = rect(300.0, 170.0, 100.0, 100.0);
        let mut screens = vec![bottom, top, middle];
        sort_warp_screens(&mut screens, Some(HorizontalMouseWarp::TopToBottom));
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(198.0, 20.0), 1),
            Some(CGPoint::new(-44.0, 120.0))
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(-49.0, 120.0), -1),
            Some(CGPoint::new(194.0, 20.0))
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(101.0, 20.0), -1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(398.0, 190.0), 1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(101.0, 20.0), 1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(198.0, 20.0), -1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(198.0, 90.0), 1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(-49.0, 120.0), 1),
            None
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(28.0, 120.0), 1),
            Some(CGPoint::new(306.0, 190.0))
        );
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(-44.0, 120.0), -1),
            None
        );
        sort_warp_screens(&mut screens, Some(HorizontalMouseWarp::BottomToTop));
        assert_eq!(
            horizontal_warp_target(&screens, CGPoint::new(398.0, 190.0), 1),
            Some(CGPoint::new(-44.0, 120.0))
        );
    }

    #[test]
    fn hid_mouse_throttle_uses_mach_ticks_instead_of_nanoseconds() {
        let (input, _, _) = input();
        // This Apple Silicon timebase is 125/3 ns per tick. Sixteen milliseconds
        // is 384,000 ticks; interpreting nanoseconds as ticks would delay FFM.
        let interval = interval_in_ticks(MOUSE_MOVE_MIN_INTERVAL_NS_NORMAL, 125, 3);
        assert_eq!(interval, 384_000);
        assert_eq!(
            interval_in_ticks(MOUSE_MOVE_MIN_INTERVAL_NS_LOW_POWER, 125, 3),
            768_000
        );
        assert_eq!(
            interval_in_ticks(MOUSE_MOVE_MIN_INTERVAL_NS_NORMAL, 1, 1),
            16_000_000
        );
        input.mouse_move_min_interval_ticks.set(interval);
        let src = test_event_source();
        let event = CGEvent::new_mouse_event(
            Some(&src),
            CGEventType::MouseMoved,
            CGPoint::new(20.0, 30.0),
            objc2_core_graphics::CGMouseButton::Left,
        )
        .unwrap();
        let start = 1_000_000_000;
        CGEvent::set_timestamp(Some(&event), start);
        assert_eq!(input.admit_mouse_move(&event), Some(CGPoint::new(20.0, 30.0)));
        CGEvent::set_timestamp(Some(&event), start + interval - 1);
        assert!(input.admit_mouse_move(&event).is_none());
        // Moving elsewhere does not bypass the time-based sample gate.
        CGEvent::set_location(Some(&event), CGPoint::new(150.0, 30.0));
        assert!(input.admit_mouse_move(&event).is_none());
        CGEvent::set_timestamp(Some(&event), start + interval);
        assert_eq!(input.admit_mouse_move(&event), Some(CGPoint::new(150.0, 30.0)));
        // An older timestamp (e.g. switching event sources) resets the gate
        // rather than rejecting hardware input until the old clock catches up.
        CGEvent::set_timestamp(Some(&event), start - interval);
        assert!(input.admit_mouse_move(&event).is_some());
        CGEvent::set_timestamp(Some(&event), start - 1);
        assert!(input.admit_mouse_move(&event).is_none());
        CGEvent::set_timestamp(Some(&event), start);
        assert!(input.admit_mouse_move(&event).is_some());
    }

    #[test]
    fn overview_right_drag_pans_without_native_drag() {
        let (input, mut wm_rx, mut native_rx) = input();
        let (tx, mut rx) = actor::channel();
        *input.mission_control_tx.borrow_mut() = Some(tx);
        input.mission_control_active.set(true);
        let src = test_event_source();
        let event = CGEvent::new_mouse_event(
            Some(&src),
            CGEventType::RightMouseDragged,
            CGPoint::new(30.0, 40.0),
            objc2_core_graphics::CGMouseButton::Right,
        )
        .unwrap();
        CGEvent::set_location(Some(&event), CGPoint::new(30.0, 40.0));
        CGEvent::set_integer_value_field(Some(&event), CGEventField::MouseEventDeltaX, 25);
        for ty in [
            CGEventType::RightMouseDown,
            CGEventType::RightMouseDragged,
            CGEventType::RightMouseUp,
        ] {
            if ty != CGEventType::RightMouseDown {
                CGEvent::set_location(Some(&event), CGPoint::new(1200., 40.));
            }
            assert_eq!(
                input.on_event(ty, &event, None),
                ty == CGEventType::RightMouseDragged
            );
            if ty == CGEventType::RightMouseDragged {
                assert_eq!(CGEvent::r#type(Some(&event)), CGEventType::MouseMoved);
            }
        }
        use super::super::mission_control::{Event as OverviewEvent, Input as OverviewInput};
        for expected in [0, 1, 2] {
            let OverviewEvent::Input(input) = rx.try_recv().unwrap().1 else {
                panic!("pan input");
            };
            let point = match (expected, input) {
                (0, OverviewInput::BeginPan(p))
                | (1, OverviewInput::Pan(p))
                | (2, OverviewInput::EndPan(p)) => p,
                other => panic!("pan lost its native phase: {other:?}"),
            };
            // Native pointer position, rather than the unrelated raw device delta.
            assert_eq!(point, CGPoint::new(if expected == 0 { 30. } else { 1200. }, 40.));
        }
        // Releasing outside the host ends capture; subsequent scrolling belongs to that desktop.
        assert!(input.on_event(CGEventType::ScrollWheel, &event, None));
        assert!(rx.try_recv().is_err());
        assert!(native_rx.try_recv().is_err());
        assert!(wm_rx.try_recv().is_err());
    }

    #[test]
    fn overview_consumes_scroll_and_routes_point_deltas() {
        let (input, _, _) = input();
        let (tx, mut rx) = actor::channel();
        *input.mission_control_tx.borrow_mut() = Some(tx);
        input.state.borrow_mut().gesture_settings.mission_control = Some(Default::default());
        let before = input.desired_masks();
        input.mission_control_active.set(true);
        assert_eq!(before, input.desired_masks());
        let src = test_event_source();
        let event = CGEvent::new_scroll_wheel_event2(
            Some(&src),
            objc2_core_graphics::CGScrollEventUnit::Pixel,
            2,
            -60,
            12,
            0,
        )
        .unwrap();
        CGEvent::set_flags(Some(&event), CGEventFlags::empty());
        CGEvent::set_location(Some(&event), CGPoint::new(30.0, 40.0));
        assert!(!input.on_event(CGEventType::ScrollWheel, &event, None));
        let (
            _,
            super::super::mission_control::Event::Input(
                super::super::mission_control::Input::Scroll { point, delta },
            ),
        ) = rx.try_recv().unwrap()
        else {
            panic!("expected Overview scroll")
        };
        assert_eq!(point, CGPoint::new(30.0, 40.0));
        assert_eq!(delta, CGPoint::new(12.0, -60.0));
        for flags in [CGEventFlags::MaskCommand, CGEventFlags::MaskControl] {
            CGEvent::set_flags(Some(&event), flags);
            assert!(!input.on_event(CGEventType::ScrollWheel, &event, None));
            assert!(
                matches!(rx.try_recv().unwrap().1,super::super::mission_control::Event::Input(super::super::mission_control::Input::Zoom{point,delta}) if point==CGPoint::new(30.,40.) && delta==CGPoint::new(12.,-60.))
            );
        }
        CGEvent::set_flags(Some(&event), CGEventFlags::empty());
        input.mission_control_active.set(false);
        assert!(input.on_event(CGEventType::ScrollWheel, &event, None));
        input.mission_control_active.set(true);
        *input.gesture_control.ownership_guard() = gesture::Ownership::claimed_vertical();
        let send = |x, phase, momentum| {
            let set = |field, value| CGEvent::set_integer_value_field(Some(&event), field, value);
            CGEvent::set_location(Some(&event), CGPoint::new(x, 40.));
            set(CGEventField::ScrollWheelEventScrollPhase, phase);
            set(CGEventField::ScrollWheelEventMomentumPhase, momentum);
            input.on_event(CGEventType::ScrollWheel, &event, None)
        };
        // The claim holds through lift, momentum, and the pointer crossing the host edge.
        assert_eq!([send(1200., 1, 0), send(30., 2, 0)], [false; 2]);
        input.gesture_control.ownership_guard().clear_stroke();
        assert_eq!([send(30., 4, 0), send(30., 0, 1), send(1200., 0, 2)], [false; 3]);
        input.mission_control_active.set(false);
        assert_eq!([send(30., 0, 3), send(30., 1, 0)], [false, true]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn permission_changes_suspend_recovery_until_revalidated() {
        let (input, _, _) = input();
        let (tx, _) = tokio::sync::mpsc::unbounded_channel();
        let [hid_mask, key_mask] = input.desired_masks();
        assert_ne!(hid_mask, 0);
        assert_ne!(key_mask, 0);
        assert_eq!(hid_mask & key_mask, key_mask);
        input.taps[HID_TAP].mask.set(hid_mask);
        input.taps[KEY_TAP].mask.set(key_mask);
        input.on_request(Request::AccessibilityChanged, &tx);
        // A slow or stalled permission check must leave ordinary typing alone.
        assert_eq!(
            [
                input.taps[HID_TAP].mask.get(),
                input.taps[KEY_TAP].mask.get()
            ],
            [0, 0]
        );
        assert_eq!(input.desired_masks(), [0, 0]);
        input.rebuild_event_tap_mask_if_needed(&tx);
        assert_eq!(
            [
                input.taps[HID_TAP].mask.get(),
                input.taps[KEY_TAP].mask.get()
            ],
            [0, 0]
        );

        input.on_request(Request::AccessibilityChanged, &tx);
        assert_eq!(input.tap_access.get(), TapAccess::CheckAgain);
        input.access_checked(true, &tx);
        assert_eq!(input.tap_access.get(), TapAccess::Checking);
        assert_eq!(
            [
                input.taps[HID_TAP].mask.get(),
                input.taps[KEY_TAP].mask.get()
            ],
            [0, 0]
        );
        assert_eq!(input.desired_masks(), [0, 0]);
        input.access_checked(false, &tx);
        assert_eq!(input.tap_access.get(), TapAccess::Denied);
        assert_eq!(
            [
                input.taps[HID_TAP].mask.get(),
                input.taps[KEY_TAP].mask.get()
            ],
            [0, 0]
        );
        assert_eq!(input.desired_masks(), [0, 0]);
    }

    fn input() -> (Input, actor::Receiver<WmEvent>, actor::Receiver<Event>) {
        let (events_tx, events_rx) = actor::channel();
        let (_, requests_rx) = actor::channel();
        let (wm_tx, wm_rx) = actor::channel();
        let (mc_tx, _) = actor::channel();
        let mut config = Config::default();
        config.settings.gestures.enabled = false;
        config.settings.layout.scrolling.gestures.enabled = false;
        config.settings.focus_follows_mouse = false;
        config.settings.focus_follows_mouse_disable_hotkey = None;
        config.settings.mouse_hides_on_focus = false;
        let input = Input::new(
            config,
            events_tx,
            requests_rx,
            wm_tx,
            Some(mc_tx),
            Arc::default(),
        );
        input.mission_control_bounds.borrow_mut().push(CGRect::new(
            CGPoint::ZERO,
            objc2_core_foundation::CGSize::new(1000., 1000.),
        ));
        (input, wm_rx, events_rx)
    }

    #[test]
    fn mask_tracks_mouse_feature_enablement() {
        let (input, _, _) = input();
        assert!(input.hotkeys.borrow().is_empty());
        let keyboard_mask = 1u64 << CGEventType::KeyDown.0;
        let stable_release_mask = (1u64 << CGEventType::LeftMouseDown.0)
            | (1u64 << CGEventType::LeftMouseUp.0)
            | (1u64 << CGEventType::RightMouseUp.0);
        let native_drag_mask = 1u64 << CGEventType::LeftMouseDragged.0;
        assert_eq!(input.desired_masks(), [
            keyboard_mask | stable_release_mask | native_drag_mask,
            keyboard_mask
        ]);
        input.state.borrow_mut().mouse_features_enabled = false;
        input.state.borrow_mut().event_processing_enabled = true;
        assert_eq!(
            input.desired_masks()[HID_TAP],
            keyboard_mask | stable_release_mask
        );
        input.state.borrow_mut().focus_follows_mouse_config_enabled = true;
        assert_eq!(
            input.desired_masks()[HID_TAP],
            keyboard_mask | stable_release_mask | (1u64 << CGEventType::MouseMoved.0)
        );
        input.state.borrow_mut().mouse_settings.action2 = MouseAction::Move;
        input.state.borrow_mut().mouse_features_enabled = true;
        let mouse_mask = input.desired_masks()[HID_TAP];
        assert_ne!(mouse_mask & (1u64 << CGEventType::LeftMouseDown.0), 0);
        assert_ne!(mouse_mask & (1u64 << CGEventType::RightMouseDown.0), 0);
        assert_ne!(mouse_mask & (1u64 << CGEventType::LeftMouseDragged.0), 0);
        assert_ne!(mouse_mask & (1u64 << CGEventType::RightMouseDragged.0), 0);
        input.state.borrow_mut().mouse_settings.action2 = MouseAction::None;
        let left_only_mask = input.desired_masks()[HID_TAP];
        assert_ne!(left_only_mask & (1u64 << CGEventType::LeftMouseDown.0), 0);
        assert_eq!(left_only_mask & (1u64 << CGEventType::RightMouseDown.0), 0);
        assert_eq!(left_only_mask & (1u64 << CGEventType::RightMouseDragged.0), 0);
        input.state.borrow_mut().focus_follows_mouse_config_enabled = false;
        input.state.borrow_mut().mouse_features_enabled = false;
        input.mission_control_active.set(true);
        let [hid_mask, key_mask] = input.desired_masks();
        assert_ne!(hid_mask & (1u64 << CGEventType::ScrollWheel.0), 0);
        assert_ne!(hid_mask & (1u64 << CGEventType::RightMouseDown.0), 0);
        assert_ne!(hid_mask & (1u64 << CGEventType::LeftMouseDragged.0), 0);
        assert_ne!(hid_mask & (1u64 << CGEventType::KeyDown.0), 0);
        assert_eq!(hid_mask & (1u64 << CGEventType::KeyUp.0), 0);
        assert_eq!(key_mask, keyboard_mask);
        input.mission_control_active.set(false);
        *input.disable_hotkey.borrow_mut() = Some(Hotkey::new(Modifiers::empty(), KeyCode::KeyA));
        assert_ne!(
            input.desired_masks()[KEY_TAP] & (1u64 << CGEventType::KeyUp.0),
            0
        );
        assert_ne!(
            input.desired_masks()[KEY_TAP] & (1u64 << CGEventType::FlagsChanged.0),
            0
        );
        *input.disable_hotkey.borrow_mut() =
            Some(Hotkey::new(Modifiers::empty(), KeyCode::ShiftLeft));
        assert_eq!(
            input.desired_masks()[KEY_TAP] & (1u64 << CGEventType::KeyUp.0),
            0
        );
        assert_ne!(
            input.desired_masks()[KEY_TAP] & (1u64 << CGEventType::FlagsChanged.0),
            0
        );
        *input.disable_hotkey.borrow_mut() = None;
        assert_eq!(
            input.desired_masks()[KEY_TAP] & (1u64 << CGEventType::FlagsChanged.0),
            0
        );

        let (recovery_tx, _) = tokio::sync::mpsc::unbounded_channel();
        // Going off-console suspends the HID tap while keeping the session key tap eligible.
        input.on_request(Request::SetSessionOnConsole(false), &recovery_tx);
        assert_eq!(input.desired_masks(), [0, keyboard_mask]);
        input.on_request(Request::SetSessionOnConsole(true), &recovery_tx);
        assert_eq!(input.tap_access.get(), TapAccess::Checking);
        assert_eq!(input.desired_masks(), [0, 0]);
    }

    #[test]
    fn remote_style_modifiers_dispatch_without_side_bits_or_flags_changed() {
        let (input, mut wm_rx, _) = input();
        let config = Config::parse(
            r#"
                [settings]
                [keys]
                "Alt + H" = "reload_config"
                "Ctrl + J" = "reload_config"
            "#,
        )
        .unwrap();
        input.install_binding_specs(config.binding_mode_specs);
        input.hotkeys_active.set(true);
        input.rebuild_binding_maps();
        assert_eq!(
            input.desired_masks()[KEY_TAP] & (1u64 << CGEventType::FlagsChanged.0),
            0
        );

        let src = test_event_source();
        for (code, flags) in [
            (4, CGEventFlags::MaskAlternate),
            (38, CGEventFlags::MaskControl),
        ] {
            let key = CGEvent::new_keyboard_event(Some(&src), code, true).unwrap();
            CGEvent::set_flags(Some(&key), flags);
            assert!(!input.on_event(CGEventType::KeyDown, &key, None));
            assert!(matches!(
                wm_rx.try_recv().unwrap().1,
                WmEvent::Command(WmCommand::Wm(wm_controller::WmCmd::ReloadConfig))
            ));
            // Clearing flags without a FlagsChanged event leaves no stale modifier state.
            CGEvent::set_flags(Some(&key), CGEventFlags::empty());
            assert!(input.on_event(CGEventType::KeyDown, &key, None));
            assert!(wm_rx.try_recv().is_err());
        }

        // Session key tap skips hardware events (pid == 0) while HID tap is active,
        // accepts injected remote events (pid != 0), and accepts all events off-console.
        let event = CGEvent::new_keyboard_event(Some(&src), 4, true).unwrap();
        input.taps[HID_TAP].mask.set(input.desired_masks()[HID_TAP]);
        CGEvent::set_integer_value_field(Some(&event), CGEventField::EventSourceUnixProcessID, 0);
        assert!(input.should_ignore_session_key_event(&event));
        CGEvent::set_integer_value_field(Some(&event), CGEventField::EventSourceUnixProcessID, 42);
        assert!(!input.should_ignore_session_key_event(&event));
        input.taps[HID_TAP].mask.set(0);
        CGEvent::set_integer_value_field(Some(&event), CGEventField::EventSourceUnixProcessID, 0);
        assert!(!input.should_ignore_session_key_event(&event));
    }

    #[test]
    fn overview_hotkey_release_activates_once_after_all_keys_and_open_acknowledgement() {
        use super::super::mission_control::{Event as OverviewEvent, Input as OverviewInput};
        let cases = [
            (false, false, false, true),
            (true, false, false, true),
            (true, false, true, true),
            (true, true, false, true),
            (true, false, false, false),
        ];
        for (enabled, release_before_open, modifiers_first, modified) in cases {
            let mut config = Config::default();
            config.settings.ui.mission_control.activate_on_hotkey_release = enabled;
            config.settings.gestures.enabled = false;
            config.settings.layout.scrolling.gestures.enabled = false;
            config.settings.focus_follows_mouse = false;
            config.settings.focus_follows_mouse_disable_hotkey = None;
            config.settings.mouse_hides_on_focus = false;
            let (events, _) = actor::channel();
            let (_, requests) = actor::channel();
            let (wm, mut wm_rx) = actor::channel();
            let (overview, mut overview_rx) = actor::channel();
            config.binding_mode_specs = vec![("default".into(), vec![(
                if modified {
                    "Alt + Ctrl + A".into()
                } else {
                    "A".into()
                },
                WmCommand::Wm(wm_controller::WmCmd::ShowMissionControlAll),
            )])];
            let input = Input::new(config, events, requests, wm, Some(overview), Arc::default());
            input.hotkeys_active.set(true);
            input.rebuild_binding_maps();
            assert_eq!(
                input.desired_masks()[HID_TAP] & (1u64 << CGEventType::KeyUp.0) != 0,
                enabled
            );
            let flags = if modified {
                CGEventFlags::MaskAlternate | CGEventFlags::MaskControl
            } else {
                CGEventFlags::empty()
            };
            let src = test_event_source();
            let key = CGEvent::new_keyboard_event(Some(&src), 0, true).unwrap();
            CGEvent::set_flags(Some(&key), flags);
            assert!(!input.on_event(CGEventType::KeyDown, &key, None));
            assert!(matches!(
                wm_rx.try_recv().unwrap().1,
                WmEvent::Command(WmCommand::Wm(wm_controller::WmCmd::ShowMissionControlAll))
            ));
            assert!(overview_rx.try_recv().is_err());
            let (recovery, _) = tokio::sync::mpsc::unbounded_channel();
            if !release_before_open {
                input.on_request(Request::SetMissionControlActive(true, Vec::new()), &recovery);
            }
            // Caps Lock is not a held modifier and must not prevent activation.
            let caps = CGEventFlags::MaskAlphaShift;
            let modifier = CGEvent::new_keyboard_event(Some(&src), 58, false).unwrap();
            if modified && modifiers_first {
                CGEvent::set_flags(Some(&modifier), CGEventFlags::MaskControl | caps);
                input.on_event(CGEventType::FlagsChanged, &modifier, None);
                assert!(overview_rx.try_recv().is_err());
                CGEvent::set_flags(Some(&modifier), caps);
                input.on_event(CGEventType::FlagsChanged, &modifier, None);
                assert!(overview_rx.try_recv().is_err());
            }
            CGEvent::set_flags(
                Some(&key),
                if modified && !modifiers_first {
                    flags | caps
                } else {
                    caps
                },
            );
            input.on_event(CGEventType::KeyUp, &key, None);
            if modified && !modifiers_first {
                assert!(overview_rx.try_recv().is_err());
                CGEvent::set_flags(Some(&modifier), CGEventFlags::MaskControl | caps);
                input.on_event(CGEventType::FlagsChanged, &modifier, None);
                assert!(overview_rx.try_recv().is_err());
                CGEvent::set_flags(Some(&modifier), caps);
                input.on_event(CGEventType::FlagsChanged, &modifier, None);
            }
            if release_before_open {
                assert!(overview_rx.try_recv().is_err());
                input.on_request(Request::SetMissionControlActive(true, Vec::new()), &recovery);
            }
            if enabled {
                assert!(matches!(
                    overview_rx
                        .try_recv()
                        .expect("released overview hotkey must activate its selection")
                        .1,
                    OverviewEvent::Input(OverviewInput::Activate)
                ));
            }
            assert!(overview_rx.try_recv().is_err());
            input.on_event(CGEventType::KeyUp, &key, None);
            input.on_event(CGEventType::FlagsChanged, &modifier, None);
            assert!(
                overview_rx.try_recv().is_err(),
                "activation must happen at most once"
            );
        }
    }

    #[test]
    fn overview_shortcuts_override_global_bindings_only_while_open() {
        use super::super::mission_control::{Event as OverviewEvent, Input as OverviewInput};
        let (input, mut wm_rx, _) = input();
        let (overview, mut rx) = actor::channel();
        *input.mission_control_tx.borrow_mut() = Some(overview);
        let (recovery, _) = tokio::sync::mpsc::unbounded_channel();
        let config = |enabled, keymap: &str| {
            Config::parse(&format!(
                "[keys]\nF2 = \"show_mission_control_all\"\n[settings.ui.mission_control]\nenabled = {enabled}\n{keymap}"
            )).unwrap()
        };
        let section = "[settings.ui.mission_control.keys]\n";
        let initial = config(true, &format!("{section}F2 = \"fit_workspace\""));
        let overview_settings = initial.settings.ui.mission_control.clone();
        input.on_request(Request::ConfigUpdated(Arc::new(initial)), &recovery);
        input.on_request(Request::EnableHotkeys, &recovery);
        let src = test_event_source();
        let key = |code| {
            let event = CGEvent::new_keyboard_event(Some(&src), code, true).unwrap();
            CGEvent::set_flags(Some(&event), CGEventFlags::empty());
            input.on_event(CGEventType::KeyDown, &event, None)
        };
        let global = |event| {
            assert!(matches!(
                event,
                WmEvent::Command(WmCommand::Wm(wm_controller::WmCmd::ShowMissionControlAll))
            ))
        };
        assert!(!key(120));
        global(wm_rx.try_recv().unwrap().1);
        assert!(rx.try_recv().is_err());

        input.on_request(Request::SetMissionControlActive(true, vec![]), &recovery);
        input.on_request(Request::KeyboardLayoutChanged(overview_settings), &recovery);
        assert!(!key(120));
        assert!(matches!(
            rx.try_recv().unwrap().1,
            OverviewEvent::Input(OverviewInput::FitWorkspace)
        ));
        assert!(wm_rx.try_recv().is_err());

        input.on_request(
            Request::ConfigUpdated(Arc::new(config(
                true,
                &format!("{section}F3 = \"fit_all_workspaces\""),
            ))),
            &recovery,
        );
        assert!(!key(99));
        assert!(matches!(
            rx.try_recv().unwrap().1,
            OverviewEvent::Input(OverviewInput::FitAllWorkspaces)
        ));
        assert!(!key(120));
        global(wm_rx.try_recv().unwrap().1);
        assert!(rx.try_recv().is_err());

        input.on_request(
            Request::ConfigUpdated(Arc::new(config(true, section))),
            &recovery,
        );
        assert!(key(99));
        assert!(key(24), "an empty map disables the former built-in zoom key");
        assert!(rx.try_recv().is_err());

        input.on_request(
            Request::ConfigUpdated(Arc::new(config(
                false,
                &format!("{section}F3 = \"fit_all_workspaces\""),
            ))),
            &recovery,
        );
        assert!(key(99));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn configured_overview_actions_use_selected_mode_without_desktop_dispatch() {
        use super::super::mission_control::{Event as OverviewEvent, Input as OverviewInput};
        use crate::common::config::WorkspaceSelector;
        use crate::layout_engine::{Direction, LayoutCommand};
        let commands = [
            WmCommand::ReactorCommand(super::super::reactor::Command::Layout(
                LayoutCommand::MoveFocus(Direction::Left),
            )),
            WmCommand::ReactorCommand(super::super::reactor::Command::Layout(
                LayoutCommand::MoveNode(Direction::Right),
            )),
            WmCommand::Wm(wm_controller::WmCmd::MoveWindowToWorkspace(
                WorkspaceSelector::Index(1),
            )),
            WmCommand::Wm(wm_controller::WmCmd::SwitchToWorkspace(
                WorkspaceSelector::Index(1),
            )),
        ];
        for (index, command) in commands.into_iter().enumerate() {
            let (input, mut wm_rx, mut events_rx) = input();
            let (overview, mut rx) = actor::channel();
            *input.mission_control_tx.borrow_mut() = Some(overview);
            input.mission_control_active.set(true);
            input.hotkeys_active.set(true);
            input.active_mode.set(1);
            *input.hotkeys.borrow_mut() = vec![
                HashMap::default(),
                HashMap::from_iter([(Hotkey::new(Modifiers::ALT_LEFT, KeyCode::KeyA), vec![
                    command,
                ])]),
            ];
            let src = test_event_source();
            let key = CGEvent::new_keyboard_event(Some(&src), 0, true).unwrap();
            CGEvent::set_flags(Some(&key), CGEventFlags::MaskAlternate);
            assert!(!input.on_event(CGEventType::KeyDown, &key, None));
            match (index, rx.try_recv().unwrap().1) {
                (0, OverviewEvent::Input(OverviewInput::Left))
                | (1, OverviewEvent::Input(OverviewInput::MoveNode(Direction::Right)))
                | (
                    2,
                    OverviewEvent::Input(OverviewInput::MoveToWorkspace(
                        WorkspaceSelector::Index(1),
                        false,
                    )),
                )
                | (
                    3,
                    OverviewEvent::Input(OverviewInput::SwitchWorkspace(WorkspaceSelector::Index(
                        1,
                    ))),
                ) => {}
                unexpected => panic!("unexpected overview action: {unexpected:?}"),
            }
            assert!(wm_rx.try_recv().is_err());
            assert!(matches!(
                events_rx.try_recv().unwrap().1,
                Event::KeyboardInput(KeyIntent::Typing)
            ));
            assert!(events_rx.try_recv().is_err());
        }
    }

    #[test]
    fn key_intent_classifies_app_switches() {
        use KeyCode::*;
        const NONE: CGEventFlags = CGEventFlags(0);
        const CMD: CGEventFlags = CGEventFlags::MaskCommand;
        const OPT: CGEventFlags = CGEventFlags::MaskAlternate;
        const CTRL: CGEventFlags = CGEventFlags::MaskControl;
        const HELD: KeyIntent = KeyIntent::Switch { held: true };
        const TAP: KeyIntent = KeyIntent::Switch { held: false };
        for (keys, any_of, expected) in [
            (&[Tab][..], &[CMD, OPT, CMD | CGEventFlags::MaskShift][..], HELD),
            (&[Backquote], &[CMD, OPT], TAP),
            (
                &[ArrowLeft, ArrowRight, ArrowUp, ArrowDown, KeyH, KeyQ],
                &[CMD, OPT],
                KeyIntent::SwitcherNav,
            ),
            (&[Enter, NumpadEnter], &[NONE, CMD, OPT], KeyIntent::Submit),
            (&[Digit1, KeyC, Space], &[CMD], KeyIntent::Submit),
            (&[Escape], &[NONE, CMD, OPT], KeyIntent::Typing),
            (&[KeyA, Space], &[NONE, OPT, CTRL], KeyIntent::Typing),
            (&[Tab, Backquote], &[NONE, CTRL, CTRL | OPT], KeyIntent::Typing),
            (&[ArrowLeft, KeyH, KeyQ], &[NONE, CTRL], KeyIntent::Typing),
        ] {
            for &key in keys {
                for &flags in any_of {
                    assert_eq!(key_intent(flags, Some(key)), expected, "{flags:?} {key:?}");
                }
            }
        }
        assert_eq!(key_intent(CMD, None), KeyIntent::Typing);
    }

    #[test]
    fn hotkeys_report_their_key_before_their_command() {
        use super::super::reactor::{Command, ReactorCommand};
        let (input, mut wm_rx, mut events_rx) = input();
        input.hotkeys_active.set(true);
        let exec = wm_controller::WmCmd::Exec(wm_controller::ExecCmd::String("true".into()));
        *input.hotkeys.borrow_mut() = vec![HashMap::from_iter([
            (Hotkey::new(Modifiers::ALT_LEFT, KeyCode::KeyA), vec![
                WmCommand::ReactorCommand(Command::Reactor(ReactorCommand::Debug)),
            ]),
            (Hotkey::new(Modifiers::META_LEFT, KeyCode::KeyA), vec![
                WmCommand::Wm(exec),
            ]),
        ])];
        let src = test_event_source();
        let mut press = |flags, repeat| {
            let key = CGEvent::new_keyboard_event(Some(&src), 0, true).unwrap();
            CGEvent::set_flags(Some(&key), flags);
            CGEvent::set_integer_value_field(
                Some(&key),
                CGEventField::KeyboardEventAutorepeat,
                repeat,
            );
            assert!(!input.on_event(CGEventType::KeyDown, &key, None));
            std::iter::from_fn(|| events_rx.try_recv().ok().map(|(_, event)| event))
                .collect::<Vec<_>>()
        };
        // Nothing may follow a command: it would undo what the command set.
        assert!(matches!(press(CGEventFlags::MaskAlternate, 0)[..], [
            Event::KeyboardInput(KeyIntent::Typing),
            Event::Command(Command::Reactor(ReactorCommand::Debug)),
        ]));
        assert!(matches!(press(CGEventFlags::MaskCommand, 0)[..], [
            Event::KeyboardInput(KeyIntent::Typing)
        ]));
        assert!(matches!(
            wm_rx.try_recv().unwrap().1,
            WmEvent::Command(WmCommand::Wm(wm_controller::WmCmd::Exec(_)))
        ));
        // A repeat must not discard the switch that running the command requested.
        assert!(press(CGEventFlags::MaskCommand, 1).is_empty());
    }

    #[test]
    fn focus_input_accompanies_switches_and_carries_click_location() {
        let (input, _wm_rx, mut events_rx) = input();
        let src = test_event_source();
        // macOS key codes: Tab, Space, C.
        for (code, flags, intent, focuses) in [
            (
                48,
                CGEventFlags::MaskCommand,
                KeyIntent::Switch { held: true },
                true,
            ),
            (
                48,
                CGEventFlags::MaskAlternate,
                KeyIntent::Switch { held: true },
                true,
            ),
            (49, CGEventFlags::MaskCommand, KeyIntent::Submit, true),
            (8, CGEventFlags::MaskCommand, KeyIntent::Submit, false),
        ] {
            let key = CGEvent::new_keyboard_event(Some(&src), code, true).unwrap();
            CGEvent::set_flags(Some(&key), flags);
            assert!(input.on_event(CGEventType::KeyDown, &key, None));
            let event = events_rx.try_recv().unwrap().1;
            assert!(matches!(event, Event::KeyboardInput(actual) if actual == intent));
            if focuses {
                assert!(matches!(
                    events_rx.try_recv().unwrap().1,
                    Event::FocusInput(None)
                ));
            }
            assert!(events_rx.try_recv().is_err());
        }
        let point = CGPoint::new(30., 40.);
        let button = objc2_core_graphics::CGMouseButton::Left;
        let down = CGEvent::new_mouse_event(Some(&src), CGEventType::LeftMouseDown, point, button)
            .unwrap();
        assert!(input.on_event(CGEventType::LeftMouseDown, &down, None));
        let event = events_rx.try_recv().unwrap().1;
        assert!(matches!(event, Event::FocusInput(Some((_, at))) if at == point));
    }

    #[test]
    fn hotkeys_suppress_repeats_but_do_not_intercept_rift_synthetic_keys() {
        let (input, mut wm_rx, _) = input();
        input.hotkeys_active.set(true);
        input.rebuild_binding_maps();
        input
            .hotkeys
            .borrow_mut()
            .get_mut(0)
            .unwrap()
            .insert(Hotkey::new(Modifiers::empty(), KeyCode::KeyA), vec![
                WmCommand::Wm(wm_controller::WmCmd::ReloadConfig),
            ]);
        let src = test_event_source();
        let event = CGEvent::new_keyboard_event(Some(&src), 0, true).unwrap();
        CGEvent::set_flags(Some(&event), CGEventFlags::empty());
        assert!(!input.on_event(CGEventType::KeyDown, &event, None));
        assert!(wm_rx.try_recv().unwrap().0.is_none());
        CGEvent::set_integer_value_field(Some(&event), CGEventField::KeyboardEventAutorepeat, 1);
        assert!(!input.on_event(CGEventType::KeyDown, &event, None));
        assert!(wm_rx.try_recv().is_err());
        CGEvent::set_integer_value_field(
            Some(&event),
            CGEventField::EventSourceUserData,
            0x5249_4654,
        );
        assert!(input.on_event(CGEventType::KeyDown, &event, None));
        assert!(wm_rx.try_recv().is_err());
    }

    #[test]
    fn active_mode_replacement_unbinds_default_keys_and_mode_switches_are_immediate() {
        let (input, mut wm_rx, _) = input();
        let config = Config::parse(
            r#"
                [settings]
                [keys]
                "A" = "reload_config"
                "B" = { binding_mode = "resize" }
                [binding_modes.resize]
                "Escape" = { binding_mode = "default" }
            "#,
        )
        .unwrap();
        input.install_binding_specs(config.binding_mode_specs);
        input.hotkeys_active.set(true);
        input.rebuild_binding_maps();

        let src = test_event_source();
        let b = CGEvent::new_keyboard_event(Some(&src), 11, true).unwrap();
        CGEvent::set_flags(Some(&b), CGEventFlags::empty());
        assert!(!input.on_event(CGEventType::KeyDown, &b, None));
        assert_eq!(input.active_mode.get(), 1);

        let a = CGEvent::new_keyboard_event(Some(&src), 0, true).unwrap();
        CGEvent::set_flags(Some(&a), CGEventFlags::empty());
        assert!(input.on_event(CGEventType::KeyDown, &a, None));
        assert!(wm_rx.try_recv().is_err());

        CGEvent::set_integer_value_field(Some(&b), CGEventField::KeyboardEventAutorepeat, 1);
        assert!(input.on_event(CGEventType::KeyDown, &b, None));
        assert_eq!(input.active_mode.get(), 1);

        let escape = CGEvent::new_keyboard_event(Some(&src), 53, true).unwrap();
        CGEvent::set_flags(Some(&escape), CGEventFlags::empty());
        assert!(!input.on_event(CGEventType::KeyDown, &escape, None));
        assert_eq!(input.active_mode.get(), 0);

        assert!(!input.on_event(CGEventType::KeyDown, &a, None));
        assert!(matches!(
            wm_rx.try_recv().unwrap().1,
            WmEvent::Command(WmCommand::Wm(wm_controller::WmCmd::ReloadConfig))
        ));
        assert!(wm_rx.try_recv().is_err());
    }

    #[test]
    fn generic_modifiers_expand_inside_each_mode_and_replacement_resets_to_default() {
        let (input, _, _) = input();
        let specs = vec![
            ("default".into(), vec![(
                "Ctrl + A".into(),
                WmCommand::Wm(wm_controller::WmCmd::ReloadConfig),
            )]),
            ("other".into(), vec![(
                "Alt + B".into(),
                WmCommand::Wm(wm_controller::WmCmd::ReloadConfig),
            )]),
        ];
        input.install_binding_specs(specs.clone());
        input.hotkeys_active.set(true);
        input.rebuild_binding_maps();
        input.active_mode.set(1);
        input.install_binding_specs(specs);
        assert_eq!(input.active_mode.get(), 0);
        let maps = input.hotkeys.borrow();
        assert!(maps[0].keys().any(|key| {
            key.key_code == KeyCode::KeyA && !key.modifiers.has_generic_modifiers()
        }));
        assert!(maps[1].keys().any(|key| {
            key.key_code == KeyCode::KeyB && !key.modifiers.has_generic_modifiers()
        }));
    }

    #[test]
    fn non_owning_release_does_not_clear_the_captured_button() {
        let (input, _, mut events_rx) = input();
        {
            let mut state = input.state.borrow_mut();
            state.mouse_features_enabled = true;
            state.captured_button = Some(crate::actor::drag::MouseButton::Left);
        }
        let src = test_event_source();
        let right_up = CGEvent::new_mouse_event(
            Some(&src),
            CGEventType::RightMouseUp,
            CGPoint::new(20.0, 30.0),
            objc2_core_graphics::CGMouseButton::Right,
        )
        .unwrap();
        assert!(input.on_event(CGEventType::RightMouseUp, &right_up, None));
        assert_eq!(
            input.state.borrow().captured_button,
            Some(crate::actor::drag::MouseButton::Left)
        );
        assert!(matches!(
            events_rx.try_recv().unwrap().1,
            Event::MouseUp(crate::actor::drag::MouseButton::Right)
        ));
    }

    #[test]
    fn drag_motion_publishes_only_for_captured_or_native_drags() {
        let (input, _, mut events_rx) = input();
        let src = test_event_source();
        let event = CGEvent::new_mouse_event(
            Some(&src),
            CGEventType::LeftMouseDragged,
            CGPoint::new(20.0, 30.0),
            objc2_core_graphics::CGMouseButton::Left,
        )
        .unwrap();
        assert!(input.on_event(CGEventType::LeftMouseDragged, &event, None));
        assert!(events_rx.try_recv().is_err());

        input.state.borrow_mut().captured_button = Some(crate::actor::drag::MouseButton::Left);
        assert!(!input.on_event(CGEventType::LeftMouseDragged, &event, None));
        assert!(matches!(
            events_rx.try_recv().unwrap().1,
            Event::DragMotionPending(_)
        ));
        input.drag_motion_publisher.take_latest();

        input.state.borrow_mut().captured_button = None;
        input.native_motion_active.store(true, Ordering::Release);
        assert!(input.on_event(CGEventType::LeftMouseDragged, &event, None));
        assert!(matches!(
            events_rx.try_recv().unwrap().1,
            Event::DragMotionPending(_)
        ));
    }
}

impl Input {
    fn native_gesture_forward(
        &self,
        ty: CGEventType,
        event: &CGEvent,
        proxy: Option<CGEventTapProxy>,
    ) -> bool {
        let mut filter = self.gesture_filter.borrow_mut();
        filter.forward(
            ty,
            event,
            || self.gesture_control.ownership_guard(),
            |held| {
                if let Some(proxy) = proxy {
                    // The proxy is valid only during this tap callback. Held events
                    // must reach downstream taps before the current event returns.
                    unsafe { CGEvent::tap_post_event(proxy, Some(held)) };
                } else {
                    CGEvent::post(CGTapLoc::SessionEventTap, Some(held));
                }
            },
        )
    }

    fn reset_gestures(&self) {
        self.gesture_control.reset(&self.events_tx);
        self.gesture_filter.borrow_mut().reset();
    }
}
