use std::io::{self, Write};
use std::path::PathBuf;
use std::process::{self};

use clap::{Args, Parser, Subcommand, ValueEnum};
use rift_protocol::{
    AnimationEasing, ConfigCommand, DisplaySelector, LayoutCommand, LayoutMode, MetricsCommand,
    ReactorCommand, RiftCommand, RiftRequest, RiftResponse, WorkspaceSelector,
};
use rift_wm::ipc::RiftMachClient;
use rift_wm::layout_engine as layout;
use rift_wm::sys::service::ServiceCommands;
use rift_wm::sys::window_server::WindowServerId;
use serde::Serialize;
use serde_json::Value;

#[derive(Parser)]
#[command(version = env!("RIFT_VERSION"))]
#[command(name = "rift-cli")]
#[command(about = "Command-line interface for rift window manager")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Open Rift’s native Settings window
    Settings,
    /// Query information from rift
    Query {
        #[command(subcommand)]
        query: QueryCommands,
    },
    /// Execute commands in rift
    Execute {
        #[command(subcommand)]
        command: ExecuteCommands,
    },
    /// Event subscription commands
    Subscribe {
        #[command(subcommand)]
        subscribe: SubscribeCommands,
    },
    /// Manage the launchd service for rift
    Service {
        #[command(subcommand)]
        service: ServiceCommands,
    },
}

#[derive(Args)]
#[group(multiple = false)]
struct SpaceScopeArgs {
    /// macOS space ID; defaults to the active display space
    #[arg(long)]
    space_id: Option<u64>,
    /// Display UUID; uses the display's current macOS space
    #[arg(long, value_name = "UUID")]
    display: Option<String>,
}

#[derive(Subcommand)]
enum QueryCommands {
    /// List virtual workspaces (optionally for a specific MacOS space)
    Workspaces {
        #[command(flatten)]
        scope: SpaceScopeArgs,
    },
    /// List windows (optionally filtered by space)
    Windows {
        #[command(flatten)]
        scope: SpaceScopeArgs,
    },
    /// List connected displays
    Displays,
    /// Get information about a specific window
    Window { window_id: String },
    /// List running applications
    Applications,
    /// Get layout state and normalized container tree for a space
    Layout {
        #[command(flatten)]
        scope: SpaceScopeArgs,
        /// Virtual workspace index; defaults to the active workspace
        #[arg(long)]
        workspace_id: Option<usize>,
    },
    /// Get workspace layout-engine mode(s)
    WorkspaceLayout {
        #[command(flatten)]
        scope: SpaceScopeArgs,
        #[arg(long)]
        workspace_id: Option<usize>,
    },
    /// Get the active binding mode name
    BindingMode,
    /// Get performance metrics
    Metrics,
}

#[derive(Subcommand)]
enum ExecuteCommands {
    /// Switch to a configured binding mode (use default to reset)
    BindingMode { mode: String },
    /// Window management commands
    Window {
        #[command(subcommand)]
        window_cmd: WindowCommands,
    },
    /// Virtual workspace commands
    Workspace {
        #[command(subcommand)]
        workspace_cmd: WorkspaceCommands,
    },
    /// Layout commands
    Layout {
        #[command(subcommand)]
        layout_cmd: LayoutCommands,
    },
    /// Configuration management commands
    Config {
        #[command(subcommand)]
        config_cmd: ConfigCommands,
    },
    /// Mission control commands
    MissionControl {
        #[command(subcommand)]
        mission_cmd: MissionControlCommands,
    },
    /// Display/mouse commands
    Display {
        #[command(subcommand)]
        display_cmd: DisplayCommands,
    },
    /// macOS space commands (Mission Control spaces, not virtual workspaces)
    Space {
        #[command(subcommand)]
        space_cmd: SpaceCommands,
    },
    /// Save the master file and exit Rift
    SaveAndExit,
    /// Save Rift's current layout state without exiting
    ///
    /// Use --master instead of PATH to update Rift's master file.
    SaveLayout {
        #[command(flatten)]
        file: LayoutFileSelection,
    },
    /// Restore a layout file to the current workspace, macOS Space, or every display
    ///
    /// Use --master instead of PATH to load Rift's master file.
    LoadLayout {
        #[command(flatten)]
        file: LayoutFileSelection,
        /// Restore one workspace, the current macOS Space, or the current Space of every display.
        #[arg(long, value_enum, default_value_t = CliRestoreScope::Workspace)]
        scope: CliRestoreScope,
    },
    /// Print layout tree debugging output in the running rift instance
    Debug,
    /// Serialize and print runtime state
    Serialize,
    /// this command is deprecated, use `rift-cli execute space toggle-activated`
    #[deprecated]
    ToggleSpaceActivated,
    /// Show timing metrics
    ShowTiming,
}

