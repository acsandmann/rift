// based on https://github.com/koekeishiya/yabai/commit/6f9006dd957100ec13096d187a8865e85a164a9b#r148091577
// seems like macOS Sequoia does not send destroyed events from windows that are before the process is created

// https://github.com/asmagill/hs._asm.undocumented.spaces/blob/0b5321fc336f75488fb4bbb524677bb8291050bd/CGSConnection.h#L153
// https://github.com/NUIKit/CGSInternal/blob/c4f6f559d624dc1cfc2bf24c8c19dbf653317fcf/CGSEvent.h#L21
use std::ffi::c_void;

use cgs::compositor::G_CONNECTION;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use tracing::{debug, trace, warn};

use super::skylight::{
    CGSEventType, SLSRegisterConnectionNotifyProc, SLSRequestNotificationsForWindows, cid_t,
};
use crate::actor;
use crate::common::collections::HashSet;
use crate::sys::cg_ok;
use crate::sys::skylight::KnownCGSEvent;

type Wid = u32;
type Sid = u64;

#[derive(Debug, Clone)]
pub struct EventData {
    pub event_type: CGSEventType,
    pub window_id: Option<Wid>,
    pub space_id: Option<Sid>,
}

/// One channel carries every subscribed event type; `EventData::event_type` tells them apart.
static EVENT_CHANNEL: Lazy<(
    actor::Sender<EventData>,
    Mutex<Option<actor::Receiver<EventData>>>,
)> = Lazy::new(|| {
    let (tx, rx) = actor::channel::<EventData>();
    (tx, Mutex::new(Some(rx)))
});

static REGISTERED_EVENTS: Lazy<Mutex<HashSet<CGSEventType>>> =
    Lazy::new(|| Mutex::new(HashSet::default()));

struct CallbackContext {
    event_type: CGSEventType,
    sender: actor::Sender<EventData>,
}

pub fn init(event: CGSEventType) -> i32 {
    let mut registered = REGISTERED_EVENTS.lock();
    if registered.contains(&event) {
        debug!("Event {} already registered, skipping", event);
        return 1;
    }

    let callback_ctx_ptr = Box::into_raw(Box::new(CallbackContext {
        event_type: event,
        sender: EVENT_CHANNEL.0.clone(),
    }));
    let raw: u32 = event.into();
    let res = unsafe {
        SLSRegisterConnectionNotifyProc(
            *G_CONNECTION,
            connection_callback,
            raw,
            callback_ctx_ptr.cast::<c_void>(),
        )
    };

    if res == 0 {
        registered.insert(event);
        debug!("registered {} (raw={}) callback, res={}", event, raw, res);
    } else {
        unsafe { drop(Box::from_raw(callback_ctx_ptr)) };
        warn!("failed to register event {} (raw={}), res={}", event, raw, res);
    }

    res
}

/// Receiver for every event registered through [`init`]. Returns `None` once taken.
pub fn take_receiver() -> Option<actor::Receiver<EventData>> { EVENT_CHANNEL.1.lock().take() }

pub fn update_window_notifications(window_ids: &[u32]) {
    let err = unsafe {
        SLSRequestNotificationsForWindows(
            *G_CONNECTION,
            window_ids.as_ptr(),
            window_ids.len() as i32,
        )
    };
    if let Err(err) = cg_ok(objc2_core_graphics::CGError(err)) {
        warn!(
            count = window_ids.len(),
            ?err,
            "SLSRequestNotificationsForWindows failed"
        );
    }
}

#[inline(always)]
fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(*bytes.get(offset..)?.first_chunk()?))
}

fn read_u64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(*bytes.get(offset..)?.first_chunk()?))
}

extern "C" fn connection_callback(
    event_raw: u32,
    data: *mut c_void,
    len: usize,
    context: *mut c_void,
    _cid: cid_t,
) {
    if context.is_null() {
        return;
    }

    let ctx = unsafe { &*(context as *const CallbackContext) };
    let kind = ctx.event_type;
    debug_assert_eq!(event_raw, u32::from(kind));
    let sender = ctx.sender.clone();

    let bytes = if data.is_null() || len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(data as *const u8, len) }
    };

    let mut window_id = None;
    let mut space_id = None;

    match kind {
        CGSEventType::Known(KnownCGSEvent::SpaceWindowDestroyed)
        | CGSEventType::Known(KnownCGSEvent::SpaceWindowCreated) => {
            if let Some(sid) = read_u64(bytes, 0) {
                if let Some(wid) = read_u32(bytes, std::mem::size_of::<u64>()) {
                    space_id = Some(sid);
                    window_id = Some(wid);
                } else {
                    warn!("Skylight event {kind} payload too short for window id (len={len})");
                }
            } else {
                warn!("Skylight event {kind} payload too short for space id (len={len})");
            }
        }

        CGSEventType::Known(KnownCGSEvent::SpaceCreated)
        | CGSEventType::Known(KnownCGSEvent::SpaceDestroyed)
        | CGSEventType::Known(KnownCGSEvent::SpaceCurrentChanged) => {
            if let Some(sid) = read_u64(bytes, 0) {
                space_id = Some(sid)
            } else {
                warn!("no space_id on {kind}");
            }
        }

        CGSEventType::Known(KnownCGSEvent::ManagedSpaceMembershipUpdated)
        | CGSEventType::Known(KnownCGSEvent::SpaceWindowManagementCapabilitiesChanged) => {
            // These appear to be space-management notifications. Observed call
            // sites suggest a leading space identifier and sometimes a window id.
            if let Some(sid) = read_u64(bytes, 0) {
                space_id = Some(sid);
                if let Some(wid) = read_u32(bytes, std::mem::size_of::<u64>()) {
                    window_id = Some(wid);
                }
            } else if let Some(wid) = read_u32(bytes, 0) {
                window_id = Some(wid);
            } else if len != 0 {
                warn!(
                    "Skylight event {kind} payload did not match expected space/window layout (len={len})"
                );
            }
        }

        CGSEventType::Known(KnownCGSEvent::WindowClosed)
        | CGSEventType::Known(KnownCGSEvent::WindowMoved)
        | CGSEventType::Known(KnownCGSEvent::WindowResized)
        | CGSEventType::Known(KnownCGSEvent::WindowReordered)
        | CGSEventType::Known(KnownCGSEvent::WindowUnhidden)
        | CGSEventType::Known(KnownCGSEvent::WindowHidden) => {
            if let Some(wid) = read_u32(bytes, 0) {
                window_id = Some(wid);
            } else {
                warn!("Skylight event {kind} payload too short for window id (len={len})");
            }
        }

        _ => {}
    }

    let event_data = EventData {
        event_type: kind,
        window_id,
        space_id,
    };

    trace!("received raw event: {:?}", event_data);

    if let Err(e) = sender.try_send(event_data) {
        debug!("Failed to send event {kind}: {e}");
    }
}
