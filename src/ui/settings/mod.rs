//! Lazy main-thread Settings composition. ConfigActor owns all mutations and persistence.
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::Arc;

use cgs::ui::app::ApplicationIcons;
use cgs::ui::controls::{ChoicePopup, FollowingPopup, NumberField, NumberSlider, Slider, Switch};
use cgs::ui::input::TextField;
use cgs::ui::menu::{Menu, MenuItem};
use cgs::ui::navigation::{HeaderControls, NavigationSplitView, Toolbar};
use cgs::ui::settings::{
    Section, SettingsHistory, SettingsLink, SettingsLinkList, SettingsRow, SettingsWindow,
    Validation, ValidationMessage, searchable_settings_sidebar,
};
use cgs::ui::text::Label;
use cgs::ui::view::{NativeView, PageHost, View};
use cgs::ui::window::{Sheet, WindowRef};
use cgs::ui::{CGSize, Ui};
use objc2::rc::Retained;
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSControlSize, NSEventModifierFlags, NSMenu,
    NSScroller, NSScrollerStyle,
};
use rift_protocol::ApplicationData;
use tokio::sync::mpsc::UnboundedSender;

use crate::actor::config::SourceEdit;
use crate::common::config::{ConfigSchema, ConfigSource};
use crate::sys::screen::ScreenInfo;
use crate::sys::updates::{Operation, Status};

mod about;
mod animations;
mod applications;
mod commands;
mod editors;
mod gestures;
mod interface;
mod interface_preview;
mod layouts;
mod pages;
pub mod process;
mod schema;
mod search;
mod sidebar;
use sidebar::SettingsSidebar;
pub mod timing;

pub type Finish = Box<dyn FnOnce(Result<(), String>)>;

pub enum Action {
    Edit(SourceEdit),
    Reload,
    RefreshRuntime,
    /// Reports until the status is no longer busy.
    Update(Operation, Box<dyn Fn(Status)>),
}
pub struct Request {
    pub action: Action,
    pub finish: Finish,
    /// Identity of an absolute control assignment; transactions have no identity.
    pub control: Option<Rc<()>>,
}

/// One Settings hierarchy; enum order is the sidebar order and cache index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) enum Category {
    #[default]
    General,
    Layouts,
    Workspaces,
    Rules,
    Animations,
    Keyboard,
    Mouse,
    Gestures,
    MenuBar,
    Overview,
    StackTabs,
    Advanced,
    About,
}
impl Category {
    fn index(self) -> usize { self as usize }

    fn title(self) -> &'static str { CATEGORIES[self.index()].1 }
}
pub(super) const CATEGORIES: [(Category, &str, &str); 13] = [
    (Category::General, "General", "gearshape"),
    (Category::Layouts, "Layouts", "rectangle.split.2x2"),
    (Category::Workspaces, "Workspaces", "square.grid.2x2"),
    (Category::Rules, "Rules", "line.3.horizontal.decrease"),
    (Category::Animations, "Animations", "circle.dotted.and.circle"),
    (Category::Keyboard, "Keyboard", "keyboard"),
    (Category::Mouse, "Mouse", "computermouse"),
    (Category::Gestures, "Gestures", "hand.draw"),
    (Category::MenuBar, "Menu Bar", "menubar.rectangle"),
    (Category::Overview, "Overview", "rectangle.3.group"),
    (Category::StackTabs, "Stack Tabs", "square.stack.3d.up"),
    (Category::Advanced, "Advanced", "slider.horizontal.3"),
    (Category::About, "About", "info.circle"),
];
/// Show an edit's outcome under the control that made it.
fn report(message: &Weak<ValidationMessage>, result: &Result<(), String>) {
    if let Some(message) = message.upgrade() {
        message.set_validation(&match result {
            Ok(()) => Validation::None,
            Err(error) => Validation::Error(error.clone()),
        });
    }
}

/// The shipped defaults, parsed once, so menus can mark each setting’s default choice.
fn defaults() -> &'static ConfigSource {
    static DEFAULTS: std::sync::OnceLock<ConfigSource> = std::sync::OnceLock::new();
    DEFAULTS.get_or_init(|| {
        crate::common::config::ConfigDocument::default()
            .source()
            .expect("the shipped defaults parse")
    })
}

type DraftChanged = Box<dyn Fn(bool)>;
type Preview = Rc<dyn Fn(&ConfigSource)>;

const APP_ICON: &[u8] = include_bytes!("../../../assets/Rift.icns");

pub(super) fn ensure_app_icon(ui: &Ui) {
    thread_local! { static INSTALLED: Cell<bool> = const { Cell::new(false) }; }
    INSTALLED.with(|installed| {
        if !installed.replace(true) {
            cgs::ui::app::Application::shared(ui).set_fallback_icon(APP_ICON);
        }
    });
}

