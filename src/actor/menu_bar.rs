use std::path::Path;
use std::process::Child;
use std::sync::Arc;
use std::time::Duration;

use cgs::ui::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationOptions, NSMenu, NSRunningApplication};
use objc2_core_foundation::CGRect;
use parking_lot::Mutex;
use tokio::sync::mpsc::UnboundedSender;

use crate::actor::{config, reactor};
use crate::common::config::Config;
use crate::layout_engine::LayoutCommand;
use crate::sys::dispatch::{ProcessExitWatch, on_proc_exit};
use crate::sys::screen::SpaceId;
use crate::sys::timer::Timer;
use crate::ui::menu_bar::{MenuAction, MenuIcon};
use crate::{actor, common};

/// Data consumed by the workspace menu and miniature layout indicator.
/// Window titles, application metadata, and logical layout snapshots stay in IPC queries.
#[derive(Debug, Clone)]
pub struct Workspace {
    pub id: String,
    pub index: usize,
    pub name: String,
    pub layout_mode: String,
    pub is_active: bool,
    pub window_count: usize,
    pub windows: Vec<CGRect>,
    pub has_fullscreen: bool,
}

/// Menu-bar-only projection; workspace indices remain local to each space.
#[derive(Debug, Clone)]
pub struct DisplayWorkspaces {
    pub display_uuid: String,
    pub space: SpaceId,
    pub is_active_context: bool,
    pub workspaces: Vec<Workspace>,
}

#[derive(Debug, Clone)]
pub struct Update {
    pub active_space_is_activated: bool,
    pub displays: Vec<DisplayWorkspaces>,
}

impl Update {
    pub fn context_workspaces(&self) -> &[Workspace] {
        self.displays
            .iter()
            .find(|display| display.is_active_context)
            .map(|display| display.workspaces.as_slice())
            .unwrap_or_default()
    }

    /// Whether both show the same active workspace on each display and the same context display.
    fn same_active_workspaces(&self, other: &Self) -> bool {
        fn active(display: &DisplayWorkspaces) -> Option<&str> {
            let active = display.workspaces.iter().find(|workspace| workspace.is_active);
            active.map(|workspace| workspace.id.as_str())
        }
        self.displays.len() == other.displays.len()
            && self.displays.iter().zip(&other.displays).all(|(a, b)| {
                a.space == b.space
                    && a.is_active_context == b.is_active_context
                    && active(a) == active(b)
            })
    }
}

pub enum Event {
    OpenSettings,
    BindingModeChanged(String),
    Update(Update),
    ConfigUpdated(Arc<Config>),
}

const LAYOUT_REFRESH_DELAY: Duration = Duration::from_millis(150);

pub struct Menu {
    config: Arc<Config>,
    rx: Receiver,
    reactor_tx: reactor::Sender,
    config_tx: config::Sender,
    action_tx: UnboundedSender<MenuAction>,
    action_rx: tokio::sync::mpsc::UnboundedReceiver<MenuAction>,
    icon: Option<MenuIcon>,
    settings: Option<SettingsChild>,
    mtm: MainThreadMarker,
    config_path: std::path::PathBuf,
    last_signature: Option<u64>,
    last_update: Option<Update>,
    binding_mode: String,
}

struct SettingsChild {
    child: Arc<Mutex<Child>>,
    _exit_watch: ProcessExitWatch,
}

pub type Sender = actor::Sender<Event>;
pub type Receiver = actor::Receiver<Event>;

impl Menu {
    pub fn new(
        config: Arc<Config>,
        rx: Receiver,
        reactor_tx: reactor::Sender,
        config_tx: config::Sender,
        mtm: MainThreadMarker,
        config_path: std::path::PathBuf,
    ) -> Self {
        // AppKit only dispatches the status menu's key equivalents (⌘, for Settings…)
        // while it tracks if the application has a main menu, even an empty one.
        let app = NSApplication::sharedApplication(mtm);
        if app.mainMenu().is_none() {
            app.setMainMenu(Some(&NSMenu::new(mtm)));
        }
        let (action_tx, action_rx) = tokio::sync::mpsc::unbounded_channel();
        let layout_folder = config.settings.ui.menu_bar.resolved_layout_folder();
        let mut icon = config
            .settings
            .ui
            .menu_bar
            .enabled
            .then(|| MenuIcon::new(mtm, action_tx.clone(), reactor_tx.clone(), &layout_folder));
        if let Some(icon) = &mut icon {
            icon.update_config(&config.settings.ui.menu_bar, &config.keys);
        }
        Self {
            icon,
            settings: None,
            config,
            rx,
            reactor_tx,
            config_tx,
            action_tx,
            action_rx,
            mtm,
            config_path,
            last_signature: None,
            last_update: None,
            binding_mode: "default".into(),
        }
    }