#[derive(Subcommand)]
enum WindowCommands {
    /// Focus the next window
    Next,
    /// Focus the previous window
    Prev,
    /// Cycle through all windows on the active workspace by app name and window ID
    Cycle {
        /// Visit windows in reverse order
        #[arg(long)]
        backwards: bool,
    },
    /// Cycle through windows in the focused BSP stack by window index, then PID
    CycleStack {
        /// Visit windows in reverse order
        #[arg(long)]
        backwards: bool,
    },
    /// Focus a window by direction or by a specific window ID
    Focus {
        /// Direction to focus (left, right, up, down)
        direction: Option<String>,
        /// Rift window ID as JSON (`{"pid":123,"idx":456}`) or debug text
        #[arg(long, conflicts_with = "direction")]
        window_id: Option<String>,
        /// Optional macOS window server ID for the target window
        #[arg(long, requires = "window_id")]
        window_server_id: Option<String>,
    },
    /// Float the focused window or return it to the tiled layout
    ToggleFloat,
    /// Toggle fullscreen mode (fills the whole screen, ignores outer gaps)
    ToggleFullscreen,
    /// Fill the available area inside the outer gaps. Run again to restore the window
    ToggleFullscreenWithinGaps,
    /// Grow the current window size (increments by ~5%).
    ResizeGrow {
        /// Axis to resize; smart chooses the nearest applicable split.
        #[arg(long, value_enum, default_value_t = CliResizeOrientation::Horizontal)]
        orientation: CliResizeOrientation,
    },
    /// Shrink the current window size (decrements by ~5%).
    ResizeShrink {
        /// Axis to resize; smart chooses the nearest applicable split.
        #[arg(long, value_enum, default_value_t = CliResizeOrientation::Horizontal)]
        orientation: CliResizeOrientation,
    },
    /// Grow the selection with a positive fraction or shrink it with a negative one. For example,
    /// `--amount -0.10` shrinks it by 10%.
    ResizeBy {
        #[arg(long)]
        amount: f64,
    },
    /// Close a window as you would with Command–W
    Close {
        /// Optional window server ID; defaults to the focused window
        #[arg(long, visible_alias = "window-server-id")]
        window_id: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliRestoreScope {
    Workspace,
    Space,
    Displays,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliResizeOrientation {
    Horizontal,
    Vertical,
    Smart,
}

impl From<CliResizeOrientation> for rift_wm::layout_engine::ResizeOrientation {
    fn from(value: CliResizeOrientation) -> Self {
        match value {
            CliResizeOrientation::Horizontal => Self::Horizontal,
            CliResizeOrientation::Vertical => Self::Vertical,
            CliResizeOrientation::Smart => Self::Smart,
        }
    }
}

#[derive(Debug, Clone, Args)]
#[group(required = true, multiple = false)]
struct LayoutFileSelection {
    /// Layout file path.
    #[arg(value_name = "PATH")]
    path: Option<PathBuf>,
    /// Use Rift's master file (~/.rift/layout.ron).
    #[arg(long)]
    master: bool,
}

#[derive(Subcommand)]
enum SpaceCommands {
    /// Turn window management on or off for the current macOS Space
    ToggleActivated,
    /// Switch to an adjacent macOS desktop
    Switch {
        /// Direction to switch (left, right, up, down)
        direction: String,
    },
}

#[derive(Subcommand)]
enum WorkspaceCommands {
    /// Switch to next workspace
    Next { skip_empty: Option<bool> },
    /// Switch to previous workspace
    Prev { skip_empty: Option<bool> },
    /// Switch to specific workspace
    Switch { workspace_id: usize },
    /// Move current window to workspace
    MoveWindow {
        workspace_id: usize,
        /// Switch to the destination workspace after moving the window.
        #[arg(long)]
        follow: bool,
        window_id: Option<u32>,
    },
    /// Create a new workspace
    Create,
    /// Return to the previously active workspace
    Last,
    /// Set layout mode for a workspace (or active workspace when omitted)
    SetLayout {
        /// Workspace index (0-based). Defaults to active workspace if omitted.
        #[arg(long)]
        workspace_id: Option<usize>,
        /// Layout mode: traditional, bsp, stack, master_stack, scrolling, floating
        mode: String,
    },
}

#[derive(Subcommand)]
enum LayoutCommands {
    /// Select the group that contains the current selection
    Ascend,
    /// Select a child of the current group
    Descend,
    /// Move the selected node in a direction
    MoveNode { direction: String },
    /// Group the selected window with its neighbor in the chosen direction
    JoinWindow { direction: String },
    /// Join with a neighbor, or unjoin when the selected window is already joined
    ConsumeOrExpelWindow { direction: String },
    /// Toggle stacked state for the selected container
    ToggleStack,
    /// Switch between horizontal and vertical arrangements
    ToggleOrientation,
    /// Even out split sizes along each axis (bsp, traditional, and scrolling layouts)
    Balance,
    /// Unjoin previously joined windows
    Unjoin,
    /// Switch focus between tiled and floating windows
    ToggleFocusFloat,
    /// Change how much space the main area occupies in Master Stack
    AdjustMasterRatio { delta: f64 },
    /// Change how many windows share the main area in Master Stack
    AdjustMasterCount { delta: i32 },
    /// Move the selected window into the main area in Master Stack
    PromoteToMaster,
    /// Swap the first main window with the first supporting window in Master Stack
    SwapMasterStack,
    /// Rotate windows toward the first main position in Master Stack
    RotateMasterStackNext,
    /// Rotate windows away from the first main position in Master Stack
    RotateMasterStackPrev,
    /// Swap two windows by window id (`WindowId { pid: ..., idx: ... }`)
    SwapWindows { a: String, b: String },
    /// Scroll the strip by a normalized delta (scrolling layout only)
    ScrollStrip { delta: f64 },
    /// Snap the strip to the nearest column boundary (scrolling layout only)
    SnapStrip,
    /// Switch to the next preset column width (scrolling layout only).
    SwitchPresetColumnWidth {
        #[arg(long)]
        backwards: bool,
    },
    /// Toggle centering of the selected column in scrolling layout.
    /// If invoked again on the same selection, centering is removed.
    CenterSelection,
}

#[derive(Subcommand)]
enum ConfigCommands {
    /// Turn animations on or off
    SetAnimate { value: String },
    /// Set the animation duration in seconds
    SetAnimationDuration { value: f64 },
    /// Set the animation frame rate
    SetAnimationFps { value: f64 },
    /// Set the motion style (spring, linear, ease_out_cubic, etc.)
    SetAnimationEasing { value: String },

    /// Choose whether the pointer moves to the newly focused window
    SetMouseFollowsFocus {
        #[arg(action = clap::ArgAction::Set)]
        value: bool,
    },
    /// Show or hide the pointer after focus changes
    SetMouseHidesOnFocus {
        #[arg(action = clap::ArgAction::Set)]
        value: bool,
    },
    /// Enable or disable focusing windows under the pointer
    SetFocusFollowsMouse {
        #[arg(action = clap::ArgAction::Set)]
        value: bool,
    },

    /// Set the distance between overlapping windows in Stack
    SetStackOffset { value: f64 },
    /// Set the default stack orientation behavior. Value should be one of:
    /// "perpendicular", "same", "horizontal", or "vertical"
    SetStackDefaultOrientation { value: String },
    /// Set the outer gap on each screen edge
    SetOuterGaps {
        top: f64,
        left: f64,
        bottom: f64,
        right: f64,
    },
    /// Set the horizontal and vertical gaps between windows
    SetInnerGaps { horizontal: f64, vertical: f64 },

    /// Name workspaces in the order they appear
    SetWorkspaceNames { names: Vec<String> },

    /// Change one setting by its path. For example, `rift-cli execute config set settings.animate true`
    /// turns on animations.
    Set {
        /// Dot-separated key path (e.g. settings.animate or settings.layout.gaps.outer.top)
        key: String,
        /// Value should be valid JSON (true, 1, "string", {"a":1}), but if it's not valid JSON
        /// it will be treated as a string.
        value: String,
    },

    /// Show the current settings as JSON
    Get,

    /// Write the current settings to the active configuration file
    Save,

    /// Read and validate the file. If validation fails, Rift keeps the previous settings
    Reload,
}

#[derive(Subcommand)]
enum MissionControlCommands {
    /// Show all workspaces in Overview
    ShowAll,
    /// Open the same Overview as show-all. Press F to fit the selected workspace
    ShowCurrent,
    /// Close Overview
    Dismiss,
}

#[derive(Args)]
#[group(required = true, multiple = false)]
struct DisplaySelectionArgs {
    /// Direction relative to the current display (left, right, up, down).
    #[arg(long)]
    direction: Option<String>,
    /// Cycle relative to the current display in display order (next, prev).
    #[arg(long)]
    cycle: Option<String>,
    /// Display index (0-based).
    #[arg(long)]
    index: Option<usize>,
    /// Display UUID.
    #[arg(long)]
    uuid: Option<String>,
}

impl DisplaySelectionArgs {
    fn into_selector(self) -> Result<DisplaySelector, String> {
        if let Some(direction) = self.direction {
            Ok(DisplaySelector::Direction(direction.parse()?))
        } else if let Some(cycle) = self.cycle {
            let cycle = match cycle.trim().to_ascii_lowercase().as_str() {
                "next" => rift_protocol::DisplayCycle::Next,
                "prev" | "previous" => rift_protocol::DisplayCycle::Prev,
                other => {
                    return Err(format!(
                        "Invalid display cycle '{}'; expected 'next' or 'prev'",
                        other
                    ));
                }
            };
            Ok(DisplaySelector::Cycle(cycle))
        } else if let Some(index) = self.index {
            Ok(DisplaySelector::Index(index))
        } else if let Some(uuid) = self.uuid {
            Ok(DisplaySelector::Uuid(uuid))
        } else {
            Err(
                "display selection requires exactly one of --direction, --cycle, --index, or --uuid"
                    .to_string(),
            )
        }
    }
}

#[derive(Subcommand)]
enum DisplayCommands {
    /// Focus a display by direction, index, or UUID.
    Focus {
        #[command(flatten)]
        display: DisplaySelectionArgs,
    },
    /// Move the mouse cursor to a display by direction, index, or UUID.
    MoveMouse {
        #[command(flatten)]
        display: DisplaySelectionArgs,
    },
    // Kept for CLI compatibility; prefer `move-mouse --index`.
    /// Move mouse cursor to a display by index (0-based)
    MoveMouseToIndex {
        /// Display index (0-based)
        index: usize,
    },
    /// Move mouse cursor to a display by UUID
    MoveMouseToUuid {
        /// Display UUID
        uuid: String,
    },
    /// Move a window to a display by direction, index, or UUID.
    MoveWindow {
        #[command(flatten)]
        display: DisplaySelectionArgs,
        /// Optional window id (window idx); defaults to the focused window if omitted.
        #[arg(long)]
        window_id: Option<u32>,
    },
    /// Move the active workspace to a display by direction, index, or UUID.
    MoveWorkspace {
        #[command(flatten)]
        display: DisplaySelectionArgs,
        /// Continue from the opposite edge for directional selectors.
        #[arg(long)]
        wrap_around: bool,
    },
}

#[derive(Subcommand)]
enum SubscribeCommands {
    /// Subscribe to Mach IPC events
    Mach {
        /// Event to subscribe to (workspace_changed, windows_changed, window_title_changed, focused_window_changed, stacks_changed, layout_changed, selection_changed, binding_mode_changed, config_changed, displays_changed, *)
        event: String,
    },
    /// Subscribe to events via CLI command execution
    Cli {
        /// Event to subscribe to (workspace_changed, windows_changed, window_title_changed, focused_window_changed, stacks_changed, layout_changed, selection_changed, binding_mode_changed, config_changed, displays_changed, *)
        #[arg(long)]
        event: String,
        /// Command to execute when event occurs
        #[arg(long)]
        command: String,
        /// Arguments to pass to command (event data will be appended as JSON)
        #[arg(long, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Unsubscribe from Mach IPC events
    UnsubMach {
        /// Event to unsubscribe from
        event: String,
    },
    /// Unsubscribe from CLI events
    UnsubCli {
        /// Event to unsubscribe from
        event: String,
    },
    /// List current CLI subscriptions
    ListCli,
}

fn main() {
    sigpipe::reset();
    let cli = Cli::parse();

    let request = match cli.command {
        Commands::Service { .. } => {
            println!(
                "service commands have been moved to the `rift` binary. (ie `rift service install`)"
            );
            process::exit(0);
        }
        Commands::Subscribe {
            subscribe: SubscribeCommands::Mach { event },
        } => {
            if let Err(e) = run_mach_subscription(event) {
                eprintln!("Communication error: {}", e);
                eprintln!("Hint: ensure the rift service is running (try `rift service start`).");
                process::exit(1);
            }
            process::exit(0);
        }
        command => match build_request(command) {
            Ok(req) => req,
            Err(e) => {
                eprintln!("Error: {}", e);
                process::exit(1);
            }
        },
    };

    let client = match RiftMachClient::connect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to connect to rift: {}", e);
            process::exit(1);
        }
    };

    // Send request and handle response.
    match client.send_request(&request) {
        Ok(resp) => match resp {
            RiftResponse::Success { data } => {
                if let Err(e) = write_json(
                    &data,
                    std::env::var("RIFT_CLI_PRETTY").map(|v| v != "0").unwrap_or(false),
                ) {
                    eprintln!("Failed to handle response: {}", e);
                    process::exit(1);
                }
            }
            RiftResponse::Error { error } => {
                match serde_json::to_string_pretty(&error) {
                    Ok(pretty) => eprintln!("{}", pretty),
                    Err(_) => eprintln!("Error: {}", error),
                }
                process::exit(1);
            }
            _ => {
                eprintln!("Received an unknown response shape from rift");
                process::exit(1);
            }
        },
        Err(e) => {
            eprintln!("Communication error: {}", e);
            eprintln!("Hint: ensure the rift service is running (try `rift service start`).");
            process::exit(1);
        }
    }
}

fn build_request(command: Commands) -> Result<RiftRequest, String> {
    match command {
        Commands::Settings => Ok(RiftRequest::ExecuteCommand {
            command: RiftCommand::Reactor(ReactorCommand::OpenSettings),
        }),
        Commands::Query { query } => build_query_request(query),
        Commands::Execute { command } => build_execute_request(command),
        Commands::Subscribe { subscribe } => build_subscribe_request(subscribe),
        Commands::Service { .. } => Err(
            "Service commands are handled locally and should not be sent to the rift server."
                .to_string(),
        ),
    }
}

fn build_query_request(query: QueryCommands) -> Result<RiftRequest, String> {
    match query {
        QueryCommands::Workspaces {
            scope: SpaceScopeArgs { space_id, display },
        } => match display {
            Some(display_uuid) => Ok(RiftRequest::GetWorkspacesForDisplay { display_uuid }),
            None => Ok(RiftRequest::GetWorkspaces { space_id }),
        },
        QueryCommands::Windows {
            scope: SpaceScopeArgs { space_id, display },
        } => match display {
            Some(display_uuid) => Ok(RiftRequest::GetWindowsForDisplay { display_uuid }),
            None => Ok(RiftRequest::GetWindows { space_id }),
        },
        QueryCommands::Displays => Ok(RiftRequest::GetDisplays),
        QueryCommands::Window { window_id } => {
            let window_id = parse_window_id(&window_id)?;
            Ok(RiftRequest::GetWindowInfo { window_id })
        }
        QueryCommands::Applications => Ok(RiftRequest::GetApplications),
        QueryCommands::Layout {
            scope: SpaceScopeArgs { space_id, display },
            workspace_id,
        } => match display {
            Some(display_uuid) => {
                Ok(RiftRequest::GetLayoutStateForDisplay { display_uuid, workspace_id })
            }
            None => Ok(RiftRequest::GetLayoutState { space_id, workspace_id }),
        },
        QueryCommands::WorkspaceLayout {
            scope: SpaceScopeArgs { space_id, display },
            workspace_id,
        } => match display {
            Some(display_uuid) => {
                Ok(RiftRequest::GetWorkspaceLayoutsForDisplay { display_uuid, workspace_id })
            }
            None => Ok(RiftRequest::GetWorkspaceLayouts { space_id, workspace_id }),
        },
        QueryCommands::BindingMode => Ok(RiftRequest::GetBindingMode),
        QueryCommands::Metrics => Ok(RiftRequest::GetMetrics),
    }
}

fn build_subscribe_request(sub: SubscribeCommands) -> Result<RiftRequest, String> {
    match sub {
        SubscribeCommands::Mach { .. } => unreachable!("handled in main"),
        SubscribeCommands::Cli { event, command, args } => Ok(RiftRequest::SubscribeCli {
            event: event.parse()?,
            command,
            args,
        }),
        SubscribeCommands::UnsubMach { event } => {
            Ok(RiftRequest::Unsubscribe { event: event.parse()? })
        }
        SubscribeCommands::UnsubCli { event } => {
            Ok(RiftRequest::UnsubscribeCli { event: event.parse()? })
        }
        SubscribeCommands::ListCli => Ok(RiftRequest::ListCliSubscriptions),
    }
}

fn build_execute_request(execute: ExecuteCommands) -> Result<RiftRequest, String> {
    let command = match execute {
        ExecuteCommands::BindingMode { mode } => {
            RiftCommand::Reactor(ReactorCommand::BindingMode(mode))
        }
        ExecuteCommands::Window { window_cmd } => map_window_command(window_cmd)?,
        ExecuteCommands::Workspace { workspace_cmd } => map_workspace_command(workspace_cmd)?,
        ExecuteCommands::Layout { layout_cmd } => map_layout_command(layout_cmd)?,
        ExecuteCommands::Config { config_cmd } => map_config_command(config_cmd)?,
        ExecuteCommands::MissionControl { mission_cmd } => {
            map_mission_control_command(mission_cmd)?
        }
        ExecuteCommands::Display { display_cmd } => map_display_command(display_cmd)?,
        ExecuteCommands::Space { space_cmd } => map_space_command(space_cmd)?,
        ExecuteCommands::SaveAndExit => RiftCommand::Reactor(ReactorCommand::SaveAndExit),
        ExecuteCommands::SaveLayout { file } => {
            let path = if file.master {
                rift_wm::common::config::restore_file()
            } else {
                absolute_layout_path(file.path.expect("clap requires either PATH or --master"))?
            };
            RiftCommand::Reactor(ReactorCommand::SaveLayout { path })
        }
        ExecuteCommands::LoadLayout { file, scope } => {
            let (path, source) = if file.master {
                (
                    rift_wm::common::config::restore_file(),
                    layout::RestoreSource::CurrentSpace,
                )
            } else {
                (
                    absolute_layout_path(
                        file.path.expect("clap requires either PATH or --master"),
                    )?,
                    layout::RestoreSource::SavedActiveSpace,
                )
            };
            layout::LayoutEngine::validate_file(path.clone()).map_err(|error| {
                format!("could not load layout file at {}: {error}", path.display())
            })?;
            let scope = match scope {
                CliRestoreScope::Workspace => layout::RestoreScope::Workspace,
                CliRestoreScope::Space => layout::RestoreScope::Space,
                CliRestoreScope::Displays => layout::RestoreScope::Displays,
            };
            RiftCommand::Reactor(ReactorCommand::RestoreLayout { path, scope, source })
        }
        ExecuteCommands::Debug => RiftCommand::Reactor(ReactorCommand::Debug),
        ExecuteCommands::Serialize => RiftCommand::Reactor(ReactorCommand::Serialize),
        #[allow(deprecated)]
        ExecuteCommands::ToggleSpaceActivated => {
            eprintln!("this command is deprecated, use rift-cli execute space toggle-activated");
            RiftCommand::Reactor(ReactorCommand::ToggleSpaceActivated)
        }
        ExecuteCommands::ShowTiming => RiftCommand::Metrics(MetricsCommand::ShowTiming),
    };

    if let RiftCommand::Config(ConfigCommand::GetConfig) = &command {
        return Ok(RiftRequest::GetConfig);
    }

    Ok(RiftRequest::ExecuteCommand { command })
}

fn absolute_layout_path(path: PathBuf) -> Result<PathBuf, String> {
    if path.is_absolute() {
        Ok(path)
    } else {
        std::env::current_dir()
            .map(|current_dir| current_dir.join(path))
            .map_err(|error| format!("could not resolve layout path: {error}"))
    }
}

fn map_window_command(cmd: WindowCommands) -> Result<RiftCommand, String> {
    match cmd {
        WindowCommands::Next => Ok(RiftCommand::Layout(LayoutCommand::NextWindow)),
        WindowCommands::Prev => Ok(RiftCommand::Layout(LayoutCommand::PrevWindow)),
        WindowCommands::Cycle { backwards } => {
            Ok(RiftCommand::Reactor(ReactorCommand::CycleWorkspaceWindows {
                backwards,
            }))
        }
        WindowCommands::CycleStack { backwards } => {
            Ok(RiftCommand::Reactor(ReactorCommand::CycleStackWindows {
                backwards,
            }))
        }
        WindowCommands::Focus {
            direction,
            window_id,
            window_server_id,
        } => match (direction, window_id) {
            (Some(direction), None) => {
                Ok(RiftCommand::Layout(LayoutCommand::MoveFocus(direction.parse()?)))
            }
            (None, Some(window_id)) => Ok(RiftCommand::Reactor(ReactorCommand::FocusWindow {
                window_id: parse_window_id(&window_id)?.into(),
                window_server_id: window_server_id
                    .as_deref()
                    .map(parse_window_server_id)
                    .map(|result| result.map(|id| id.as_u32()))
                    .transpose()?,
            })),
            (None, None) => Err("window focus requires a direction or --window-id".to_string()),
            (Some(_), Some(_)) => {
                Err("window focus accepts either a direction or --window-id, not both".to_string())
            }
        },
        WindowCommands::ToggleFloat => Ok(RiftCommand::Layout(LayoutCommand::ToggleWindowFloating)),
        WindowCommands::ToggleFullscreen => {
            Ok(RiftCommand::Layout(LayoutCommand::ToggleFullscreen))
        }
        WindowCommands::ToggleFullscreenWithinGaps => {
            Ok(RiftCommand::Layout(LayoutCommand::ToggleFullscreenWithinGaps))
        }
        WindowCommands::ResizeGrow { orientation } => Ok(RiftCommand::Layout(
            LayoutCommand::ResizeWindowGrow(orientation.into()),
        )),
        WindowCommands::ResizeShrink { orientation } => Ok(RiftCommand::Layout(
            LayoutCommand::ResizeWindowShrink(orientation.into()),
        )),
        WindowCommands::ResizeBy { amount } => {
            Ok(RiftCommand::Layout(LayoutCommand::ResizeWindowBy { amount }))
        }
        WindowCommands::Close { window_id } => {
            let window_server_id = window_id.as_deref().map(parse_window_server_id).transpose()?;
            Ok(RiftCommand::Reactor(ReactorCommand::CloseWindow {
                window_server_id: window_server_id.map(|id| id.as_u32()),
            }))
        }
    }
}

fn parse_window_server_id(input: &str) -> Result<WindowServerId, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("window_server_id cannot be empty".to_string());
    }

