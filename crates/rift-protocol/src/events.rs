use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{LayoutKind, LayoutStateData, WindowId};

/// Events available through the Mach subscription API.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    WorkspaceChanged,
    FocusedWorkspaceChanged,
    WindowsChanged,
    WindowTitleChanged,
    FocusedWindowChanged,
    StacksChanged,
    LayoutChanged,
    SelectionChanged,
    BindingModeChanged,
    ConfigChanged,
    #[serde(rename = "*")]
    All,
}

impl EventKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceChanged => "workspace_changed",
            Self::FocusedWorkspaceChanged => "focused_workspace_changed",
            Self::WindowsChanged => "windows_changed",
            Self::WindowTitleChanged => "window_title_changed",
            Self::FocusedWindowChanged => "focused_window_changed",
            Self::StacksChanged => "stacks_changed",
            Self::LayoutChanged => "layout_changed",
            Self::SelectionChanged => "selection_changed",
            Self::BindingModeChanged => "binding_mode_changed",
            Self::ConfigChanged => "config_changed",
            Self::All => "*",
        }
    }
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.as_str()) }
}

/// The typed payload delivered for a subscription event.
///
/// This intentionally mirrors the existing JSON event shape so older Lua and
/// CLI clients can continue consuming the same payloads unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RiftEvent {
    BindingModeChanged {
        previous_mode: String,
        mode: String,
    },
    /// The configuration changed; `revision` identifies the new source.
    ConfigChanged {
        revision: u64,
    },
    WorkspaceChanged {
        space_id: u64,
        workspace_id: WorkspaceId,
        workspace_name: String,
        display_uuid: Option<String>,
    },
    /// Focus moved to another workspace. Unlike `WorkspaceChanged`, this also
    /// fires when the workspace was already visible on another display.
    FocusedWorkspaceChanged {
        workspace_id: WorkspaceId,
        workspace_index: Option<u64>,
        workspace_name: String,
        space_id: u64,
        display_uuid: Option<String>,
    },
    WindowsChanged {
        workspace_id: WorkspaceId,
        workspace_name: String,
        windows: Vec<String>,
        space_id: u64,
        display_uuid: Option<String>,
    },
    WindowTitleChanged {
        window_id: WindowId,
        workspace_id: WorkspaceId,
        workspace_index: Option<u64>,
        workspace_name: String,
        previous_title: String,
        new_title: String,
        space_id: u64,
        display_uuid: Option<String>,
    },
    FocusedWindowChanged {
        window_id: WindowId,
        workspace_id: WorkspaceId,
        workspace_index: Option<u64>,
        workspace_name: String,
        space_id: u64,
        display_uuid: Option<String>,
    },
    StacksChanged {
        workspace_id: WorkspaceId,
        workspace_index: Option<u64>,
        workspace_name: String,
        stacks: Vec<StackInfo>,
        active_workspace_has_fullscreen: bool,
        space_id: u64,
        display_uuid: Option<String>,
    },
    LayoutChanged {
        workspace_id: WorkspaceId,
        workspace_index: Option<u64>,
        workspace_name: String,
        space_id: u64,
        display_uuid: Option<String>,
        layout: LayoutStateData,
    },
    SelectionChanged {
        workspace_id: WorkspaceId,
        workspace_index: Option<u64>,
        workspace_name: String,
        space_id: u64,
        display_uuid: Option<String>,
        layout: LayoutStateData,
    },
}

impl RiftEvent {
    pub const fn kind(&self) -> EventKind {
        match self {
            Self::BindingModeChanged { .. } => EventKind::BindingModeChanged,
            Self::ConfigChanged { .. } => EventKind::ConfigChanged,
            Self::WorkspaceChanged { .. } => EventKind::WorkspaceChanged,
            Self::FocusedWorkspaceChanged { .. } => EventKind::FocusedWorkspaceChanged,
            Self::WindowsChanged { .. } => EventKind::WindowsChanged,
            Self::WindowTitleChanged { .. } => EventKind::WindowTitleChanged,
            Self::FocusedWindowChanged { .. } => EventKind::FocusedWindowChanged,
            Self::StacksChanged { .. } => EventKind::StacksChanged,
            Self::LayoutChanged { .. } => EventKind::LayoutChanged,
            Self::SelectionChanged { .. } => EventKind::SelectionChanged,
        }
    }

    /// Returns the associated macOS space, or `0` for global events.
    /// Use `space_id_opt` to distinguish events without space context.
    pub const fn space_id(&self) -> u64 {
        match self.space_id_opt() {
            Some(space_id) => space_id,
            None => 0,
        }
    }

    /// Global events have no associated macOS space.
    pub const fn space_id_opt(&self) -> Option<u64> {
        match self {
            Self::BindingModeChanged { .. } | Self::ConfigChanged { .. } => None,
            Self::WorkspaceChanged { space_id, .. }
            | Self::FocusedWorkspaceChanged { space_id, .. }
            | Self::WindowsChanged { space_id, .. }
            | Self::WindowTitleChanged { space_id, .. }
            | Self::FocusedWindowChanged { space_id, .. }
            | Self::StacksChanged { space_id, .. }
            | Self::LayoutChanged { space_id, .. }
            | Self::SelectionChanged { space_id, .. } => Some(*space_id),
        }
    }

