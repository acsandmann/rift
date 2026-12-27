use tokio::sync::mpsc::error::SendError;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::Span;

pub mod app;
pub mod config;
pub mod config_watcher;
pub mod drag;
pub mod gesture;
pub mod input;
pub mod menu_bar;
pub mod mission_control;
pub mod mission_control_observer;
pub mod notification_center;
pub mod process;
pub mod reactor;
pub mod spaces;
pub mod stack_line;
pub mod updater;
pub mod window_notify;
pub mod wm_controller;

pub struct Sender<Event>(UnboundedSender<(Span, Event)>);
pub type Receiver<Event> = UnboundedReceiver<(Span, Event)>;

pub fn channel<Event>() -> (Sender<Event>, Receiver<Event>) {
    let (tx, rx) = unbounded_channel();
    (Sender(tx), rx)
}

pub(crate) async fn recv_coalesced<Event>(
    rx: &mut Receiver<Event>,
    pending: &mut Option<(Span, Event)>,
    mut merge: impl FnMut(&mut (Span, Event), (Span, Event)) -> Result<(), (Span, Event)>,
) -> Option<(Span, Event)> {
    let mut item = match pending.take() {
        Some(item) => Some(item),
        None => rx.recv().await,
    }?;
    for _ in 0..32 {
        let Ok(next) = rx.try_recv() else { break };
        if let Err(next) = merge(&mut item, next) {
            *pending = Some(next);
            break;
        }
    }
    Some(item)
}

impl<Event> Sender<Event> {
    pub(crate) fn same_channel(&self, other: &Self) -> bool { self.0.same_channel(&other.0) }

    pub fn send(&self, event: Event) {
        // Most of the time we can ignore send errors, they just indicate the
        // app is shutting down.
        _ = self.try_send(event)
    }

    pub(crate) fn is_closed(&self) -> bool { self.0.is_closed() }

    pub fn try_send(&self, event: Event) -> Result<(), SendError<(Span, Event)>> {
        self.0.send((Span::current(), event))
    }
}

impl<Event> Clone for Sender<Event> {
    fn clone(&self) -> Self { Self(self.0.clone()) }
}

impl<Event> std::fmt::Debug for Sender<Event> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("actor::Sender(...)")
    }
}