    pub async fn run(mut self) {
        // Updates are latest-wins: a workspace switch is applied at once, anything else once
        // updates go quiet.
        const DEBOUNCE: Duration = Duration::from_millis(150);

        let mut pending: Option<Update> = None;
        // Reusable main-run-loop timers; idle while disarmed, so they cost no thread or wakeup.
        // The debounce stays exact: it already delays visible window changes.
        let mut debounce = Timer::manual();
        // Nothing waits on a layout-folder rescan, so it may coalesce with other wakeups.
        let mut refresh_layouts = Timer::manual().with_tolerance(Duration::from_millis(50));

        loop {
            tokio::select! {
                maybe_action = self.action_rx.recv() => {
                    if let Some(action) = maybe_action {
                        if matches!(action, MenuAction::SaveLayout(_)) {
                            // Give the reactor time to write the file before rereading the folder.
                            refresh_layouts.set_next_fire(LAYOUT_REFRESH_DELAY);
                        }
                        self.handle_action(action);
                    }
                }
                Some(()) = debounce.next(), if pending.is_some() => {
                    if let Some(update) = pending.take() {
                        self.handle_update(update);
                    }
                }
                Some(()) = refresh_layouts.next() => {
                    self.handle_action(MenuAction::RefreshLayoutFiles);
                }

                maybe = self.rx.recv() => {
                    match maybe {
                        Some((span, event)) => {
                            let _enter = span.enter();
                            match event {
                                Event::Update(update) => {
                                    if self
                                        .last_update
                                        .as_ref()
                                        .is_some_and(|last| last.same_active_workspaces(&update))
                                    {
                                        pending = Some(update);
                                        debounce.set_next_fire(DEBOUNCE);
                                    } else {
                                        // An older pending update must not be drawn over this one.
                                        pending = None;
                                        self.handle_update(update);
                                    }
                                }
                                Event::BindingModeChanged(mode) => {
                                    self.binding_mode = mode;
                                    if let (Some(icon), Some(update)) = (&mut self.icon, &self.last_update) {
                                        icon.update_status_icon(
                                            &update.displays,
                                            &self.config.settings.ui.menu_bar,
                                            &self.binding_mode,
                                        );
                                    }
                                }
                                Event::ConfigUpdated(cfg) => self.handle_config_updated(cfg),
                                Event::OpenSettings => self.open_settings(),
                            }
                        }
                        None => {
                            if let Some(update) = pending.take() {
                                self.handle_update(update);
                            }
                            break;
                        }
                    }
                }
            }
        }
    }

    /// Focus the running Settings process, or start one. Its exit is noticed here, lazily.
    fn open_settings(&mut self) {
        if let Some(settings) = &self.settings {
            let mut child = settings.child.lock();
            if let Ok(None) = child.try_wait() {
                // A child still starting has no application yet; it activates itself when ready.
                let pid = child.id() as i32;
                drop(child);
                if let Some(app) =
                    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                {
                    app.activateWithOptions(NSApplicationActivationOptions::ActivateAllWindows);
                }
                return;
            }
        }
        self.settings = None;
        let timing = crate::ui::settings::timing::start();
        let child = std::env::current_exe().and_then(|exe| {
            let mut command = std::process::Command::new(exe);
            if timing.is_some() {
                command.env(
                    "RIFT_SETTINGS_SPAWN_TIME_NS",
                    crate::ui::settings::timing::spawn_time_ns().to_string(),
                );
            }
            command.arg("--settings").arg("--config").arg(&self.config_path).spawn()
        });
        crate::ui::settings::timing::finish(timing, "parent process spawn");
        match child {
            Ok(child) => {
                // Reap on exit so a closed Settings leaves no zombie behind.
                let pid = child.id() as i32;
                let child = Arc::new(Mutex::new(child));
                let reaped = child.clone();
                let exit_watch = on_proc_exit(pid, move || {
                    if let Err(error) = reaped.lock().wait() {
                        tracing::warn!(pid, %error, "Could not reap Settings");
                    }
                });
                self.settings = Some(SettingsChild { child, _exit_watch: exit_watch });
            }
            Err(error) => tracing::error!(%error, "Could not start Settings"),
        }
    }