    pub fn display_uuid(&self) -> Option<&str> {
        match self {
            Self::BindingModeChanged { .. } | Self::ConfigChanged { .. } => None,
            Self::WorkspaceChanged { display_uuid, .. }
            | Self::FocusedWorkspaceChanged { display_uuid, .. }
            | Self::WindowsChanged { display_uuid, .. }
            | Self::WindowTitleChanged { display_uuid, .. }
            | Self::FocusedWindowChanged { display_uuid, .. }
            | Self::StacksChanged { display_uuid, .. }
            | Self::LayoutChanged { display_uuid, .. }
            | Self::SelectionChanged { display_uuid, .. } => display_uuid.as_deref(),
        }
    }
}

/// The serialized identity of a virtual workspace.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct WorkspaceId {
    pub idx: u32,
    pub version: u32,
}

impl fmt::Display for WorkspaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:08}", format!("{}{}", self.idx, self.version))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct StackInfo {
    pub container_kind: LayoutKind,
    pub total_count: usize,
    pub selected_index: usize,
    pub windows: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_mode_event_has_global_context_and_round_trips() {
        let event = RiftEvent::BindingModeChanged {
            previous_mode: "default".into(),
            mode: "resize".into(),
        };
        let json = serde_json::json!({"type": "binding_mode_changed", "previous_mode": "default", "mode": "resize"});
        assert_eq!(serde_json::to_value(&event).unwrap(), json);
        assert_eq!(serde_json::from_value::<RiftEvent>(json).unwrap(), event);
        assert_eq!(event.kind().as_str(), "binding_mode_changed");
        assert_eq!(event.space_id(), 0);
        assert_eq!(event.space_id_opt(), None);
        assert_eq!(event.display_uuid(), None);
    }

    #[test]
    fn typed_event_preserves_the_legacy_wire_shape() {
        let event = RiftEvent::WorkspaceChanged {
            space_id: 42,
            workspace_id: WorkspaceId { idx: 3, version: 1 },
            workspace_name: "main".into(),
            display_uuid: Some("display".into()),
        };

        assert_eq!(
            serde_json::to_value(event).unwrap(),
            serde_json::json!({
                "type": "workspace_changed",
                "space_id": 42,
                "workspace_id": { "idx": 3, "version": 1 },
                "workspace_name": "main",
                "display_uuid": "display"
            })
        );
    }

    #[test]
    fn focused_workspace_changed_has_a_typed_subscription_and_workspace_context() {
        let event = RiftEvent::FocusedWorkspaceChanged {
            workspace_id: WorkspaceId { idx: 3, version: 1 },
            workspace_index: Some(2),
            workspace_name: "main".into(),
            space_id: 42,
            display_uuid: Some("display".into()),
        };

        assert_eq!(event.kind().as_str(), "focused_workspace_changed");
        assert_eq!(event.space_id_opt(), Some(42));
        assert_eq!(event.display_uuid(), Some("display"));
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            serde_json::json!({
                "type": "focused_workspace_changed",
                "workspace_id": { "idx": 3, "version": 1 },
                "workspace_index": 2,
                "workspace_name": "main",
                "space_id": 42,
                "display_uuid": "display"
            })
        );
    }

    #[test]
    fn selection_changed_is_a_typed_subscription_kind() {
        assert_eq!(EventKind::SelectionChanged.as_str(), "selection_changed");
        assert_eq!(
            serde_json::to_string(&EventKind::SelectionChanged).unwrap(),
            "\"selection_changed\""
        );
    }

    #[test]
    fn layout_changed_has_a_typed_subscription_and_workspace_context() {
        let event = RiftEvent::LayoutChanged {
            workspace_id: WorkspaceId { idx: 3, version: 1 },
            workspace_index: Some(2),
            workspace_name: "main".into(),
            space_id: 42,
            display_uuid: Some("display".into()),
            layout: LayoutStateData {
                space_id: 42,
                workspace_id: 2,
                is_active_workspace: true,
                mode: "traditional".into(),
                floating_windows: Vec::new(),
                tiled_windows: Vec::new(),
                focused_window: None,
                selected_window: None,
                container_tree: crate::ContainerTreeNode {
                    node_id: 1,
                    node_type: crate::ContainerNodeType::Placeholder,
                    frame: Default::default(),
                    layout_kind: None,
                    weight: None,
                    window_id: None,
                    is_selected: false,
                    is_fullscreen: false,
                    is_fullscreen_within_gaps: false,
                    role: None,
                    pending_split: None,
                    children: Vec::new(),
                },
            },
        };

        assert_eq!(event.kind(), EventKind::LayoutChanged);
        assert_eq!(event.space_id(), 42);
        assert_eq!(event.space_id_opt(), Some(42));
        assert_eq!(event.display_uuid(), Some("display"));
        assert_eq!(
            serde_json::to_value(event).unwrap(),
            serde_json::json!({
                "type": "layout_changed",
                "workspace_id": { "idx": 3, "version": 1 },
                "workspace_index": 2,
                "workspace_name": "main",
                "space_id": 42,
                "display_uuid": "display",
                "layout": {
                    "space_id": 42,
                    "workspace_id": 2,
                    "is_active_workspace": true,
                    "mode": "traditional",
                    "floating_windows": [],
                    "tiled_windows": [],
                    "focused_window": null,
                    "selected_window": null,
                    "container_tree": {
                        "node_id": 1,
                        "node_type": "placeholder",
                        "frame": {
                            "origin": { "x": 0.0, "y": 0.0 },
                            "size": { "width": 0.0, "height": 0.0 }
                        },
                        "layout_kind": null,
                        "weight": null,
                        "window_id": null,
                        "is_selected": false,
                        "is_fullscreen": false,
                        "is_fullscreen_within_gaps": false,
                        "role": null,
                        "pending_split": null,
                        "children": []
                    }
                }
            })
        );
    }
}
