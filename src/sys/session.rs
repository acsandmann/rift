use std::sync::atomic::{AtomicBool, Ordering};

use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_graphics::CGSessionCopyCurrentDictionary;

/// Whether this login session owns the console, i.e. is the one in front under
/// fast user switching. A locked screen still owns the console. Defaults to
/// `true` so callers fail open if the state is never initialised.
static ON_CONSOLE: AtomicBool = AtomicBool::new(true);

pub fn is_on_console() -> bool { ON_CONSOLE.load(Ordering::Relaxed) }

pub fn set_on_console(on_console: bool) { ON_CONSOLE.store(on_console, Ordering::Relaxed) }

pub fn init_session_state() {
    ON_CONSOLE.store(current_on_console().unwrap_or(true), Ordering::Relaxed);
}

/// Asks the window server directly, bypassing the cached state.
pub fn current_on_console() -> Option<bool> {
    let dict = CGSessionCopyCurrentDictionary()?;
    // SAFETY: the session dictionary has string keys, and any value is a CFType.
    let dict = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(dict) };
    let key = CFString::from_static_str("kCGSSessionOnConsoleKey");
    Some(dict.get(&key)?.downcast::<CFBoolean>().ok()?.as_bool())
}
