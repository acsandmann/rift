use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{EventKind, RiftCommand, WindowId};

/// Behavior requested for the lifetime of an external window claim.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WindowClaimFlags(u32);

impl WindowClaimFlags {
    const SUPPORTED_BITS: u32 = Self::SUPPRESS_FOCUS_FOLLOWS_MOUSE.0;
    /// Suspend focus follows mouse while the claimed window is focused.
    pub const SUPPRESS_FOCUS_FOLLOWS_MOUSE: Self = Self(1 << 0);

    pub const fn empty() -> Self { Self(0) }

    pub const fn bits(self) -> u32 { self.0 }

    pub const fn from_bits_retain(bits: u32) -> Self { Self(bits) }

    pub const fn contains(self, other: Self) -> bool { self.0 & other.0 == other.0 }

    pub const fn is_supported(self) -> bool { self.0 & !Self::SUPPORTED_BITS == 0 }
}

impl std::ops::BitOr for WindowClaimFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self { Self(self.0 | rhs.0) }
}

/// A request accepted by Rift's Mach IPC server.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiftRequest {
    GetWorkspaces {
        space_id: Option<u64>,
    },
    GetWorkspacesForDisplay {
        display_uuid: String,
    },
    GetDisplays,
    GetWindows {
        space_id: Option<u64>,
    },
    GetWindowsForDisplay {
        display_uuid: String,
    },
    GetWindowInfo {
        window_id: WindowId,
    },
    /// Exclude a window from Rift management until it is released or the
    /// reply port's receive right is destroyed. Claiming is idempotent and
    /// updates the flags of an existing claim held by the same port.
    ClaimWindow {
        window_id: WindowId,
        #[serde(default)]
        flags: WindowClaimFlags,
    },
    /// Return a claimed window to Rift. Accepts the originally claimed id even
    /// if macOS has since replaced the window's Accessibility identity.
    ReleaseWindow {
        window_id: WindowId,
    },
    GetLayoutState {
        space_id: Option<u64>,
        workspace_id: Option<usize>,
    },
    GetLayoutStateForDisplay {
        display_uuid: String,
        workspace_id: Option<usize>,
    },
    GetWorkspaceLayouts {
        space_id: Option<u64>,
        workspace_id: Option<usize>,
    },
    GetWorkspaceLayoutsForDisplay {
        display_uuid: String,
        workspace_id: Option<usize>,
    },
    GetApplications,
    GetMetrics,
    GetBindingMode,
    /// Temporarily pass keys through to a foreground shortcut recorder. Ending is
    /// conditional on the owning PID, so another Settings process cannot release it.
    SetShortcutRecording {
        pid: i32,
        recording: bool,
    },
    GetConfig,
    /// The editable configuration source and its revision.
    GetSettingsSource,
    /// Subscribe to configuration changes before retrieving the initial source.
    /// Events may precede the snapshot reply on the subscription port.
    InitializeSettings,
    /// Replace the configuration source if it is still at `expected_revision`.
    ApplySettingsSource {
        expected_revision: u64,
        source: Value,
    },
    /// Reload the configuration file and return the resulting source.
    ReloadSettingsSource,
    ExecuteCommand {
        command: RiftCommand,
    },
    Subscribe {
        event: EventKind,
    },
    Unsubscribe {
        event: EventKind,
    },
    SubscribeCli {
        event: EventKind,
        command: String,
        args: Vec<String>,
    },
    UnsubscribeCli {
        event: EventKind,
    },
    ListCliSubscriptions,
}

/// The response envelope returned by Rift's Mach IPC server.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RiftResponse<T = Value> {
    Success { data: T },
    Error { error: Value },
}

impl<T> RiftResponse<T> {
    pub fn into_result(self) -> Result<T, Value> {
        match self {
            Self::Success { data } => Ok(data),
            Self::Error { error } => Err(error),
        }
    }
}

/// The compatibility response type for callers that intentionally want raw
/// JSON values.
pub type JsonRiftResponse = RiftResponse<Value>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LayoutCommand;

    #[test]
    fn claim_requests_use_the_window_claim_wire_shape() {
        let window_id = WindowId { pid: 7, idx: 3 };
        let claim = RiftRequest::ClaimWindow {
            window_id,
            flags: WindowClaimFlags::SUPPRESS_FOCUS_FOLLOWS_MOUSE,
        };
        let value = serde_json::to_value(&claim).unwrap();
        assert_eq!(value["claim_window"]["flags"], 1);
        assert_eq!(
            serde_json::from_value::<RiftRequest>(
                serde_json::json!({ "claim_window": { "window_id": { "pid": 7, "idx": 3 } } })
            )
            .unwrap(),
            RiftRequest::ClaimWindow {
                window_id,
                flags: WindowClaimFlags::empty()
            }
        );
        let unknown = WindowClaimFlags::from_bits_retain(0x8000_0001);
        assert_eq!(
            serde_json::from_str::<WindowClaimFlags>(&serde_json::to_string(&unknown).unwrap())
                .unwrap(),
            unknown
        );
        assert!(!unknown.is_supported());
        assert!(unknown.contains(WindowClaimFlags::SUPPRESS_FOCUS_FOLLOWS_MOUSE));
    }

    #[test]
    fn legacy_stringified_reactor_commands_still_decode() {
        let request: RiftRequest = serde_json::from_value(serde_json::json!({
            "execute_command": {
                "command": "{\"Reactor\":{\"switch_to_workspace\":5}}",
                "args": []
            }
        }))
        .unwrap();

        assert_eq!(request, RiftRequest::ExecuteCommand {
            command: RiftCommand::Layout(LayoutCommand::SwitchToWorkspace(5)),
        });
    }

    #[test]
    fn legacy_window_id_strings_still_decode() {
        let request: RiftRequest = serde_json::from_value(serde_json::json!({
            "get_window_info": { "window_id": "WindowId { pid: 42, idx: 7 }" }
        }))
        .unwrap();

        assert_eq!(request, RiftRequest::GetWindowInfo {
            window_id: WindowId::new(42, 7).unwrap(),
        });
    }
}
