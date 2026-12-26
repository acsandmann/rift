//! The WM Controller handles major events like enabling and disabling the
//! window manager on certain spaces and launching app threads. It also
//! controls hotkey registration.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dispatchr::queue;
use dispatchr::time::Time;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};
use objc2_foundation::NSObjectProtocol;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use strum::VariantNames;
use tracing::{debug, error, info, instrument, warn};

use crate::common::config::WorkspaceSelector;
use crate::sys::app::{ApplicationObservation, LaunchProperty, pid_t};

pub type Sender = actor::Sender<WmEvent>;

const APP_LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);
/// Login reopens many apps at once, so ones found at startup get longer.
const STARTUP_LAUNCH_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppDiscoverySource {
    Process,
    WindowServer,
}

fn should_spawn_app(policy: NSApplicationActivationPolicy, source: AppDiscoverySource) -> bool {
    match policy {
        NSApplicationActivationPolicy::Regular => true,
        NSApplicationActivationPolicy::Accessory => source == AppDiscoverySource::WindowServer,
        NSApplicationActivationPolicy::Prohibited => false,
        _ => false,
    }
}

type Receiver = actor::Receiver<WmEvent>;

use self::WmCmd::*;
use crate::actor::app::{AppInfo, AppThreadHandle, Request};
use crate::actor::spaces::ForwardedSpaceState;
use crate::actor::{self, config, input, mission_control, reactor};
use crate::layout_engine as layout;
use crate::model::tx_store::WindowTxStore;
use crate::sys::dispatch::{DispatchExt, ProcessExitWatch, on_proc_exit};
use crate::sys::screen::CoordinateConverter;

#[derive(Debug)]
pub enum WmEvent {
    DiscoverRunningApps,
    AppEventsRegistered,
    AppLaunch(pid_t, AppInfo, AppDiscoverySource),
    AppGloballyActivated(pid_t),
    AppGloballyDeactivated(pid_t),
    AppReady(pid_t, u64),
    PendingAppExited(pid_t, u64),
    PendingAppExpired(pid_t, u64),
    AppTerminated(pid_t, AppThreadHandle),
    AppExited(pid_t, AppThreadHandle),
    SpaceStateUpdated(ForwardedSpaceState, CoordinateConverter),
    PowerStateChanged(bool),
    KeyboardLayoutChanged,
    OverviewChanged,
    OverviewActivationTarget(reactor::OverviewTarget),
    OverviewFocusOutcome(Instant, bool),
    ConfigUpdated(Arc<crate::common::config::Config>),
    Command(WmCommand),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum WmCommand {
    Wm(WmCmd),
    ConfiguredLayout(ConfiguredLayoutCommand),
    ReactorCommand(reactor::Command),
    Sequence(Vec<WmCommand>),
}

impl WmCommand {
    pub fn steps(&self) -> Box<dyn Iterator<Item = &WmCommand> + '_> {
        match self {
            WmCommand::Sequence(commands) => Box::new(commands.iter().flat_map(WmCommand::steps)),
            command => Box::new(std::iter::once(command)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ConfiguredLayoutCommand {
    ToggleWindowFloating(rift_protocol::ToggleWindowFloatingOptions),
    SwitchPresetColumnWidth,
}

#[derive(
    Debug,
    Clone,
    Serialize,
    Deserialize,
    PartialEq,
    Eq,
    strum_macros::VariantNames,
    rift_config_derive::CommandCatalog,
)]
#[serde(rename_all = "snake_case")]
pub enum WmCmd {
    #[command(group = 2, label = "Toggle tiling", order = 40)]
    ToggleSpaceActivated,
    #[command(
        label = "Run command",
        order = 45,
        sample = "Self::Exec(ExecCmd::String(String::new()))"
    )]
    Exec(ExecCmd),
    #[command(order = 46)]
    ReloadConfig,
    #[command(
        label = "Switch to keymap",
        order = 44,
        sample = "Self::BindingMode(\"default\".into())"
    )]
    BindingMode(String),

    #[command(group = 2, order = 31)]
    NextWorkspace,
    #[command(group = 2, label = "Previous workspace", order = 32)]
    PrevWorkspace,
    #[command(
        group = 2,
        order = 29,
        sample = "Self::SwitchToWorkspace(WorkspaceSelector::Index(0))"
    )]
    SwitchToWorkspace(WorkspaceSelector),
    #[command(
        group = 2,
        order = 30,
        sample = "Self::MoveWindowToWorkspace(WorkspaceSelector::Index(0))"
    )]
    MoveWindowToWorkspace(WorkspaceSelector),
    #[command(group = 2, order = 34)]
    CreateWorkspace,
    #[command(group = 2, label = "Last workspace", order = 33)]
    SwitchToLastWorkspace,

    #[command(group = 5, label = "Show all workspaces", order = 41)]
    ShowMissionControlAll,
    #[command(group = 5, label = "Show current workspace", order = 42)]
    ShowMissionControlCurrent,
    #[command(group = 5, label = "Dismiss overview", order = 43)]
    DismissMissionControl,
    #[command(group = 0, order = 11)]
    CloseWindow,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ExecCmd {
    String(String),
    Array(Vec<String>),
}

