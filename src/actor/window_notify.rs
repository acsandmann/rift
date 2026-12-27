use std::num::NonZeroU32;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tracing::{debug, trace, warn};

use super::reactor::focus::FocusAuthority;
use super::reactor::{self, Event};
use super::spaces;
use crate::actor::app::WindowId;
use crate::actor::reactor::Requested;
use crate::model::tx_store::WindowTxStore;
use crate::sys::screen::SpaceId;
use crate::sys::skylight::{CGSEventType, KnownCGSEvent};
use crate::sys::window_notify::EventData;
use crate::sys::window_server::{self, WindowIterator, WindowServerId};
use crate::sys::{event, window_notify};

#[derive(Debug)]
pub enum Request {
    UpdateWindowNotifications(Vec<u32>),
    VerifyFocus(SpaceId, FocusAuthority),
}

pub type Sender = crate::actor::Sender<Request>;
pub type Receiver = crate::actor::Receiver<Request>;

const FOCUS_WAKE_DEBOUNCE: Duration = Duration::from_millis(1);

#[derive(Clone)]
struct FocusWakeSender {
    wake: mpsc::SyncSender<()>,
}

impl FocusWakeSender {
    fn notify(&self) { let _ = self.wake.try_send(()); }
}

pub struct WindowNotify {
    requests_rx: Receiver,
    initial_events: Vec<CGSEventType>,
    focus_wake: FocusWakeSender,
    focus_target: Arc<Mutex<Option<(SpaceId, FocusAuthority)>>>,
}

/// Fans WindowServer notifications out to the actors that consume them.
struct Dispatcher {
    events_tx: reactor::Sender,
    spaces_tx: spaces::Sender,
    tx_store: Option<WindowTxStore>,
    focus_wake: FocusWakeSender,
}

impl WindowNotify {
    pub fn new(
        events_tx: reactor::Sender,
        spaces_tx: spaces::Sender,
        requests_rx: Receiver,
        initial_events: &[CGSEventType],
        tx_store: Option<WindowTxStore>,
    ) -> Self {
        let (focus_wake_tx, focus_wake_rx) = mpsc::sync_channel(1);
        let focus_wake = FocusWakeSender { wake: focus_wake_tx };
        let focus_target = Arc::new(Mutex::new(None));
        Self::spawn_focus_resolver(events_tx.clone(), focus_wake_rx, focus_target.clone());
        Dispatcher {
            events_tx,
            spaces_tx,
            tx_store,
            focus_wake: focus_wake.clone(),
        }
        .spawn();
        Self {
            requests_rx,
            initial_events: initial_events.to_vec(),
            focus_wake,
            focus_target,
        }
    }

    pub async fn run(mut self) {
        for event in self.initial_events {
            match window_notify::init(event) {
                0 => debug!("initial subscription succeeded for event {}", event),
                code => debug!("initial subscribe for {} failed (res={})", event, code),
            }
        }

        while let Some((span, request)) = self.requests_rx.recv().await {
            let _g = span.enter();
            match request {
                Request::UpdateWindowNotifications(window_ids) => {
                    window_notify::update_window_notifications(&window_ids);
                }

                Request::VerifyFocus(space, authority) => {
                    if authority.is_current() {
                        *self.focus_target.lock().unwrap() = Some((space, authority));
                        self.focus_wake.notify();
                    }
                }
            }
        }
        debug!("WindowNotify actor exiting");
    }

    fn spawn_focus_resolver(
        events_tx: reactor::Sender,
        focus_wake_rx: mpsc::Receiver<()>,
        focus_target: Arc<Mutex<Option<(SpaceId, FocusAuthority)>>>,
    ) {
        std::thread::Builder::new()
            .name("window-focus-resolver".to_string())
            .spawn(move || {
                while focus_wake_rx.recv().is_ok() {
                    let mut wake_count = 1;
                    loop {
                        // WindowServer commonly emits 808 and 815 back-to-back.
                        // The bounded channel absorbs both into this one wake.
                        std::thread::sleep(FOCUS_WAKE_DEBOUNCE);
                        while focus_wake_rx.try_recv().is_ok() {
                            wake_count += 1;
                        }

                        let query_started = Instant::now();
                        let target = {
                            let mut target = focus_target.lock().unwrap();
                            if target.as_ref().is_some_and(|(_, authority)| !authority.is_current())
                            {
                                *target = None;
                            }
                            target.as_ref().map(|(space, authority)| (*space, authority.generation))
                        };
                        let space =
                            target.map_or_else(window_server::active_space, |(space, _)| space);
                        let window = window_server::key_focused_window(space);
                        let query_elapsed = query_started.elapsed();

                        // A wake queued during the SPI means this result may already
                        // be stale. Resolve once more before publishing it.
                        if focus_wake_rx.try_recv().is_ok() {
                            wake_count += 1;
                            continue;
                        }

                        trace!(
                            wake_count,
                            ?query_elapsed,
                            ?space,
                            ?window,
                            "resolved coalesced WindowServer focus"
                        );
                        if let Some((_, generation)) = target {
                            events_tx.send(Event::FocusVerified(
                                generation,
                                space,
                                window,
                                query_started,
                            ));
                        } else if let Some(window) = window {
                            events_tx.send(Event::WindowServerFocusChanged(
                                window,
                                space,
                                Some(query_started),
                            ));
                        }
                        break;
                    }
                }
            })
            .expect("failed to spawn WindowServer focus resolver");
    }
}

