/// The actor broadcast channel uses the protocol event directly. This keeps
/// the server and client on one event definition instead of maintaining a
/// runtime copy that must be translated before IPC.
pub use rift_protocol::RiftEvent as BroadcastEvent;

use crate::actor::app::WindowId;
use crate::model::virtual_workspace::VirtualWorkspaceId;

pub type BroadcastSender = crate::actor::Sender<BroadcastEvent>;
pub type BroadcastReceiver = crate::actor::Receiver<BroadcastEvent>;

pub fn protocol_workspace_id(id: VirtualWorkspaceId) -> rift_protocol::WorkspaceId {
    id.protocol_id()
}

pub fn protocol_window_id(id: WindowId) -> rift_protocol::WindowId { id.into() }
