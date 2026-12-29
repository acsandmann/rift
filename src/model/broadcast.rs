/// The actor broadcast channel uses the protocol event directly. This keeps
/// the server and client on one event definition instead of maintaining a
/// runtime copy that must be translated before IPC.
pub use rift_protocol::RiftEvent as BroadcastEvent;

pub type BroadcastSender = crate::actor::Sender<BroadcastEvent>;