    fn handle_update(&mut self, update: Update) {
        self.apply_update(&update);
        self.last_update = Some(update);
    }

    fn apply_update(&mut self, update: &Update) {
        let Some(icon) = &mut self.icon else { return };

        let sig = sig(update);
        if self.last_signature == Some(sig) {
            return;
        }
        self.last_signature = Some(sig);

        icon.sync_workspace_topology(update.context_workspaces(), &self.config.keys);
        icon.update_menu_state(update.active_space_is_activated, update.context_workspaces());
        icon.update_status_icon(
            &update.displays,
            &self.config.settings.ui.menu_bar,
            &self.binding_mode,
        );
    }

    fn handle_config_updated(&mut self, new_config: Arc<Config>) {
        let should_enable = new_config.settings.ui.menu_bar.enabled;

        self.config = new_config;

        if should_enable && self.icon.is_none() {
            let layout_folder = self.config.settings.ui.menu_bar.resolved_layout_folder();
            self.icon = Some(MenuIcon::new(
                self.mtm,
                self.action_tx.clone(),
                self.reactor_tx.clone(),
                &layout_folder,
            ));
        } else if !should_enable && self.icon.is_some() {
            self.icon = None;
        }

        if let Some(icon) = &mut self.icon {
            icon.update_config(&self.config.settings.ui.menu_bar, &self.config.keys);
        }

        self.last_signature = None;
        if let Some(update) = self.last_update.take() {
            self.handle_update(update);
        }
    }

    fn handle_action(&mut self, action: MenuAction) {
        match action {
            MenuAction::SetLayout(mode) => self
                .send_layout_command(LayoutCommand::SetWorkspaceLayout { workspace: None, mode }),
            MenuAction::NextWorkspace => {
                self.send_layout_command(LayoutCommand::NextWorkspace(None));
            }
            MenuAction::PrevWorkspace => {
                self.send_layout_command(LayoutCommand::PrevWorkspace(None));
            }
            MenuAction::SwitchToWorkspace(workspace) => {
                self.send_layout_command(LayoutCommand::SwitchToWorkspace(workspace));
            }
            MenuAction::RestoreLayout { path, scope, source } => {
                self.reactor_tx.send(reactor::Event::Command(reactor::Command::Reactor(
                    reactor::ReactorCommand::RestoreLayout { path, scope, source },
                )));
            }
            MenuAction::RestoreMasterFile(scope) => {
                self.reactor_tx.send(reactor::Event::Command(reactor::Command::Reactor(
                    reactor::ReactorCommand::RestoreLayout {
                        path: common::config::restore_file(),
                        scope,
                        source: crate::layout_engine::RestoreSource::CurrentSpace,
                    },
                )));
            }
            MenuAction::SaveLayout(path) => {
                self.reactor_tx.send(reactor::Event::Command(reactor::Command::Reactor(
                    reactor::ReactorCommand::SaveLayout { path },
                )));
            }
            MenuAction::SaveMasterFile => {
                self.reactor_tx.send(reactor::Event::Command(reactor::Command::Reactor(
                    reactor::ReactorCommand::SaveLayout {
                        path: common::config::restore_file(),
                    },
                )));
            }
            MenuAction::ToggleSpaceActivated => {
                self.reactor_tx.send(reactor::Event::Command(reactor::Command::Reactor(
                    reactor::ReactorCommand::ToggleSpaceActivated,
                )));
            }
            MenuAction::OpenGitHub => {
                Self::open_path_or_url("https://github.com/acsandmann/rift");
            }
            MenuAction::OpenDocumentation => {
                Self::open_path_or_url("https://rift.software/");
            }
            MenuAction::OpenMatrix => {
                Self::open_path_or_url("https://matrix.to/#/#rift:matrix.org");
            }
            MenuAction::OpenSponsor => {
                Self::open_path_or_url("https://github.com/sponsors/acsandmann");
            }
            MenuAction::OpenSettings => self.open_settings(),
            MenuAction::ReloadConfig => self.config_tx.request_reload_config(),
            MenuAction::RefreshLayoutFiles => {
                if let Some(icon) = &mut self.icon {
                    icon.refresh_layout_library();
                }
            }
            MenuAction::QuitRift => {
                self.reactor_tx.send(reactor::Event::Command(reactor::Command::Reactor(
                    reactor::ReactorCommand::SaveAndExit,
                )));
            }
        }
    }