    let value = if trimmed.starts_with("0x") {
        u32::from_str_radix(trimmed.trim_start_matches("0x"), 16)
            .map_err(|_| format!("Invalid hexadecimal window server id: {}", trimmed))?
    } else {
        trimmed.parse().map_err(|_| format!("Invalid window server id: {}", trimmed))?
    };
    Ok(WindowServerId::new(value))
}

fn parse_window_id(input: &str) -> Result<rift_protocol::WindowId, String> {
    let input = input.trim();
    if let Ok(window_id) = serde_json::from_str(input) {
        return Ok(window_id);
    }
    if let Ok(window_id) = input.parse() {
        return Ok(window_id);
    }

    Err(format!(
        "Invalid window id '{}'; expected `{{\"pid\":123,\"idx\":456}}` or `WindowId {{ pid: 123, idx: 456 }}`",
        input
    ))
}

fn parse_layout_mode(value: &str) -> Result<LayoutMode, String> {
    let value = value.trim().to_ascii_lowercase();
    value.parse().map_err(|_| {
        format!(
            "Invalid layout mode '{}'; must be traditional, bsp, stack, master_stack, scrolling, or floating",
            value
        )
    })
}

fn map_workspace_command(cmd: WorkspaceCommands) -> Result<RiftCommand, String> {
    Ok(RiftCommand::Layout(match cmd {
        WorkspaceCommands::Next { skip_empty } => LayoutCommand::NextWorkspace(skip_empty),
        WorkspaceCommands::Prev { skip_empty } => LayoutCommand::PrevWorkspace(skip_empty),
        WorkspaceCommands::Switch { workspace_id } => {
            LayoutCommand::SwitchToWorkspace(workspace_id)
        }
        WorkspaceCommands::MoveWindow {
            workspace_id,
            follow,
            window_id,
        } => LayoutCommand::MoveWindowToWorkspace {
            workspace: WorkspaceSelector::Index(workspace_id),
            follow,
            window_id,
        },
        WorkspaceCommands::Create => LayoutCommand::CreateWorkspace,
        WorkspaceCommands::Last => LayoutCommand::SwitchToLastWorkspace,
        WorkspaceCommands::SetLayout { workspace_id, mode } => {
            let mode = parse_layout_mode(&mode)?;
            LayoutCommand::SetWorkspaceLayout { workspace: workspace_id, mode }
        }
    }))
}