static BUILTIN_WM_CMD_VARIANTS: Lazy<Vec<String>> = Lazy::new(|| {
    WmCmd::VARIANTS
        .iter()
        .map(|v| {
            let mut out = String::with_capacity(v.len());
            for (i, ch) in v.chars().enumerate() {
                if ch.is_uppercase() {
                    if i != 0 {
                        out.push('_');
                    }
                    for lc in ch.to_lowercase() {
                        out.push(lc);
                    }
                } else {
                    out.push(ch);
                }
            }
            out
        })
        .collect()
});

impl WmCmd {
    pub fn snake_case_variants() -> &'static [String] { &BUILTIN_WM_CMD_VARIANTS }
}

pub struct Config {
    pub restore_file: PathBuf,
    pub config: Arc<crate::common::config::Config>,
}

pub struct WmController {
    config: Config,
    config_tx: config::Sender,
    events_tx: reactor::Sender,
    input_tx: input::Sender,
    stack_line_tx: Option<crate::actor::stack_line::Sender>,
    mission_control_tx: Option<mission_control::Sender>,
    window_tx_store: Option<WindowTxStore>,
    receiver: Receiver,
    sender: Sender,
    apps: AppLifecycle,
    pending: HashMap<pid_t, PendingApp>,
    next_observation: u64,
}

struct PendingApp {
    app: Retained<NSRunningApplication>,
    info: AppInfo,
    source: AppDiscoverySource,
    property: LaunchProperty,
    observation: u64,
    deadline: Instant,
    _ready: ApplicationObservation,
    _exit: ProcessExitWatch,
}

// Reserve before spawning; retain the reservation until AX resources are dropped.
#[derive(Default)]
struct AppLifecycle(HashMap<pid_t, (AppThreadHandle, AppPhase)>);

enum AppPhase {
    Active, // Includes initialization.
    Stopping(Option<(AppInfo, AppDiscoverySource)>),
}

impl AppLifecycle {
    fn reserve(
        &mut self,
        pid: pid_t,
        info: AppInfo,
        source: AppDiscoverySource,
    ) -> Option<(AppThreadHandle, actor::Receiver<Request>)> {
        if let Some((_, phase)) = self.0.get_mut(&pid) {
            if let AppPhase::Stopping(relaunch) = phase {
                let source = if relaunch
                    .as_ref()
                    .is_some_and(|(_, previous)| *previous == AppDiscoverySource::WindowServer)
                {
                    AppDiscoverySource::WindowServer
                } else {
                    source
                };
                *relaunch = Some((info, source));
            }
            return None;
        }
        let (handle, rx) = AppThreadHandle::channel();
        self.0.insert(pid, (handle.clone(), AppPhase::Active));
        Some((handle, rx))
    }

    fn terminate(&mut self, pid: pid_t, terminated: &AppThreadHandle) {
        if let Some((handle, phase)) = self.0.get_mut(&pid)
            && handle.same_actor(terminated)
            && matches!(phase, AppPhase::Active)
        {
            *phase = AppPhase::Stopping(None);
            _ = handle.send(Request::Terminate);
        }
    }

    fn exited(
        &mut self,
        pid: pid_t,
        handle: &AppThreadHandle,
    ) -> Option<Option<(AppInfo, AppDiscoverySource)>> {
        if !self.0.get(&pid)?.0.same_actor(handle) {
            return None;
        }
        Some(match self.0.remove(&pid)?.1 {
            AppPhase::Stopping(info) => info,
            _ => None,
        })
    }
}