    fn send_layout_command(&self, command: LayoutCommand) {
        self.reactor_tx.send(reactor::Event::Command(reactor::Command::Layout(command)));
    }

    fn open_path_or_url(target: impl AsRef<Path>) {
        cgs::ui::app::Application::open(&target.as_ref().to_string_lossy());
    }
}

pub(crate) fn sig(update: &Update) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    update.active_space_is_activated.hash(&mut hash);
    update.displays.len().hash(&mut hash);
    for display in &update.displays {
        display.display_uuid.hash(&mut hash);
        display.space.hash(&mut hash);
        display.is_active_context.hash(&mut hash);
        display.workspaces.len().hash(&mut hash);
        for workspace in &display.workspaces {
            workspace.id.hash(&mut hash);
            workspace.index.hash(&mut hash);
            workspace.name.hash(&mut hash);
            workspace.layout_mode.hash(&mut hash);
            workspace.is_active.hash(&mut hash);
            workspace.window_count.hash(&mut hash);
            workspace.has_fullscreen.hash(&mut hash);
            workspace.windows.len().hash(&mut hash);
            for window in &workspace.windows {
                let frame = *window;
                [
                    frame.origin.x.to_bits(),
                    frame.origin.y.to_bits(),
                    frame.size.width.to_bits(),
                    frame.size.height.to_bits(),
                ]
                .hash(&mut hash);
            }
        }
    }
    hash.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(layout_mode: &str) -> Workspace {
        Workspace {
            id: "VirtualWorkspaceId(1v1)".to_string(),
            index: 0,
            name: "main".to_string(),
            layout_mode: layout_mode.to_string(),
            is_active: true,
            window_count: 1,
            windows: Vec::new(),
            has_fullscreen: false,
        }
    }

    fn update(workspaces: Vec<Workspace>) -> Update {
        Update {
            active_space_is_activated: true,
            displays: vec![DisplayWorkspaces {
                display_uuid: "a".into(),
                space: SpaceId::new(1),
                is_active_context: true,
                workspaces,
            }],
        }
    }

    #[test]
    fn grouped_signature_and_command_context() {
        let mut base = update(vec![workspace("bsp")]);
        base.displays.push(DisplayWorkspaces {
            display_uuid: "b".into(),
            space: SpaceId::new(2),
            is_active_context: false,
            workspaces: vec![workspace("stack"), workspace("floating")],
        });
        let before = sig(&base);
        assert_eq!(before, sig(&base.clone()));
        assert_eq!(base.context_workspaces().len(), 1);
        let mut changed = base.clone();
        changed.displays[1].workspaces[0].is_active = false;
        assert_ne!(before, sig(&changed));
        changed = base.clone();
        changed.displays.reverse();
        assert_ne!(before, sig(&changed));
        assert_eq!(changed.context_workspaces().len(), 1);
        changed.displays[0].is_active_context = true;
        changed.displays[1].is_active_context = false;
        assert_eq!(changed.context_workspaces().len(), 2);
        changed = base.clone();
        changed.displays.pop();
        assert_ne!(before, sig(&changed));
    }

    #[test]
    fn only_a_switch_changes_the_active_workspaces() {
        let mut base = update(vec![workspace("bsp"), workspace("bsp")]);
        base.displays[0].workspaces[1].id = "VirtualWorkspaceId(2v1)".into();
        base.displays[0].workspaces[1].is_active = false;

        let mut changed = base.clone();
        changed.displays[0].workspaces[0].window_count = 2;
        changed.displays[0].workspaces[0].windows.push(CGRect::ZERO);
        changed.displays[0].workspaces[1].has_fullscreen = true;
        assert!(base.same_active_workspaces(&changed));

        changed.displays[0].workspaces[0].is_active = false;
        changed.displays[0].workspaces[1].is_active = true;
        assert!(!base.same_active_workspaces(&changed));

        changed = base.clone();
        changed.displays[0].is_active_context = false;
        assert!(!base.same_active_workspaces(&changed));
        changed.displays.clear();
        assert!(!base.same_active_workspaces(&changed));
    }
}