#[derive(Default)]
struct LinkTarget<'a> {
    page: Category,
    layout: Option<layouts::Target>,
    gesture: Option<gestures::Target>,
    /// The setting to reveal. An empty title opens the page without looking for one.
    section: &'a str,
    title: &'a str,
    identifier: Option<String>,
}

/// Runtime context shared by the window model and its sheet drafts.
struct Env {
    router: RefCell<Weak<Router>>,
    requests: UnboundedSender<Request>,
    shortcut_capture: RefCell<Option<Rc<dyn Fn(bool) -> Result<(), String>>>>,
    window: RefCell<WindowRef>,
    displays: RefCell<Vec<ScreenInfo>>,
    config_path: PathBuf,
    applications: RefCell<Vec<ApplicationData>>,
    installed_applications: RefCell<Option<Vec<(String, String)>>>,
    inventory: RefCell<applications::Inventory>,
    /// Weak native picker updates; expired views are pruned on the next inventory change.
    application_icons: ApplicationIcons,
    application_views: RefCell<Vec<Box<dyn Fn() -> bool>>>,
}

impl Env {
    fn open(&self, target: LinkTarget<'_>) {
        if let Some(router) = self.router.borrow().upgrade() {
            router.open_target(target);
        }
    }

    fn send(&self, action: Action, finish: Finish) {
        let _ = self.requests.send(Request { action, finish, control: None });
    }

    fn rebuild_applications(&self) {
        self.application_icons.clear();
        *self.inventory.borrow_mut() = applications::Inventory::new(
            &self.applications.borrow(),
            self.installed_applications.borrow().as_deref().unwrap_or(&[]),
        );
        self.application_views.borrow_mut().retain(|update| update());
    }

    fn set_installed_applications(&self, apps: Vec<(String, String)>) {
        *self.installed_applications.borrow_mut() = Some(apps);
        self.rebuild_applications();
    }

    fn refresh_applications(&self, applications: Vec<ApplicationData>) {
        let changed = applications::running(&self.applications.borrow())
            .ne(applications::running(&applications));
        *self.applications.borrow_mut() = applications;
        if changed {
            self.rebuild_applications();
        }
    }
}

/// An editor sheet's uncommitted copy of the source.
struct Draft {
    base: Arc<ConfigSource>,
    page: RefCell<Option<Rc<Page>>>,
    changed: RefCell<Option<DraftChanged>>,
}

struct Model {
    env: Rc<Env>,
    source: RefCell<Arc<ConfigSource>>,
    source_revision: Cell<u64>,
    syncing: Cell<bool>,
    /// The open sheet and the draft it edits; only the window model opens sheets.
    sheet: RefCell<Option<Sheet>>,
    sheet_model: RefCell<Option<Rc<Model>>>,
    draft: Option<Draft>,
}

type SyncControl = Box<dyn Fn(&ConfigSource)>;
pub(super) struct Page {
    view: Rc<dyn NativeView>,
    sync: Vec<SyncControl>,
    header: Option<Rc<HeaderControls>>,
    synced_revision: Cell<Option<u64>>,
}

impl Model {
    fn new(env: Rc<Env>, source: impl Into<Arc<ConfigSource>>, draft: Option<Draft>) -> Rc<Self> {
        Rc::new(Self {
            env,
            source: RefCell::new(source.into()),
            source_revision: Cell::new(0),
            syncing: Cell::new(false),
            sheet: RefCell::new(None),
            sheet_model: RefCell::new(None),
            draft,
        })
    }

    fn submit(model: &Weak<Self>, edit: SourceEdit, error: Weak<ValidationMessage>) {
        if let Some(model) = model.upgrade() {
            model.submit_edit(edit, Box::new(move |result| report(&error, &result)));
        }
    }

    fn is_draft(&self) -> bool { self.draft.is_some() }

    fn close_sheet(&self) {
        self.sheet.borrow_mut().take();
        self.sheet_model.borrow_mut().take();
    }

    fn draft(&self) -> Rc<Self> {
        let base = self.source.borrow().clone();
        Self::new(
            self.env.clone(),
            base.clone(),
            Some(Draft {
                base,
                page: RefCell::new(None),
                changed: RefCell::new(None),
            }),
        )
    }

    fn submit_edit(&self, edit: SourceEdit, finish: Finish) {
        if self.syncing.get() {
            return;
        }
        let Some(draft) = &self.draft else {
            self.env.send(Action::Edit(edit), finish);
            return;
        };
        let mut source = self.source.borrow().as_ref().clone();
        let result = edit(&mut source);
        if result.is_ok() {
            self.replace_source(source);
            if let Some(page) = draft.page.borrow().as_ref() {
                page.synchronize(self);
            }
            if let Some(changed) = draft.changed.borrow().as_ref() {
                changed(*self.source.borrow() != draft.base);
            }
        }
        finish(result);
    }