impl WmController {
    pub fn new(
        config: Config,
        config_tx: config::Sender,
        events_tx: reactor::Sender,
        input_tx: input::Sender,
        stack_line_tx: crate::actor::stack_line::Sender,
        mission_control_tx: Option<crate::actor::mission_control::Sender>,
        window_tx_store: Option<WindowTxStore>,
    ) -> (Self, actor::Sender<WmEvent>) {
        let (sender, receiver) = actor::channel();
        let this = Self {
            config,
            config_tx,
            events_tx,
            input_tx,
            stack_line_tx: Some(stack_line_tx),
            mission_control_tx,
            window_tx_store,
            receiver,
            sender: sender.clone(),
            apps: AppLifecycle::default(),
            pending: HashMap::new(),
            next_observation: 0,
        };
        (this, sender)
    }

    pub async fn run(mut self) {
        while let Some((span, event)) = self.receiver.recv().await {
            let _guard = span.enter();
            self.handle_event(event);
        }
    }

    #[instrument(name = "wm_controller::handle_event", skip(self))]
    pub fn handle_event(&mut self, event: WmEvent) {
        debug!("handle_event");
        use reactor::Event;

        use self::WmCommand::*;
        use self::WmEvent::*;

        match event {
            OverviewActivationTarget(target) => {
                if let Some(tx) = &self.mission_control_tx {
                    tx.send(mission_control::Event::ActivationTarget(target));
                }
            }
            OverviewFocusOutcome(stamp, focused) => {
                if let Some(tx) = &self.mission_control_tx {
                    tx.send(mission_control::Event::FocusOutcome(stamp, focused));
                }
            }
            OverviewChanged => {
                if let Some(tx) = &self.mission_control_tx {
                    tx.send(mission_control::Event::RefreshCurrentWorkspace);
                }
            }
            SpaceStateUpdated(space_state, converter) => {
                self.events_tx.send(Event::SpaceStateChanged(space_state.clone()));
                if space_state.authoritative
                    && let Some(tx) = &self.mission_control_tx
                {
                    tx.send(mission_control::Event::DesktopDisplays(
                        space_state.screens.clone(),
                    ));
                }
                _ = self
                    .input_tx
                    .send(input::Request::SpaceStateUpdated(space_state.clone(), converter));
                if let Some(tx) = &self.stack_line_tx {
                    _ = tx.try_send(crate::actor::stack_line::Event::SpaceStateUpdated(
                        converter,
                        space_state,
                    ));
                }
            }
            AppEventsRegistered => {
                _ = self.input_tx.send(input::Request::EnableHotkeys);
                _ = self.input_tx.send(input::Request::SetEventProcessing(false));

                let sender = self.sender.clone();
                let input_tx = self.input_tx.clone();
                queue::main().after_f_s(
                    Time::new_after(Time::NOW, 250 * 1000000),
                    (sender, WmEvent::DiscoverRunningApps),
                    |(sender, event)| sender.send(event),
                );

                queue::main().after_f_s(
                    Time::new_after(Time::NOW, (250 + 350) * 1000000),
                    (input_tx, input::Request::SetEventProcessing(true)),
                    |(sender, event)| sender.send(event),
                );
            }
            DiscoverRunningApps => {
                // Apps still launching (as at login, when Rift starts while
                // apps reopen) are waited for like newly launched ones; without
                // a deadline they were dropped until next activated.
                let deadline = Instant::now() + STARTUP_LAUNCH_TIMEOUT;
                for app in NSWorkspace::sharedWorkspace().runningApplications().into_iter() {
                    if !should_spawn_app(app.activationPolicy(), AppDiscoverySource::Process) {
                        continue;
                    }
                    let info = AppInfo::from(&*app);
                    self.consider_app(app, info, AppDiscoverySource::Process, Some(deadline));
                }
            }
            AppLaunch(pid, info, source) => {
                self.new_app(pid, info, source, Some(Instant::now() + APP_LAUNCH_TIMEOUT));
            }
            AppGloballyActivated(pid) => {
                _ = self.input_tx.send(input::Request::EnforceHidden);
                self.events_tx.send(Event::ApplicationGloballyActivated(pid));
                self.retry_unattached_app(pid);
            }
            AppGloballyDeactivated(pid) => {
                self.events_tx.send(Event::ApplicationGloballyDeactivated(pid));
            }
            AppReady(pid, observation) => {
                if let Some(PendingApp {
                    app,
                    info,
                    source,
                    deadline,
                    _ready,
                    _exit,
                    ..
                }) = self.take_pending(pid, observation)
                {
                    drop((_ready, _exit));
                    self.consider_app(app, info, source, Some(deadline));
                }
            }
            PendingAppExited(pid, observation) | PendingAppExpired(pid, observation) => {
                self.take_pending(pid, observation);
            }
            AppTerminated(pid, handle) => {
                self.apps.terminate(pid, &handle);
            }
            AppExited(pid, handle) => {
                if let Some(relaunch) = self.apps.exited(pid, &handle) {
                    self.events_tx.send(Event::AppActorExited(pid, handle));
                    if let Some((info, source)) = relaunch {
                        self.new_app(pid, info, source, None);
                    }
                }
            }
            ConfigUpdated(new_cfg) => {
                if let Some(tx) = &self.mission_control_tx {
                    tx.send(mission_control::Event::Configure(
                        new_cfg.settings.ui.mission_control.clone(),
                        new_cfg.virtual_workspaces.mode
                            == crate::common::config::WorkspaceMode::Global,
                    ));
                }
                if !new_cfg.settings.ui.mission_control.enabled {
                    self.mission_control_tx.take();
                    self.input_tx.send(input::Request::ReleaseMissionControl);
                }
                self.config.config = new_cfg;

                _ = self.input_tx.send(input::Request::ConfigUpdated(self.config.config.clone()));
            }
            PowerStateChanged(is_low_power_mode) => {
                info!("Power state changed: low power mode = {}", is_low_power_mode);
                _ = self.input_tx.send(input::Request::SetLowPowerMode(is_low_power_mode));
            }
            KeyboardLayoutChanged => {
                _ = self.input_tx.send(input::Request::KeyboardLayoutChanged(
                    self.config.config.settings.ui.mission_control.clone(),
                ));
            }
            Command(Wm(ReloadConfig)) => self.reload_config(),
            Command(Wm(BindingMode(target))) => {
                _ = self.input_tx.send(input::Request::SetBindingMode(target));
            }
            Command(Wm(crate::actor::wm_controller::WmCmd::ToggleSpaceActivated)) => {
                self.events_tx.send(reactor::Event::Command(reactor::Command::Reactor(
                    reactor::ReactorCommand::ToggleSpaceActivated,
                )));
            }
            Command(Wm(NextWorkspace)) => {
                self.events_tx.send(reactor::Event::Command(reactor::Command::Layout(
                    layout::LayoutCommand::NextWorkspace(None),
                )));
            }
            Command(Wm(PrevWorkspace)) => {
                self.events_tx.send(reactor::Event::Command(reactor::Command::Layout(
                    layout::LayoutCommand::PrevWorkspace(None),
                )));
            }
            Command(Wm(SwitchToWorkspace(ws_sel))) => {
                let maybe_index: Option<usize> = match &ws_sel {
                    WorkspaceSelector::Index(i) => Some(*i),
                    WorkspaceSelector::Name(name) => self
                        .config
                        .config
                        .virtual_workspaces
                        .workspace_names
                        .iter()
                        .position(|n| n == name),
                };

                if let Some(workspace_index) = maybe_index {
                    self.events_tx.send(reactor::Event::Command(reactor::Command::Layout(
                        layout::LayoutCommand::SwitchToWorkspace(workspace_index),
                    )));
                } else {
                    tracing::warn!(
                        "Hotkey requested switch to workspace {:?} but it could not be resolved; ignoring",
                        ws_sel
                    );
                }
            }
            Command(Wm(MoveWindowToWorkspace(workspace))) => {
                self.events_tx.send(reactor::Event::Command(reactor::Command::Layout(
                    layout::LayoutCommand::MoveWindowToWorkspace {
                        workspace,
                        follow: false,
                        window_id: None,
                    },
                )));
            }
            Command(Wm(CreateWorkspace)) => {
                self.events_tx.send(reactor::Event::Command(reactor::Command::Layout(
                    layout::LayoutCommand::CreateWorkspace,
                )));
            }
            Command(Wm(SwitchToLastWorkspace)) => {
                self.events_tx.send(reactor::Event::Command(reactor::Command::Layout(
                    layout::LayoutCommand::SwitchToLastWorkspace,
                )));
            }
            // Deprecated Current spelling forwards to the canonical Overview.
            Command(Wm(ShowMissionControlAll | ShowMissionControlCurrent)) => {
                if let Some(tx) = &self.mission_control_tx {
                    let _ = tx.try_send(mission_control::Event::ShowAll);
                }
            }
            Command(Wm(DismissMissionControl)) => {
                if let Some(tx) = &self.mission_control_tx {
                    let _ = tx.try_send(mission_control::Event::Dismiss);
                }
            }
            Command(Wm(CloseWindow)) => {
                self.events_tx.send(reactor::Event::Command(reactor::Command::Reactor(
                    reactor::ReactorCommand::CloseWindow { window_server_id: None },
                )));
            }
            Command(Wm(Exec(cmd))) => {
                self.exec_cmd(cmd);
            }
            Command(ConfiguredLayout(ConfiguredLayoutCommand::ToggleWindowFloating(options))) => {
                self.events_tx.send(reactor::Event::Command(reactor::Command::Layout(
                    layout::LayoutCommand::ToggleWindowFloatingWithOptions(options),
                )));
            }
            Command(ConfiguredLayout(ConfiguredLayoutCommand::SwitchPresetColumnWidth)) => {
                self.events_tx.send(reactor::Event::Command(reactor::Command::Layout(
                    layout::LayoutCommand::SwitchPresetColumnWidth { backwards: false },
                )));
            }
            Command(ReactorCommand(cmd)) => {
                self.events_tx.send(reactor::Event::Command(cmd));
            }
            Command(Sequence(commands)) => {
                for command in commands {
                    self.handle_event(Command(command));
                }
            }
        }
    }