fn map_layout_command(cmd: LayoutCommands) -> Result<RiftCommand, String> {
    Ok(RiftCommand::Layout(match cmd {
        LayoutCommands::Ascend => LayoutCommand::Ascend,
        LayoutCommands::Descend => LayoutCommand::Descend,
        LayoutCommands::MoveNode { direction } => LayoutCommand::MoveNode(direction.parse()?),
        LayoutCommands::JoinWindow { direction } => LayoutCommand::JoinWindow(direction.parse()?),
        LayoutCommands::ConsumeOrExpelWindow { direction } => {
            LayoutCommand::ConsumeOrExpelWindow(direction.parse()?)
        }
        LayoutCommands::ToggleStack => LayoutCommand::ToggleStack,
        LayoutCommands::ToggleOrientation => LayoutCommand::ToggleOrientation,
        LayoutCommands::Balance => LayoutCommand::Balance,
        LayoutCommands::Unjoin => LayoutCommand::UnjoinWindows,
        LayoutCommands::ToggleFocusFloat => LayoutCommand::ToggleFocusFloating,
        LayoutCommands::AdjustMasterRatio { delta } => LayoutCommand::AdjustMasterRatio(delta),
        LayoutCommands::AdjustMasterCount { delta } => LayoutCommand::AdjustMasterCount { delta },
        LayoutCommands::PromoteToMaster => LayoutCommand::PromoteToMaster,
        LayoutCommands::SwapMasterStack => LayoutCommand::SwapMasterStack,
        LayoutCommands::RotateMasterStackNext => LayoutCommand::RotateMasterStackNext,
        LayoutCommands::RotateMasterStackPrev => LayoutCommand::RotateMasterStackPrev,
        LayoutCommands::SwapWindows { a, b } => {
            LayoutCommand::SwapWindows(parse_window_id(&a)?.into(), parse_window_id(&b)?.into())
        }
        LayoutCommands::ScrollStrip { delta } => LayoutCommand::ScrollStrip { delta },
        LayoutCommands::SnapStrip => LayoutCommand::SnapStrip,
        LayoutCommands::SwitchPresetColumnWidth { backwards } => {
            LayoutCommand::SwitchPresetColumnWidth { backwards }
        }
        LayoutCommands::CenterSelection => LayoutCommand::CenterSelection,
    }))
}