    fn replace_source(&self, source: impl Into<Arc<ConfigSource>>) {
        let source = source.into();
        if !Arc::ptr_eq(&self.source.borrow(), &source) && *self.source.borrow() != source {
            *self.source.borrow_mut() = source;
            self.source_revision.set(self.source_revision.get() + 1);
        }
    }
}
impl Page {
    fn synchronize(&self, model: &Model) {
        let revision = model.source_revision.get();
        if self.synced_revision.get() == Some(revision) {
            return;
        }
        let syncing = model.syncing.replace(true);
        let source = model.source.borrow();
        for sync in &self.sync {
            sync(&source);
        }
        model.syncing.set(syncing);
        self.synced_revision.set(Some(revision));
    }
}

/// Lazy top-level pages and the chrome that follows the sidebar selection.
struct Router {
    ui: Ui,
    model: Rc<Model>,
    host: Rc<PageHost>,
    /// Built lazily and kept while the window is open.
    pages: RefCell<Vec<Option<Page>>>,
    selected: Cell<Category>,
    history: RefCell<SettingsHistory<Category>>,
    layouts: std::cell::OnceCell<Rc<layouts::Inspector>>,
    gestures: std::cell::OnceCell<Rc<gestures::Inspector>>,
    title: Rc<Label>,
    toolbar: RefCell<Weak<Toolbar>>,
    sidebar: RefCell<Weak<SettingsSidebar>>,
    /// Set while the router itself moves the sidebar selection.
    routing: Cell<bool>,
}

impl Router {
    fn current(&self) -> Category { self.selected.get() }

    fn navigate(&self, id: Category) {
        self.history.borrow_mut().navigate(id);
        self.visit(id);
    }

    fn step_history(&self, offset: isize) {
        let destination = self.history.borrow_mut().step(offset);
        if let Some(id) = destination {
            self.visit(id);
        }
    }

    fn visit(&self, id: Category) {
        self.model.close_sheet();
        self.selected.set(id);
        self.routing.set(true);
        if let Some(sidebar) = self.sidebar.borrow().upgrade() {
            sidebar.set_selected(&id);
        }
        self.routing.set(false);
        self.show(id);
    }

    fn layouts(&self) -> &Rc<layouts::Inspector> {
        self.layouts.get_or_init(|| layouts::Inspector::new(self.ui, &self.model))
    }

    fn gestures(&self) -> &Rc<gestures::Inspector> {
        self.gestures.get_or_init(|| gestures::Inspector::new(self.ui, &self.model))
    }

    fn open_target(&self, target: LinkTarget<'_>) {
        self.navigate(target.page);
        if target.page == Category::Layouts
            && let Some(layout) = target.layout
        {
            self.layouts().select_target(layout);
        }
        if let Some(gesture) = target.gesture {
            self.gestures().select_target(gesture);
        }
        if target.page == Category::Gestures && target.identifier.is_none() {
            self.gestures().scroll_to_top();
        } else if !target.title.is_empty() {
            let identifier = target.identifier.as_deref();
            self.host.reveal_setting(target.section, target.title, identifier);
        }
    }

    fn open_search(&self, entry: &search::Entry) {
        self.open_target(LinkTarget {
            page: entry.page,
            layout: entry.target(),
            gesture: entry.gesture(),
            section: search::section(&entry.location),
            title: entry.title,
            identifier: entry.identifier.clone(),
        });
    }

    fn show(&self, id: Category) {
        let navigation = timing::start();
        self.title.set_text(id.title());
        if self.pages.borrow()[id.index()].is_none() {
            let page_timing = timing::start();
            let page = match id {
                Category::Layouts => self.layouts().page(),
                Category::Gestures => self.gestures().page(),
                _ => pages::build(self.ui, &self.model, id),
            };
            self.pages.borrow_mut()[id.index()] = Some(page);
            if id == Category::General {
                timing::finish(page_timing, "initial page construction");
            }
        }
        let pages = self.pages.borrow();
        let page = pages[id.index()].as_ref().unwrap();
        page.synchronize(&self.model);
        self.host.set_cached_page(page.view.clone());
        if let Some(toolbar) = self.toolbar.borrow().upgrade() {
            toolbar.set_page_controls(&self.ui, page.header.as_deref());
            let trailing = (id == Category::Layouts).then(|| self.layouts().default_control());
            toolbar.set_trailing_control(&self.ui, trailing.as_deref());
            let (back, forward) = {
                let history = self.history.borrow();
                (history.can_go_back(), history.can_go_forward())
            };
            toolbar.update_navigation(back, forward, id.title(), false);
        }
        if navigation.is_some() {
            timing::finish(navigation, &format!("{} page navigation", id.title()));
        }
    }
}