impl Dispatcher {
    fn spawn(self) {
        let Some(mut rx) = window_notify::take_receiver() else {
            warn!("WindowServer notification receiver already taken; not spawning dispatcher");
            return;
        };
        std::thread::Builder::new()
            .name("window-notify".to_string())
            .spawn(move || {
                while let Some((_span, evt)) = rx.blocking_recv() {
                    self.dispatch(evt);
                }
            })
            .expect("failed to spawn WindowServer notification dispatcher");
    }

    fn dispatch(&self, evt: EventData) {
        let Self {
            events_tx,
            spaces_tx,
            tx_store,
            focus_wake,
        } = self;
        let event = evt.event_type;
        trace!(?event, ?evt, "got event");

        match event {
            CGSEventType::Known(KnownCGSEvent::WindowClosed) => {
                let Some(window_id) = evt.window_id else {
                    return;
                };
                events_tx.send(Event::WindowClosed(WindowServerId::new(window_id)));
            }
            CGSEventType::Known(KnownCGSEvent::SpaceDestroyed) => {
                if let Some(space_id) = evt.space_id {
                    spaces_tx.send(spaces::Event::SpaceDestroyed(SpaceId::new(space_id)));
                }
            }
            CGSEventType::Known(KnownCGSEvent::SpaceCreated) => {
                if let Some(space_id) = evt.space_id {
                    spaces_tx.send(spaces::Event::SpaceCreated(SpaceId::new(space_id)));
                }
            }
            CGSEventType::Known(KnownCGSEvent::SpaceCurrentChanged) => {
                spaces_tx.send(spaces::Event::ActiveSpaceChanged);
                focus_wake.notify();
            }
            CGSEventType::Known(KnownCGSEvent::ManagedSpaceMembershipUpdated)
            | CGSEventType::Known(KnownCGSEvent::SpaceWindowManagementCapabilitiesChanged) => {
                spaces_tx.send(spaces::Event::SpaceInventoryChanged);
            }
            CGSEventType::Known(KnownCGSEvent::SpaceWindowDestroyed) => {
                focus_wake.notify();
                let (Some(window_id), Some(space_id)) = (evt.window_id, evt.space_id) else {
                    return;
                };
                // This is not just "window left the current active-space snapshot".
                // CGS emits SpaceWindowDestroyed when the window's connection drops
                // out of the WindowServer membership for that space.
                spaces_tx.send(spaces::Event::WindowServerDestroyed(
                    WindowServerId::new(window_id),
                    SpaceId::new(space_id),
                ))
            }
            CGSEventType::Known(KnownCGSEvent::SpaceWindowCreated) => {
                focus_wake.notify();
                let (Some(window_id), Some(space_id)) = (evt.window_id, evt.space_id) else {
                    return;
                };
                spaces_tx.send(spaces::Event::WindowServerAppeared(
                    WindowServerId::new(window_id),
                    SpaceId::new(space_id),
                ));
            }
            CGSEventType::Known(
                KnownCGSEvent::WindowReordered | KnownCGSEvent::WorkspaceDidChange,
            )
            | CGSEventType::Known(KnownCGSEvent::WindowManagerSpaceFrontConnectionChanged)
            | CGSEventType::Known(KnownCGSEvent::WindowManagerGlobalFrontConnectionChanged) => {
                if event == CGSEventType::Known(KnownCGSEvent::WindowReordered)
                    && let Some(id) = evt.window_id
                {
                    events_tx.send(Event::WindowReordered(WindowServerId::new(id)));
                }
                focus_wake.notify()
            }
            CGSEventType::Known(KnownCGSEvent::WindowHidden | KnownCGSEvent::WindowUnhidden) => {
                focus_wake.notify();
                if let Some(window_id) = evt.window_id {
                    let wsid = WindowServerId::new(window_id);
                    events_tx.send(
                        if matches!(event, CGSEventType::Known(KnownCGSEvent::WindowUnhidden)) {
                            Event::WindowServerUnhidden(wsid)
                        } else {
                            Event::WindowServerHidden(wsid)
                        },
                    );
                }
            }
            CGSEventType::Known(KnownCGSEvent::WindowMoved)
            | CGSEventType::Known(KnownCGSEvent::WindowResized) => {
                // TODO: suppress move/resize while Mission Control is active
                let mouse_state = Some(event::get_mouse_state());
                let Some(window_id) = evt.window_id else {
                    return;
                };
                let wsid = WindowServerId::new(window_id);
                if let Some(query) = WindowIterator::new(&[wsid]) {
                    if query.advance().is_none() {
                        return;
                    }
                    let bounds = query.bounds();
                    let pid = query.pid();
                    if let Some(idx) = NonZeroU32::new(window_id) {
                        let last_seen = tx_store
                            .as_ref()
                            .and_then(|store| store.get(&wsid))
                            .map(|record| record.txid);
                        events_tx.send(Event::WindowFrameChanged(
                            WindowId { idx, pid },
                            bounds,
                            last_seen,
                            Requested(false),
                            mouse_state,
                        ));
                    }
                };
            }
            _ => {}
        }
    }
}