fn map_config_command(cmd: ConfigCommands) -> Result<RiftCommand, String> {
    let cfg_cmd = match cmd {
        ConfigCommands::SetAnimate { value } => {
            let bool_value = match value.to_lowercase().as_str() {
                "true" | "on" => true,
                "false" | "off" => false,
                _ => return Err(format!("Invalid boolean value: {}. Use true/false", value)),
            };
            ConfigCommand::SetAnimate(bool_value)
        }
        ConfigCommands::SetAnimationDuration { value } => {
            ConfigCommand::SetAnimationDuration(value)
        }
        ConfigCommands::SetAnimationFps { value } => ConfigCommand::SetAnimationFps(value),
        ConfigCommands::SetAnimationEasing { value } => {
            let easing: AnimationEasing = serde_json::from_value(Value::String(value.clone()))
                .map_err(|_| format!("Invalid animation easing: {value}"))?;
            ConfigCommand::SetAnimationEasing(easing)
        }
        ConfigCommands::SetMouseFollowsFocus { value } => {
            ConfigCommand::SetMouseFollowsFocus(value)
        }
        ConfigCommands::SetMouseHidesOnFocus { value } => {
            ConfigCommand::SetMouseHidesOnFocus(value)
        }
        ConfigCommands::SetFocusFollowsMouse { value } => {
            ConfigCommand::SetFocusFollowsMouse(value)
        }
        ConfigCommands::SetStackOffset { value } => ConfigCommand::SetStackOffset(value),
        ConfigCommands::SetStackDefaultOrientation { value } => ConfigCommand::Set {
            key: "settings.layout.stack.default_orientation".to_string(),
            value: Value::String(value),
        },
        ConfigCommands::SetOuterGaps { top, left, bottom, right } => {
            ConfigCommand::SetOuterGaps { top, left, bottom, right }
        }
        ConfigCommands::SetInnerGaps { horizontal, vertical } => {
            ConfigCommand::SetInnerGaps { horizontal, vertical }
        }
        ConfigCommands::SetWorkspaceNames { names } => ConfigCommand::SetWorkspaceNames(names),
        ConfigCommands::Set { key, value } => {
            let parsed_value: Value = match serde_json::from_str(&value) {
                Ok(v) => v,
                Err(_) => Value::String(value.clone()),
            };
            ConfigCommand::Set { key, value: parsed_value }
        }
        ConfigCommands::Get => ConfigCommand::GetConfig,
        ConfigCommands::Save => ConfigCommand::SaveConfig,
        ConfigCommands::Reload => ConfigCommand::ReloadConfig,
    };

    Ok(RiftCommand::Config(cfg_cmd))
}