pub struct Settings {
    window: SettingsWindow,
    router: Rc<Router>,
    activation: Rc<SettingsActivation>,
}

/// Keep menu-bar ownership for the whole window lifetime, including its sheets.
struct SettingsActivation {
    ui: Ui,
    menu: Menu,
    previous: RefCell<Option<(NSApplicationActivationPolicy, Option<Retained<NSMenu>>)>>,
}

impl SettingsActivation {
    fn activate(&self) {
        let app = NSApplication::sharedApplication(self.ui.mtm());
        if self.previous.borrow().is_none() {
            *self.previous.borrow_mut() = Some((app.activationPolicy(), app.mainMenu()));
        }
        app.setMainMenu(Some(self.menu.ns_menu()));
        ensure_app_icon(&self.ui);
        if app.activationPolicy() != NSApplicationActivationPolicy::Regular {
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
        }
    }

    fn restore(&self) {
        if let Some((policy, menu)) = self.previous.borrow_mut().take() {
            let app = NSApplication::sharedApplication(self.ui.mtm());
            app.setMainMenu(menu.as_deref());
            app.setActivationPolicy(policy);
        }
    }
}

impl Settings {
    /// Install the process transport used to protect shortcut recording from the daemon.
    pub fn set_shortcut_capture(&self, capture: impl Fn(bool) -> Result<(), String> + 'static) {
        *self.router.model.env.shortcut_capture.borrow_mut() = Some(Rc::new(capture));
    }

    pub fn new(
        ui: Ui,
        source: impl Into<Arc<ConfigSource>>,
        config_path: PathBuf,
        displays: Vec<ScreenInfo>,
        applications: Vec<ApplicationData>,
        requests: UnboundedSender<Request>,
        mut on_close: impl FnMut() + 'static,
    ) -> Self {
        let env = Rc::new(Env {
            router: RefCell::new(Weak::new()),
            requests,
            shortcut_capture: RefCell::new(None),
            window: RefCell::new(WindowRef::default()),
            displays: RefCell::new(displays),
            config_path,
            applications: RefCell::new(applications),
            installed_applications: RefCell::new(None),
            inventory: RefCell::default(),
            application_views: RefCell::default(),
            application_icons: ApplicationIcons::default(),
        });
        env.rebuild_applications();
        let host = Rc::new(PageHost::new(&ui));
        let router = Rc::new(Router {
            ui,
            model: Model::new(env.clone(), source, None),
            host: host.clone(),
            pages: RefCell::new((0..CATEGORIES.len()).map(|_| None).collect()),
            selected: Cell::new(Category::General),
            history: RefCell::new(SettingsHistory::new(Category::General)),
            layouts: std::cell::OnceCell::new(),
            gestures: std::cell::OnceCell::new(),
            title: Rc::new(Label::new(&ui, Category::General.title())),
            toolbar: RefCell::new(Weak::new()),
            sidebar: RefCell::new(Weak::new()),
            routing: Cell::new(false),
        });
        let sidebar_timing = timing::start();
        let weak_router = Rc::downgrade(&router);
        let sidebar = Rc::new(sidebar::new(&ui, move |id| {
            if let Some(router) = weak_router.upgrade()
                && !router.routing.get()
            {
                router.navigate(id);
            }
        }));
        sidebar.set_selected(&Category::General);
        *router.sidebar.borrow_mut() = Rc::downgrade(&sidebar);

        timing::finish(sidebar_timing, "sidebar construction");
        let chrome_timing = timing::start();
        let activation = Rc::new(SettingsActivation {
            ui,
            menu: Menu::new(&ui),
            previous: RefCell::new(None),
        });
        let close_activation = activation.clone();
        let window = SettingsWindow::with_size(&ui, "Rift Settings", CGSize::new(880.0, 660.0));
        timing::finish(chrome_timing, "native window creation");
        let attachment_timing = timing::start();
        let window = window.page_title(&ui, router.title.clone()).on_close(move || {
            close_activation.restore();
            on_close();
        });
        timing::finish(attachment_timing, "toolbar attachment");
        window.ns_window().center();
        let content_timing = timing::start();
        let navigation =
            NavigationSplitView::new(&ui, sidebar_pane(ui, &router, sidebar.clone()), host);
        let items = navigation.ns_split_view_controller().splitViewItems();
        items.objectAtIndex(0).setHoldingPriority(250.0);
        // The layout gallery and widest editor fit in 500 points including page insets.
        // Reserve the legacy scroller's width even when the current style is overlay.
        let scroller_width = NSScroller::scrollerWidthForControlSize_scrollerStyle(
            NSControlSize::Regular,
            NSScrollerStyle::Legacy,
            ui.mtm(),
        );
        items.objectAtIndex(1).setMinimumThickness(500.0 + scroller_width);
        let window = window.content(navigation);
        timing::finish(content_timing, "content attachment");
        let navigation_timing = timing::start();
        window.initial_focus(&*sidebar);
        let app_menu = Rc::new(Menu::new(&ui));
        let close_window = objc2::rc::Weak::new(window.ns_window());
        app_menu.add(
            MenuItem::new(&ui, "Close Settings")
                .shortcut("w", NSEventModifierFlags::Command)
                .on_click(move || {
                    if let Some(window) = close_window.load() {
                        window.performClose(None);
                    }
                }),
        );
        activation.menu.add(MenuItem::new(&ui, "Rift").submenu(app_menu));
        *router.toolbar.borrow_mut() = Rc::downgrade(window.toolbar());
        let back = Rc::downgrade(&router);
        let forward = Rc::downgrade(&router);
        window.toolbar().set_navigation(
            &ui,
            move || {
                if let Some(router) = back.upgrade() {
                    router.step_history(-1);
                }
            },
            move || {
                if let Some(router) = forward.upgrade() {
                    router.step_history(1);
                }
            },
            Rc::new(Menu::new(&ui)),
        );
        *env.router.borrow_mut() = Rc::downgrade(&router);
        *env.window.borrow_mut() = window.handle();
        timing::finish(navigation_timing, "navigation/menu");
        router.show(Category::General);
        Self { window, router, activation }
    }

