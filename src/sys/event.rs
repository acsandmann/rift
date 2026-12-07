use std::convert::TryFrom;

use objc2_core_foundation::CGPoint;
use objc2_core_graphics::{
    CGAssociateMouseAndMouseCursorPosition, CGDisplayHideCursor, CGDisplayShowCursor, CGError,
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGMouseButton,
    kCGNullDirectDisplay,
};
use serde::{Deserialize, Serialize};

pub use super::window_server::current_cursor_location;
use crate::sys::cg_ok;
pub use crate::sys::hotkey::{Hotkey, HotkeySpec, KeyCode, Modifiers};
use crate::sys::skylight::{
    CFRelease, CGEventSourceCreate, CGEventSourceSetLocalEventsSuppressionInterval,
    CGWarpMouseCursorPosition,
};

#[derive(Serialize, Deserialize, Debug, Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum MouseState {
    Up = 1,
    Down = 2,
}

const RIFT_SYNTHETIC_EVENT_MARKER: i64 = 0x5249_4654;
const KEYCODE_W: u16 = 0x0d;

impl From<MouseState> for u8 {
    fn from(state: MouseState) -> u8 { state as u8 }
}

impl TryFrom<u8> for MouseState {
    type Error = ();

    fn try_from(val: u8) -> Result<Self, Self::Error> {
        match val {
            x if x == MouseState::Up as u8 => Ok(MouseState::Up),
            x if x == MouseState::Down as u8 => Ok(MouseState::Down),
            _ => Err(()),
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_MOUSE_STATE: std::cell::Cell<Option<MouseState>> = const { std::cell::Cell::new(None) };
}

pub fn get_mouse_state() -> Option<MouseState> { Some(mouse_button_state(CGMouseButton::Left)) }

pub(crate) fn is_right_mouse_down() -> bool {
    mouse_button_state(CGMouseButton::Right) == MouseState::Down
}

fn mouse_button_state(button: CGMouseButton) -> MouseState {
    #[cfg(test)]
    if let Some(state) = TEST_MOUSE_STATE.with(|state| state.get()) {
        return state;
    }

    if CGEventSource::button_state(CGEventSourceStateID::HIDSystemState, button) {
        MouseState::Down
    } else {
        MouseState::Up
    }
}

pub fn warp_mouse(point: CGPoint) -> Result<(), CGError> {
    let src = unsafe { CGEventSourceCreate(CGEventSourceStateID::CombinedSessionState) };
    unsafe { CGEventSourceSetLocalEventsSuppressionInterval(src, 0.0) };

    let res = cg_ok(unsafe { CGWarpMouseCursorPosition(point) });
    if res.is_ok() {
        // Reassociation is best-effort: the cursor has already moved.
        let _ = CGAssociateMouseAndMouseCursorPosition(true);
    }
    unsafe { CFRelease(src) };
    res
}

pub fn hide_mouse() -> Result<(), CGError> { cg_ok(CGDisplayHideCursor(kCGNullDirectDisplay)) }

pub fn show_mouse() -> Result<(), CGError> { cg_ok(CGDisplayShowCursor(kCGNullDirectDisplay)) }

/// Ask an application to handle its standard Command-W action.
///
/// Posting to the owning process preserves application-specific close behavior (for example,
/// closing a tab or prompting to save) instead of pressing the window's AX close button.
pub fn post_command_w(pid: crate::sys::app::pid_t) -> bool {
    let Some(key_down) = CGEvent::new_keyboard_event(None, KEYCODE_W, true) else {
        return false;
    };
    let Some(key_up) = CGEvent::new_keyboard_event(None, KEYCODE_W, false) else {
        return false;
    };

    for event in [&key_down, &key_up] {
        CGEvent::set_flags(Some(event), CGEventFlags::MaskCommand);
        CGEvent::set_integer_value_field(
            Some(event),
            CGEventField::EventSourceUserData,
            RIFT_SYNTHETIC_EVENT_MARKER,
        );
        CGEvent::post_to_pid(pid, Some(event));
    }
    true
}

pub fn is_rift_synthetic_event(event: &CGEvent) -> bool {
    CGEvent::integer_value_field(Some(event), CGEventField::EventSourceUserData)
        == RIFT_SYNTHETIC_EVENT_MARKER
}