fn map_mission_control_command(cmd: MissionControlCommands) -> Result<RiftCommand, String> {
    Ok(RiftCommand::Reactor(match cmd {
        MissionControlCommands::ShowAll => ReactorCommand::ShowMissionControlAll,
        MissionControlCommands::ShowCurrent => ReactorCommand::ShowMissionControlCurrent,
        MissionControlCommands::Dismiss => ReactorCommand::DismissMissionControl,
    }))
}

fn map_space_command(cmd: SpaceCommands) -> Result<RiftCommand, String> {
    let command = match cmd {
        SpaceCommands::ToggleActivated => ReactorCommand::ToggleSpaceActivated,
        SpaceCommands::Switch { direction } => ReactorCommand::SwitchSpace(direction.parse()?),
    };

    Ok(RiftCommand::Reactor(command))
}

fn map_display_command(cmd: DisplayCommands) -> Result<RiftCommand, String> {
    Ok(RiftCommand::Reactor(match cmd {
        DisplayCommands::Focus { display } => {
            let selector = display.into_selector()?;
            ReactorCommand::FocusDisplay(selector)
        }
        DisplayCommands::MoveMouse { display } => {
            ReactorCommand::MoveMouseToDisplay(display.into_selector()?)
        }
        DisplayCommands::MoveMouseToIndex { index } => {
            ReactorCommand::MoveMouseToDisplay(DisplaySelector::Index(index))
        }
        DisplayCommands::MoveMouseToUuid { uuid } => {
            ReactorCommand::MoveMouseToDisplay(DisplaySelector::Uuid(uuid))
        }
        DisplayCommands::MoveWindow { display, window_id } => ReactorCommand::MoveWindowToDisplay {
            selector: display.into_selector()?,
            window_id,
        },
        DisplayCommands::MoveWorkspace { display, wrap_around } => {
            ReactorCommand::MoveWorkspaceToDisplay {
                selector: display.into_selector()?,
                wrap_around,
            }
        }
    }))
}