    fn model(&self) -> &Rc<Model> { &self.router.model }

    pub fn has_installed_applications(&self) -> bool {
        self.model().env.installed_applications.borrow().is_some()
    }

    pub fn set_installed_applications(&self, apps: Vec<(String, String)>) {
        self.model().env.set_installed_applications(apps);
    }

    pub fn refresh_applications(&self, applications: Vec<ApplicationData>) {
        self.model().env.refresh_applications(applications);
    }

    pub fn refresh_displays(&self, displays: Vec<ScreenInfo>) {
        let env = &self.model().env;
        if *env.displays.borrow() == displays {
            return;
        }
        *env.displays.borrow_mut() = displays;
        if let Some(draft) = self.model().sheet_model.borrow().as_ref()
            && let Some(page) = draft.draft.as_ref().and_then(|draft| draft.page.borrow().clone())
        {
            page.synced_revision.set(None);
            page.synchronize(draft);
        }
        if let Some(layouts) = self.router.layouts.get() {
            layouts.refresh_displays();
        }
    }

    pub fn show(&self) {
        let activation = timing::start();
        self.activation.activate();
        timing::finish(activation, "activation policy/menu");
        let present = timing::start();
        self.window.present();
        timing::finish(present, "window presentation");
    }

    /// Updates the current page even while hidden or minimized; other pages sync when shown.
    pub fn synchronize(&self, source: impl Into<Arc<ConfigSource>>) {
        self.model().replace_source(source);
        if let Some(page) = &self.router.pages.borrow()[self.router.current().index()] {
            page.synchronize(self.model());
        }
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        // End the sheet while its weak parent still points to the live Settings window.
        self.model().close_sheet();
        self.window.toolbar().set_page_controls(&self.router.ui, None);
        self.router.host.clear();
        self.router.pages.borrow_mut().clear();
        self.activation.restore();
    }
}

fn sidebar_pane(ui: Ui, router: &Rc<Router>, sidebar: Rc<SettingsSidebar>) -> View {
    let router = Rc::downgrade(router);
    searchable_settings_sidebar(
        ui,
        sidebar,
        search::sidebar_results,
        |entry| std::ptr::from_ref(entry) as usize,
        move |entry| {
            if let Some(router) = router.upgrade() {
                router.open_search(entry);
            }
        },
    )
}

pub(super) struct FormBuilder {
    ui: Ui,
    model: Weak<Model>,
    draft: bool,
    sync: Vec<SyncControl>,
    live_preview: Option<Preview>,
    /// Explain settings with help tags rather than inline info buttons.
    tooltips: bool,
}
impl FormBuilder {
    fn new(ui: Ui, model: &Rc<Model>) -> Self {
        Self {
            ui,
            model: Rc::downgrade(model),
            draft: model.is_draft(),
            sync: Vec::new(),
            live_preview: None,
            tooltips: false,
        }
    }

    fn finish(self, view: impl NativeView) -> Page {
        Page {
            view: Rc::new(view),
            sync: self.sync,
            header: None,
            synced_revision: Cell::new(None),
        }
    }

