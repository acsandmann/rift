use rift_protocol as protocol;

use crate::actor::app::WindowId;
use crate::sys::app::WindowInfo;
use crate::sys::screen::{ScreenInfo, SpaceId};

/// Runtime-only workspace projection. Its windows retain the macOS
/// accessibility metadata needed by the UI; IPC uses the protocol-owned
/// `rift_protocol::WorkspaceData` representation.
#[derive(Debug, Clone)]
pub struct RuntimeWorkspaceData {
    pub workspace_id: crate::model::VirtualWorkspaceId,
    /// Remembered focus within this workspace, including inactive workspaces.
    pub focused_window: Option<WindowId>,
    pub display_frame: objc2_core_foundation::CGRect,
    pub space: SpaceId,
    pub id: String,
    pub index: usize,
    pub name: String,
    pub layout_mode: String,
    pub is_active: bool,
    pub display_uuid: Option<String>,
    pub is_focused: bool,
    pub window_count: usize,
    pub windows: Vec<RuntimeWindowData>,
}

#[derive(Debug, Clone)]
pub struct RuntimeWindowData {
    /// Unparked layout geometry for presentation; info.frame keeps its existing native semantics.
    pub layout_frame: Option<objc2_core_foundation::CGRect>,
    pub id: WindowId,
    pub is_floating: bool,
    pub externally_managed: bool,
    pub is_focused: bool,
    pub layout_position: Option<protocol::WindowLayoutPosition>,
    pub app_name: Option<String>,
    pub info: WindowInfo,
}

#[derive(Debug, Clone)]
pub struct RuntimeDisplayData {
    pub info: ScreenInfo,
    /// True if macOS reports this display's current space as visible, even when Rift is disabled.
    pub is_visible_space: bool,
    /// True if this display's current space is enabled for Rift management.
    pub is_active_space: bool,
    /// True if this display corresponds to the context Rift uses when no space_id is provided
    pub is_active_context: bool,
    /// Visible space ids enabled for Rift management on this display (empty if none).
    pub active_space_ids: Vec<u64>,
    /// Space ids not currently managed: hidden spaces and visible spaces with Rift disabled.
    pub inactive_space_ids: Vec<u64>,
}

pub(crate) fn protocol_rect(frame: objc2_core_foundation::CGRect) -> protocol::Rect {
    protocol::Rect {
        origin: protocol::Point {
            x: frame.origin.x,
            y: frame.origin.y,
        },
        size: protocol::Size {
            width: frame.size.width,
            height: frame.size.height,
        },
    }
}

impl From<WindowId> for protocol::WindowId {
    fn from(value: WindowId) -> Self {
        Self {
            pid: value.pid,
            idx: value.idx.get(),
        }
    }
}

impl From<RuntimeWindowData> for protocol::WindowData {
    fn from(value: RuntimeWindowData) -> Self {
        Self {
            id: value.id.into(),
            title: value.info.title,
            frame: protocol_rect(value.info.frame),
            is_floating: value.is_floating,
            externally_managed: value.externally_managed,
            is_focused: value.is_focused,
            bundle_id: value.info.bundle_id,
            app_name: value.app_name,
            window_server_id: value.info.sys_id.map(|id| id.as_u32()),
            layout_position: value.layout_position,
        }
    }
}

impl From<RuntimeWorkspaceData> for protocol::WorkspaceData {
    fn from(value: RuntimeWorkspaceData) -> Self {
        Self {
            id: value.id,
            index: value.index,
            name: value.name,
            layout_mode: value.layout_mode,
            is_active: value.is_active,
            display_uuid: value.display_uuid,
            is_focused: value.is_focused,
            window_count: value.window_count,
            windows: value.windows.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<RuntimeDisplayData> for protocol::DisplayData {
    fn from(value: RuntimeDisplayData) -> Self {
        Self {
            uuid: value.info.display_uuid,
            name: value.info.name,
            screen_id: value.info.id.as_u32(),
            frame: protocol_rect(value.info.frame),
            backing_scale: value.info.backing_scale,
            space: value.info.space.map(|space| space.get()),
            is_visible_space: value.is_visible_space,
            is_active_space: value.is_active_space,
            is_active_context: value.is_active_context,
            active_space_ids: value.active_space_ids,
            inactive_space_ids: value.inactive_space_ids,
        }
    }
}