fn write_json<T: Serialize>(value: &T, pretty: bool) -> Result<(), String> {
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    let mut writer = io::BufWriter::new(&mut handle);

    if pretty {
        serde_json::to_writer_pretty(&mut writer, value).map_err(|e| e.to_string())?;
    } else {
        serde_json::to_writer(&mut writer, value).map_err(|e| e.to_string())?;
    }
    writer.write_all(b"\n").map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())
}

fn run_mach_subscription(event: String) -> Result<(), String> {
    let pretty = std::env::var("RIFT_CLI_PRETTY").map(|v| v != "0").unwrap_or(false);
    let client = RiftMachClient::connect().map_err(|e| e.to_string())?;
    let event_kind = event.parse()?;
    let subscription = client.subscribe(event_kind).map_err(|e| e.to_string())?;

    loop {
        let event_payload = subscription.recv_event().map_err(|e| e.to_string())?;
        // Exit cleanly when output is closed by the consumer.
        if let Err(e) = write_json(&event_payload, pretty) {
            if e.contains("Broken pipe") {
                return Ok(());
            }
            return Err(format!("Failed to write event output: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_directions_are_fallible_and_case_insensitive() {
        let move_node =
            |s: &str| map_layout_command(LayoutCommands::MoveNode { direction: s.into() });
        assert!(move_node("sideways").is_err());
        assert!(matches!(
            move_node(" LEFT "),
            Ok(RiftCommand::Layout(LayoutCommand::MoveNode(
                layout::Direction::Left
            )))
        ));
    }

    #[test]
    fn execute_requests_use_typed_protocol_commands() {
        let request = build_execute_request(ExecuteCommands::Window {
            window_cmd: WindowCommands::Next,
        })
        .unwrap();

        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({
                "execute_command": { "command": { "layout": "next_window" } }
            })
        );
    }

    #[test]
    fn cycle_stack_cli_round_trips_as_a_distinct_reactor_command() {
        for backwards in [false, true] {
            let mut args = vec!["rift-cli", "execute", "window", "cycle-stack"];
            if backwards {
                args.push("--backwards");
            }
            let Commands::Execute { command } = Cli::try_parse_from(args).unwrap().command else {
                panic!("expected execute");
            };
            let request = build_execute_request(command).unwrap();
            let json = serde_json::to_value(request).unwrap();
            assert_eq!(
                json["execute_command"]["command"]["reactor"]["cycle_stack_windows"]["backwards"],
                backwards
            );
            assert_eq!(
                serde_json::from_value::<RiftRequest>(json).unwrap(),
                RiftRequest::ExecuteCommand {
                    command: RiftCommand::Reactor(ReactorCommand::CycleStackWindows { backwards }),
                }
            );
        }
    }

    #[test]
    fn config_commands_are_not_embedded_as_json_strings() {
        let request = build_execute_request(ExecuteCommands::Config {
            config_cmd: ConfigCommands::SetAnimate { value: "true".into() },
        })
        .unwrap();

        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({
                "execute_command": { "command": { "config": { "set_animate": true } } }
            })
        );
    }
}