    fn row(
        &self,
        title: &str,
        control: impl NativeView,
        message: Rc<ValidationMessage>,
    ) -> SettingsRow {
        let (title, suffix) = if let Some(title) = title.strip_suffix(" (%)") {
            (title, Some("%"))
        } else if let Some(title) = title.strip_suffix(" (points)") {
            (title, Some("pt"))
        } else {
            (title, None)
        };
        let row = SettingsRow::with_validation(&self.ui, title, control, message);
        if let Some(suffix) = suffix {
            row.suffix(suffix)
        } else {
            row
        }
    }

    fn sync<C: NativeView>(&mut self, input: &Rc<C>, update: impl Fn(&C, &ConfigSource) + 'static) {
        let weak = Rc::downgrade(input);
        self.sync.push(Box::new(move |source| {
            if let Some(input) = weak.upgrade() {
                update(&input, source);
            }
        }));
    }

    fn sync_when<C: NativeView, V: PartialEq + 'static>(
        &mut self,
        input: &Rc<C>,
        project: impl Fn(&ConfigSource) -> V + 'static,
        apply: impl Fn(&C, &V) + 'static,
    ) {
        self.sync.push(Box::new(cgs::ui::settings::observe(input, project, apply)));
    }

    /// Submit an absolute assignment; only local drafts can skip it against their source.
    fn change<T: PartialEq + Send + 'static>(
        &self,
        get: impl Fn(&ConfigSource) -> T + 'static,
        set: impl Fn(&mut ConfigSource, T) -> Result<(), String> + Send + Clone + 'static,
        error: Weak<ValidationMessage>,
    ) -> impl Fn(T) + Clone + 'static {
        let model = self.model.clone();
        let control = Rc::new(());
        let preview = self.live_preview.as_ref().map(Rc::downgrade);
        let get = Rc::new(get);
        move |value| {
            let Some(model) = model.upgrade() else { return };
            // Only drafts have no unacknowledged edits. Comparing with the daemon's
            // old snapshot here could discard a quick return to the original value.
            if model.is_draft() && get(&model.source.borrow()) == value {
                return;
            }
            let set = set.clone();
            let edit: SourceEdit = Box::new(move |source| set(source, value));
            let error = error.clone();
            let preview = preview.clone();
            let recovery_model = Rc::downgrade(&model);
            let finish: Finish = Box::new(move |result| {
                report(&error, &result);
                if result.is_err()
                    && let Some(preview) = preview.and_then(|preview| preview.upgrade())
                    && let Some(model) = recovery_model.upgrade()
                {
                    preview(&model.source.borrow());
                }
            });
            if model.is_draft() {
                model.submit_edit(edit, finish);
            } else if !model.syncing.get() {
                let _ = model.env.requests.send(Request {
                    action: Action::Edit(edit),
                    finish,
                    control: Some(control.clone()),
                });
            }
        }
    }

    /// `change` for setters that cannot fail.
    fn assign<T: PartialEq + Send + 'static>(
        &self,
        get: impl Fn(&ConfigSource) -> T + 'static,
        set: impl Fn(&mut ConfigSource, T) + Send + Clone + 'static,
        error: Weak<ValidationMessage>,
    ) -> impl Fn(T) + Clone + 'static {
        self.change(
            get,
            move |source, value| {
                set(source, value);
                Ok(())
            },
            error,
        )
    }

    /// A card of links to other pages, from each one’s title, symbol and summary.
    fn links<const N: usize>(
        &mut self,
        label: &str,
        links: impl Fn(&ConfigSource) -> [(&'static str, &'static str, String); N] + 'static,
        target: impl Fn(usize) -> LinkTarget<'static> + 'static,
    ) -> Rc<SettingsLinkList> {
        let model = self.model.clone();
        let list = Rc::new(SettingsLinkList::new(&self.ui, label, move |index| {
            if let Some(model) = model.upgrade() {
                model.env.open(target(index));
            }
        }));
        self.sync_when(&list, links, |list, links| {
            list.set_links(&links.clone().map(|(title, symbol, summary)| SettingsLink {
                title: title.into(),
                symbol: symbol.into(),
                summary,
            }));
        });
        list
    }

    /// Schema rows for `keys`, in order.
    fn fields<T: ConfigSchema>(
        &mut self,
        mut section: Section,
        keys: &[&str],
        get: fn(&ConfigSource) -> &T,
        set: fn(&mut ConfigSource) -> &mut T,
    ) -> Section {
        for key in keys {
            section = section.row(self.field(key, get, set));
        }
        section
    }

    fn field<T: ConfigSchema>(
        &mut self,
        key: &str,
        get: fn(&ConfigSource) -> &T,
        set: fn(&mut ConfigSource) -> &mut T,
    ) -> SettingsRow {
        let field = T::field(key).unwrap_or_else(|| panic!("unknown setting `{key}`"));
        self.schema_field(field, get, set)
            .unwrap_or_else(|| panic!("setting `{key}` needs a custom editor"))
    }

    fn switch(
        &mut self,
        title: &str,
        get: impl Fn(&ConfigSource) -> bool + 'static,
        set: impl Fn(&mut ConfigSource, bool) + Send + Clone + 'static,
    ) -> SettingsRow {
        let message = Rc::new(ValidationMessage::new(&self.ui));
        let get = Rc::new(get);
        let current = get.clone();
        let change = self.assign(move |s| current(s), set, Rc::downgrade(&message));
        let input = Rc::new(Switch::new(&self.ui).on_change(change));
        self.sync_when(&input, move |s| get(s), |input, value| input.set_value(*value));
        self.row(title, input, message)
    }

    fn percentage(
        &mut self,
        title: &str,
        range: impl Fn(&ConfigSource) -> (f64, f64) + Copy + 'static,
        get: impl Fn(&ConfigSource) -> f64 + Copy + 'static,
        set: impl Fn(&mut ConfigSource, f64) + Send + Clone + 'static,
    ) -> SettingsRow {
        let (slider, input, message) =
            self.numeric_controls(title, 100.0, false, move |s| Some(range(s)), get, set);
        // Percentages move in steps of five; the field still takes exact values.
        let slider = slider.unwrap();
        slider.set_step(5.0);
        self.row(
            title,
            NumberSlider::new(&self.ui, slider.clone(), input),
            message,
        )
        .stretch_slider(slider.ns_slider())
    }

    // Bind native controls independently of their form layout.
    fn numeric_controls(
        &mut self,
        title: &str,
        scale: f64,
        integer: bool,
        slider_range: impl Fn(&ConfigSource) -> Option<(f64, f64)> + Copy + 'static,
        get: impl Fn(&ConfigSource) -> f64 + Copy + 'static,
        set: impl Fn(&mut ConfigSource, f64) + Send + Clone + 'static,
    ) -> (Option<Rc<Slider>>, Rc<NumberField>, Rc<ValidationMessage>) {
        let message = Rc::new(ValidationMessage::new(&self.ui));
        let edit_preview = set.clone();
        let change = self.assign(get, set, Rc::downgrade(&message));
        let commit = move |value: f64| change(value / scale);
        let preview = self.live_preview.clone();
        let mut local_preview = None;
        let (slider, input) = self.number_input(
            title,
            integer,
            move |s| get(s) * scale,
            commit,
            move |s| slider_range(s).map(|(min, max)| (min, max, None)),
            move |model, v, dragging, min, max| {
                let value = if preview.is_some() && !integer {
                    (v * 10.0).round() / 10.0
                } else {
                    v.round()
                }
                .clamp(min, max);
                if let Some(preview) = &preview {
                    let local =
                        local_preview.get_or_insert_with(|| model.source.borrow().as_ref().clone());
                    edit_preview(local, value / scale);
                    preview(local);
                }
                if !dragging {
                    local_preview = None;
                }
                value
            },
        );
        (slider, input, message)
    }

    fn number_input(
        &mut self,
        title: &str,
        integer: bool,
        get: impl Fn(&ConfigSource) -> f64 + 'static,
        commit: impl Fn(f64) + Clone + 'static,
        range: impl Fn(&ConfigSource) -> Option<(f64, f64, Option<usize>)> + Copy + 'static,
        mut sample: impl FnMut(&Model, f64, bool, f64, f64) -> f64 + 'static,
    ) -> (Option<Rc<Slider>>, Rc<NumberField>) {
        let field = NumberField::new(&self.ui);
        let field = if integer { field.integer() } else { field };
        let input = Rc::new(if self.draft {
            field.on_edit(commit.clone())
        } else {
            field.on_change(commit.clone())
        });
        input.accessibility_label(title);
        let options = self.model.upgrade().and_then(|m| range(&m.source.borrow()));
        let slider = options.map(|(min, max, notches)| {
            input.hide_stepper();
            let model = self.model.clone();
            let mut slider = Slider::new(&self.ui).range(min, max).continuous(true);
            if let Some(count) = notches {
                input.width(70.0);
                slider = slider.notches(count);
            }
            let slider = Rc::new(NumberSlider::track(
                &self.ui,
                slider,
                &input,
                move |v, dragging| {
                    let model = model.upgrade()?;
                    let (min, max, _) = range(&model.source.borrow())?;
                    Some(sample(&model, v, dragging, min, max))
                },
                commit,
            ));
            slider.accessibility_label(title);
            slider
        });
        let weak_slider = slider.as_ref().map(Rc::downgrade);
        self.sync_when(
            &input,
            move |s| (get(s), range(s)),
            move |input, &(value, range)| {
                input.set_value(value);
                if let Some(slider) = weak_slider.as_ref().and_then(Weak::upgrade) {
                    if let Some((min, max, _)) = range {
                        slider.set_range(min, max);
                    }
                    slider.set_value(value);
                }
            },
        );
        (slider, input)
    }

    fn text(
        &mut self,
        title: &str,
        get: impl Fn(&ConfigSource) -> String + 'static,
        set: impl Fn(&mut ConfigSource, String) -> Result<(), String> + Send + Clone + 'static,
    ) -> SettingsRow {
        let message = Rc::new(ValidationMessage::new(&self.ui));
        let get = Rc::new(get);
        let current = get.clone();
        let commit = self.change(move |s| current(s), set, Rc::downgrade(&message));
        let field = TextField::new(&self.ui);
        let input = Rc::new(if self.draft {
            field.on_change(commit)
        } else {
            field.on_commit(commit)
        });
        self.sync_when(&input, move |s| get(s), |input, value| input.set_value(value));
        self.row(title, input, message)
    }

    fn popup<T: Clone + PartialEq + Send + 'static>(
        &mut self,
        title: &str,
        values: Vec<(&str, T)>,
        get: impl Fn(&ConfigSource) -> T + 'static,
        set: impl Fn(&mut ConfigSource, T) + Send + Clone + 'static,
    ) -> SettingsRow {
        let message = Rc::new(ValidationMessage::new(&self.ui));
        let get = Rc::new(get);
        let current = get.clone();
        let change = self.assign(move |s| current(s), set, Rc::downgrade(&message));
        let input = Rc::new(ChoicePopup::new(&self.ui, values, change));
        input.set_badge(&get(defaults()), Some("Default"));
        self.sync_when(&input, move |s| get(s), ChoicePopup::select_or_first);
        self.row(title, input, message)
    }

    /// A choice that follows another value until overridden. `source` comes first, such
    /// as “Use shared setting”, above the explicit values; while it’s chosen, `describe`
    /// names the value in effect beneath the popup, and the menu badges it with `badge`.
    fn following_popup<T: Clone + PartialEq + Send + 'static>(
        &mut self,
        title: &str,
        fallback: (&'static str, &'static str, fn(&str) -> String),
        values: Vec<(&'static str, T)>,
        get: impl Fn(&ConfigSource) -> Option<T> + 'static,
        followed: impl Fn(&ConfigSource) -> T + 'static,
        set: impl Fn(&mut ConfigSource, Option<T>) + Send + Clone + 'static,
    ) -> SettingsRow {
        let message = Rc::new(ValidationMessage::new(&self.ui));
        let get = Rc::new(get);
        let followed = Rc::new(followed);
        let current = get.clone();
        let change = self.assign(move |s| current(s), set, Rc::downgrade(&message));
        let control = Rc::new(FollowingPopup::new(&self.ui, title, fallback, values, change));
        self.sync_when(
            &control,
            move |source| (get(source), followed(source)),
            |control, (current, followed)| control.set_values(current.as_ref(), followed),
        );
        self.row(title, control.clone(), message).label_baseline(control.popup_view())
    }

    fn inherited_popup<T: Clone + PartialEq + Send + 'static>(
        &mut self,
        title: &str,
        values: Vec<(&str, T)>,
        get: impl Fn(&ConfigSource) -> Option<T> + Copy + 'static,
        default: impl Fn(&ConfigSource) -> T + Copy + 'static,
        set: impl Fn(&mut ConfigSource, Option<T>) + Send + Clone + 'static,
    ) -> SettingsRow {
        let message = Rc::new(ValidationMessage::new(&self.ui));
        let model = self.model.clone();
        let change = self.assign(get, set, Rc::downgrade(&message));
        let input = Rc::new(ChoicePopup::new(&self.ui, values, move |choice| {
            let Some(model) = model.upgrade() else { return };
            let value = (choice != default(&model.source.borrow())).then_some(choice);
            change(value);
        }));
        let badge = RefCell::new(None);
        self.sync_when(
            &input,
            move |s| (get(s), default(s)),
            move |input, (value, inherited)| {
                if badge.borrow().as_ref() != Some(inherited) {
                    if let Some(old) = badge.replace(Some(inherited.clone())) {
                        input.set_badge(&old, None);
                    }
                    input.set_badge(inherited, Some("Default"));
                }
                input.select_or_first(value.as_ref().unwrap_or(inherited));
            },
        );
        self.row(title, input, message)
    }

    fn enabled(&mut self, row: &SettingsRow, enabled: impl Fn(&ConfigSource) -> bool + 'static) {
        let view = row.control();
        let last = Cell::new(None);
        self.sync.push(Box::new(move |s| {
            let value = enabled(s);
            if last.replace(Some(value)) != Some(value) {
                view.set_enabled(value);
            }
        }));
    }
}

#[cfg(test)]
pub mod native_tests;