    /// Attaching fails while an app refuses AX requests; retry when the user activates it.
    fn retry_unattached_app(&mut self, pid: pid_t) {
        if self.apps.0.contains_key(&pid) {
            return;
        }
        let Some(running_app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        else {
            return;
        };
        let info = AppInfo::from(&*running_app);
        self.consider_app(running_app, info, AppDiscoverySource::Process, None);
    }

    fn new_app(
        &mut self,
        pid: pid_t,
        info: AppInfo,
        source: AppDiscoverySource,
        launch_deadline: Option<Instant>,
    ) {
        let Some(running_app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
        else {
            debug!(?pid, "Failed to resolve NSRunningApplication for new app");
            return;
        };
        self.consider_app(running_app, info, source, launch_deadline);
    }

    fn consider_app(
        &mut self,
        running_app: Retained<NSRunningApplication>,
        info: AppInfo,
        mut source: AppDiscoverySource,
        mut launch_deadline: Option<Instant>,
    ) {
        let pid = running_app.processIdentifier();
        // Leave Rift's own UI to AppKit; managing it through AX causes focus feedback loops.
        if pid <= 0 || pid == std::process::id() as pid_t || running_app.isTerminated() {
            return;
        }
        if let Some(pending) = self.pending.get(&pid)
            && pending.app.isEqual(Some(&running_app))
        {
            launch_deadline = Some(pending.deadline);
            if pending.source == AppDiscoverySource::WindowServer {
                source = AppDiscoverySource::WindowServer;
            }
        }
        let policy = running_app.activationPolicy();
        let prerequisite = if should_spawn_app(policy, source) {
            (!running_app.isFinishedLaunching()).then_some(LaunchProperty::FinishedLaunching)
        } else {
            // A new app can report Prohibited until it sets its activation policy,
            // including when its first window appears before the policy changes.
            if !matches!(
                policy,
                NSApplicationActivationPolicy::Accessory
                    | NSApplicationActivationPolicy::Prohibited
            ) || info.bundle_id.as_deref() == Some("com.apple.loginwindow")
            {
                return;
            }
            Some(LaunchProperty::ActivationPolicy)
        };
        if let Some(property) = prerequisite {
            if let Some(deadline) = launch_deadline.filter(|deadline| *deadline > Instant::now()) {
                self.defer_app(running_app, info, source, property, deadline);
            }
            return;
        }

        self.pending.remove(&pid);
        if let Some((handle, rx)) = self.apps.reserve(pid, info.clone(), source) {
            actor::app::spawn_app_thread(
                pid,
                info,
                self.events_tx.clone(),
                self.window_tx_store.clone(),
                self.sender.clone(),
                handle,
                rx,
            );
        }
    }

    fn defer_app(
        &mut self,
        app: Retained<NSRunningApplication>,
        info: AppInfo,
        source: AppDiscoverySource,
        property: LaunchProperty,
        deadline: Instant,
    ) {
        let pid = app.processIdentifier();
        if let Some(pending) = self.pending.get_mut(&pid)
            && pending.property == property
            && pending.app.isEqual(Some(&app))
        {
            pending.source = source;
            return;
        }
        self.pending.remove(&pid);
        self.next_observation += 1;
        let observation = self.next_observation;
        let sender = self.sender.clone();
        let ready = ApplicationObservation::new(app.clone(), property, move || {
            sender.send(WmEvent::AppReady(pid, observation));
        });
        let sender = self.sender.clone();
        let exit = on_proc_exit(pid, move || {
            sender.send(WmEvent::PendingAppExited(pid, observation));
        });
        self.pending.insert(pid, PendingApp {
            app,
            info,
            source,
            property,
            observation,
            deadline,
            _ready: ready,
            _exit: exit,
        });
        let delay = deadline.saturating_duration_since(Instant::now());
        queue::main().after_f_s(
            Time::NOW.new_after(delay.as_nanos() as i64),
            (self.sender.clone(), WmEvent::PendingAppExpired(pid, observation)),
            |(sender, event)| sender.send(event),
        );
    }

    fn take_pending(&mut self, pid: pid_t, observation: u64) -> Option<PendingApp> {
        if self.pending.get(&pid)?.observation != observation {
            return None;
        }
        self.pending.remove(&pid)
    }

    fn reload_config(&self) {
        let (response, _result) = std::sync::mpsc::sync_channel(1);
        let msg = config::Event::ApplyConfig {
            cmd: crate::common::config::ConfigCommand::ReloadConfig,
            response,
        };
        if let Err(e) = self.config_tx.try_send(msg) {
            let error_message = e.to_string();
            error!("Failed to request config reload: {error_message}");
        }
    }

    fn exec_cmd(&self, cmd_args: ExecCmd) {
        std::thread::spawn(move || {
            let cmd_args = cmd_args.as_array();
            let [cmd, args @ ..] = &*cmd_args else {
                error!("Empty argument list passed to exec");
                return;
            };
            let output = std::process::Command::new(cmd).args(args).output();
            let output = match output {
                Ok(o) => o,
                Err(e) => {
                    error!("Failed to execute command {cmd:?}: {e:?}");
                    return;
                }
            };
            if !output.status.success() {
                error!(
                    "Exec command exited with status {}: {cmd:?} {args:?}",
                    output.status
                );
                error!("stdout: {}", String::from_utf8_lossy(&*output.stdout));
                error!("stderr: {}", String::from_utf8_lossy(&*output.stderr));
            }
        });
    }
}

impl ExecCmd {
    fn as_array(&self) -> Cow<'_, [String]> {
        match self {
            ExecCmd::Array(vec) => Cow::Borrowed(&*vec),
            ExecCmd::String(s) => s.split(' ').map(|s| s.to_owned()).collect::<Vec<_>>().into(),
        }
    }
}

#[cfg(test)]
mod app_lifecycle_tests {
    use super::*;

    #[test]
    fn discovery_source_controls_activation_policy_admission() {
        use AppDiscoverySource::{Process, WindowServer};
        let regular = NSApplicationActivationPolicy::Regular;
        let accessory = NSApplicationActivationPolicy::Accessory;
        let prohibited = NSApplicationActivationPolicy::Prohibited;
        for (policy, source, expected) in [
            (regular, Process, true),
            (regular, WindowServer, true),
            (accessory, Process, false),
            (accessory, WindowServer, true),
            (prohibited, Process, false),
            (prohibited, WindowServer, false),
        ] {
            assert_eq!(should_spawn_app(policy, source), expected);
        }
    }

    #[test]
    fn dedupe_failure_termination_and_reuse() {
        for terminated in [false, true] {
            let mut apps = AppLifecycle::default();
            let info = || AppInfo {
                bundle_id: None,
                localized_name: None,
            };
            let (old, mut rx) = apps.reserve(42, info(), AppDiscoverySource::Process).unwrap();
            assert!(apps.reserve(42, info(), AppDiscoverySource::Process).is_none());
            if terminated {
                apps.terminate(42, &old);
                assert!(matches!(rx.try_recv().unwrap().1, Request::Terminate));
                assert!(apps.reserve(42, info(), AppDiscoverySource::Process).is_none());
                apps.terminate(42, &old);
                assert!(rx.try_recv().is_err());
            }
            assert_eq!(apps.exited(42, &old).unwrap().is_some(), terminated);
            let (new, mut rx) = apps.reserve(42, info(), AppDiscoverySource::Process).unwrap();
            apps.terminate(42, &old);
            assert!(rx.try_recv().is_err());
            assert!(apps.exited(42, &old).is_none());
            assert!(!new.same_actor(&old));
            assert!(apps.reserve(42, info(), AppDiscoverySource::Process).is_none());
        }
    }
}
