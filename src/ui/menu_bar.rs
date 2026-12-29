// many ideas for how this works were taken from https://github.com/xiamaz/YabaiIndicator
use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use block2::RcBlock;
use cgs::ui::Ui;
use cgs::ui::drawing::Canvas;
use cgs::ui::image::Symbol;
use cgs::ui::menu::{Menu, MenuItem, StatusItem, title_with_symbol};
use cgs::ui::updates::UpdateItem;
use cgs::ui::window::{OpenPanel, SavePanel};
use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject};
use objc2_app_kit::{
    NSAccessibility, NSAlert, NSCellImagePosition, NSColor, NSCompositingOperation,
    NSControlStateValueOff, NSControlStateValueOn, NSEventModifierFlags, NSFont,
    NSFontAttributeName, NSFontWeightBold, NSFontWeightMedium, NSFontWeightSemibold,
    NSGraphicsContext, NSImage, NSImageSymbolConfiguration, NSMenuItem, NSSavePanel,
    NSStatusBarButton, NSTextAlignment, NSView,
};
use objc2_core_foundation::{
    CFAttributedString, CFDictionary, CFRetained, CFString, CGAffineTransform, CGFloat, CGPoint,
    CGRect, CGSize,
};
use objc2_core_graphics::{CGBlendMode, CGContext};
use objc2_core_text::{CTLine, kCTForegroundColorFromContextAttributeName};
use objc2_foundation::{
    MainThreadMarker, NSArray, NSAttributedStringKey, NSDictionary, NSMutableDictionary, NSNumber,
    NSSize, NSString, NSURL,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::actor::menu_bar::{DisplayWorkspaces, Workspace};
use crate::actor::reactor::{
    Command as ReactorTopCommand, Event as ReactorEvent, ReactorCommand, Sender as ReactorSender,
};
use crate::actor::wm_controller::{WmCmd, WmCommand};
use crate::common::config::{
    ActiveWorkspaceLabel, BindingModeStyle, LayoutMode, MenuBarDisplayMode, MenuBarSettings,
    TextIndicatorStyle, WorkspaceDisplayStyle, WorkspaceSelector, restore_file,
};
use crate::layout_engine::{LayoutCommand, LayoutEngine, RestoreScope, RestoreSource};
use crate::sys::hotkey::{Hotkey, KeyCode, Modifiers};
use crate::sys::screen::SpaceId;
use crate::sys::updates::{Status, UPDATES};
use crate::ui::common::compute_window_layout_metrics;

const CELL_WIDTH: f64 = 20.0;
const CELL_HEIGHT: f64 = 15.0;
const CELL_SPACING: f64 = 4.0;
const SEPARATOR_SPACING: f64 = 3.0;
const SEPARATOR_BOTTOM_PADDING: f64 = 3.0;
// Compact point-space geometry: single digits stay square, longer labels expand.
const LABEL_HEIGHT: f64 = 16.0;
const NOTICE_SIZE: f64 = 13.0;
const NOTICE_SPACING: f64 = 5.0;
const LABEL_SPACING: f64 = 3.0;
const LABEL_BORDER_WIDTH: f64 = 1.0;
const LABEL_CORNER_RADIUS: f64 = 2.0;
const LABEL_PADDING: f64 = 3.0;
const CORNER_RADIUS: f64 = 3.0;
const BORDER_WIDTH: f64 = 1.0;
const CONTENT_INSET: f64 = 2.0;
const FONT_SIZE: f64 = 11.0;

#[derive(Debug, Clone)]
pub enum MenuAction {
    SetLayout(LayoutMode),
    ToggleSpaceActivated,
    NextWorkspace,
    PrevWorkspace,
    SwitchToWorkspace(usize),
    SaveLayout(PathBuf),
    SaveMasterFile,
    RestoreLayout {
        path: PathBuf,
        scope: RestoreScope,
        source: RestoreSource,
    },
    RestoreMasterFile(RestoreScope),
    RefreshLayoutFiles,
    OpenGitHub,
    OpenDocumentation,
    OpenMatrix,
    OpenSponsor,
    OpenSettings,
    ReloadConfig,
    /// Install or restart into the update the menu shows.
    Update,
    QuitRift,
}

pub struct MenuIcon {
    status_item: StatusItem,
    view: MenuIconView,
    _menu: Rc<Menu>,
    update: Rc<OnceCell<UpdateItem>>,
    update_symbol: Option<&'static str>,
    menu_handler: Rc<MenuActionHandler>,
    layout_items: Vec<(LayoutMode, Retained<NSMenuItem>)>,
    workspace_item: Retained<NSMenuItem>,
    workspace_submenu: Rc<Menu>,
    workspace_items: Vec<WorkspaceMenuItem>,
    next_workspace_item: Retained<NSMenuItem>,
    prev_workspace_item: Retained<NSMenuItem>,
    tiling_item: Retained<NSMenuItem>,
    reload_item: Retained<NSMenuItem>,
    quit_item: Retained<NSMenuItem>,
    restore_workspace_menu: Rc<Menu>,
    restore_space_menu: Rc<Menu>,
    layout_folder: PathBuf,
    mtm: MainThreadMarker,
    prev_width: f64,
    render_key: Option<MenuIconRenderKey>,
    rendered_binding_mode: String,
    text_indicator: Option<TextIndicator>,
}

#[derive(Default)]
struct TextIndicator {
    displayed_workspace: Option<(usize, String, bool)>,
    labels: Vec<(usize, String)>,
    binding_mode: String,
    show_fullscreen: bool,
    images: HashMap<(TextIndicatorStyle, String, Option<String>), Option<Retained<NSImage>>>,
}

impl TextIndicator {
    fn workspace_image(
        &mut self,
        workspace: &Workspace,
        fullscreen: bool,
        style: TextIndicatorStyle,
        settings: &MenuBarSettings,
    ) -> Option<&NSImage> {
        let label = text_indicator_label(workspace, fullscreen).into_owned();
        let symbol = workspace_symbol_name(workspace, fullscreen, settings).map(str::to_owned);
        self.images
            .entry((style, label, symbol))
            .or_insert_with_key(|(style, label, symbol)| {
                text_indicator_image(label, symbol.as_deref(), *style)
            })
            .as_deref()
    }
}

struct WorkspaceMenuItem {
    identity: String,
    index: usize,
    name: String,
    item: Retained<NSMenuItem>,
}

impl MenuIcon {
    pub fn new(
        mtm: MainThreadMarker,
        action_tx: UnboundedSender<MenuAction>,
        reactor_tx: ReactorSender,
        layout_folder: &Path,
    ) -> Self {
        let status_item = StatusItem::new(&Ui::new(mtm));
        let view = MenuIconView::new(mtm);
        let menu_handler = MenuActionHandler::new(action_tx, reactor_tx);
        let built = build_static_menu(mtm, &menu_handler);
        status_item.ns_status_item().setMenu(Some(built.menu.ns_menu()));
        if let Some(btn) = status_item.ns_status_item().button(mtm) {
            btn.addSubview(&*view);
            view.setFrameSize(NSSize::new(0.0, 0.0));
            status_item.ns_status_item().setVisible(true);
        }

        let mut this = Self {
            status_item,
            view,
            _menu: built.menu,
            update: built.update,
            update_symbol: None,
            menu_handler,
            layout_items: built.layout_items,
            workspace_item: built.workspace_item,
            workspace_submenu: built.workspace_submenu,
            workspace_items: Vec::new(),
            next_workspace_item: built.next_workspace_item,
            prev_workspace_item: built.prev_workspace_item,
            tiling_item: built.tiling_item,
            reload_item: built.reload_item,
            quit_item: built.quit_item,
            restore_workspace_menu: built.restore_workspace_menu,
            restore_space_menu: built.restore_space_menu,
            layout_folder: layout_folder.to_path_buf(),
            mtm,
            prev_width: 0.0,
            render_key: None,
            rendered_binding_mode: String::new(),
            text_indicator: None,
        };
        this.menu_handler.set_layout_folder(layout_folder.to_path_buf());
        this.refresh_layout_library();
        this
    }

    pub fn update_config(&mut self, settings: &MenuBarSettings, hotkeys: &[(Hotkey, WmCommand)]) {
        let shortcuts = MenuShortcuts::from_hotkeys(hotkeys);
        set_menu_item_hotkey(&self.next_workspace_item, shortcuts.next_workspace.as_ref());
        set_menu_item_hotkey(&self.prev_workspace_item, shortcuts.prev_workspace.as_ref());
        set_menu_item_hotkey(&self.tiling_item, shortcuts.toggle_space_activation.as_ref());
        set_menu_item_hotkey(&self.reload_item, shortcuts.reload_config.as_ref());
        set_menu_item_hotkey(&self.quit_item, shortcuts.quit_rift.as_ref());
        for workspace in &self.workspace_items {
            let shortcut = shortcuts
                .switch_workspace_by_index
                .get(&workspace.index)
                .or_else(|| shortcuts.switch_workspace_by_name.get(&workspace.name));
            set_menu_item_hotkey(&workspace.item, shortcut);
        }

        let layout_folder = settings.resolved_layout_folder();
        if layout_folder != self.layout_folder {
            self.layout_folder = layout_folder.clone();
            self.menu_handler.set_layout_folder(layout_folder);
            self.refresh_layout_library();
        }
        if let Some(text) = &mut self.text_indicator {
            text.labels.clear();
            text.images.clear();
        }
    }

    pub fn sync_workspace_topology(
        &mut self,
        workspaces: &[Workspace],
        hotkeys: &[(Hotkey, WmCommand)],
    ) {
        let unchanged = self.workspace_items.len() == workspaces.len()
            && self.workspace_items.iter().zip(workspaces).all(|(item, workspace)| {
                item.identity == workspace.id
                    && item.index == workspace.index
                    && item.name == workspace.name
            });
        if unchanged {
            return;
        }

        for workspace in self.workspace_items.drain(..) {
            self.workspace_submenu.remove(&workspace.item);
        }

        let shortcuts = MenuShortcuts::from_hotkeys(hotkeys);
        for workspace in workspaces {
            let index = workspace.index;
            let native = self.menu_handler.add(
                &self.workspace_submenu,
                self.mtm,
                &workspace_menu_title(workspace),
                move |h| h.emit(MenuAction::SwitchToWorkspace(index)),
            );
            set_menu_item_checked(&native, workspace.is_active);
            set_menu_item_hotkey(
                &native,
                shortcuts
                    .switch_workspace_by_index
                    .get(&workspace.index)
                    .or_else(|| shortcuts.switch_workspace_by_name.get(&workspace.name)),
            );

            self.workspace_items.push(WorkspaceMenuItem {
                identity: workspace.id.clone(),
                index: workspace.index,
                name: workspace.name.clone(),
                item: native,
            });
        }

        self.workspace_item.setEnabled(!workspaces.is_empty());
    }

    pub fn update_menu_state(&self, active_space_is_activated: bool, workspaces: &[Workspace]) {
        let active = workspaces.iter().find(|workspace| workspace.is_active);
        let active_layout = active.and_then(|workspace| workspace.layout_mode.parse().ok());
        let active_id = active.map(|workspace| workspace.id.as_str());

        for (mode, item) in &self.layout_items {
            set_menu_item_checked(item, active_layout == Some(*mode));
        }
        for workspace in &self.workspace_items {
            set_menu_item_checked(&workspace.item, active_id == Some(workspace.identity.as_str()));
        }
        set_menu_item_checked(&self.tiling_item, active_space_is_activated);
    }

    pub fn refresh_layout_library(&mut self) {
        let files = Rc::new(layout_library_files_in(&self.layout_folder));
        let handler = &self.menu_handler;
        for (menu, scope) in [
            (&self.restore_workspace_menu, RestoreScope::Workspace),
            (&self.restore_space_menu, RestoreScope::Space),
        ] {
            menu.clear();
            handler.add(menu, self.mtm, "Master Layout", move |h| h.restore_master(scope));
            if !files.is_empty() {
                menu.add_separator();
                for (index, (name, _)) in files.iter().enumerate() {
                    let files = files.clone();
                    handler.add(menu, self.mtm, name, move |h| {
                        h.restore_layout(Some(files[index].1.clone()), scope)
                    });
                }
            }
            menu.add_separator();
            handler.add(menu, self.mtm, "Choose Layout File…", move |h| {
                h.restore_layout(h.choose_layout_path(), scope)
            });
        }
    }

    /// Offer an update that is downloaded, but not installed. The icon follows on its next
    /// `update_status_icon`.
    pub fn set_update(&self, status: Option<Status>) {
        if let Some(item) = self.update.get() {
            item.set(status);
        }
    }

    pub fn update_status_icon(
        &mut self,
        displays: &[DisplayWorkspaces],
        settings: &MenuBarSettings,
        binding_mode: &str,
    ) {
        let update_symbol = self.update.get().and_then(UpdateItem::refresh);
        if self.update_symbol != update_symbol {
            self.update_symbol = update_symbol;
            self.render_key = None;
            if let Some(text) = &mut self.text_indicator {
                text.labels.clear();
            }
        }
        let binding_mode = if settings.show_binding_mode && binding_mode != "default" {
            binding_mode
        } else {
            ""
        };
        if settings.display_style == WorkspaceDisplayStyle::Text {
            self.update_text_indicator(displays, settings, binding_mode);
            return;
        }
        if self.text_indicator.take().is_some() {
            if let Some(button) = self.status_item.ns_status_item().button(self.mtm) {
                set_status_button_content(&button, "", None, None);
                button.setAccessibilityLabel(None);
            }
            self.view.setHidden(false);
        }
        let render_inputs = render_inputs(displays, settings);
        let render_changed =
            self.render_key.as_ref().is_none_or(|key| !key.matches_inputs(&render_inputs));

        if render_inputs.is_empty() {
            if self.status_item.ns_status_item().isVisible() {
                self.status_item.ns_status_item().setVisible(false);
            }
            self.prev_width = 0.0;
            if render_changed {
                self.render_key = Some(MenuIconRenderKey::from_inputs(&render_inputs));
            }
            return;
        }

        if render_changed || self.rendered_binding_mode != binding_mode {
            let mut layout = build_layout(&render_inputs, &self.view.text_attrs, binding_mode);
            if let Some(image) = self.update_symbol.and_then(notice_image) {
                layout.push_notice(image);
            }
            self.rendered_binding_mode.clear();
            self.rendered_binding_mode.push_str(binding_mode);
            self.view.set_layout(layout);
            self.render_key = Some(MenuIconRenderKey::from_inputs(&render_inputs));
        }
        if !self.status_item.ns_status_item().isVisible() {
            self.status_item.ns_status_item().setVisible(true);
        }

        let size = self.view.layout.borrow().size;
        let width_changed = self.prev_width != size.width;
        if width_changed {
            self.prev_width = size.width;
            self.status_item.ns_status_item().setLength(size.width);
        }

        if let Some(button) = self.status_item.ns_status_item().button(self.mtm) {
            if width_changed {
                button.setNeedsLayout(true);
            }
            let frame = self.view.frame();
            if frame.size != size {
                self.view.setFrameSize(size);
            }
            let bounds = button.bounds();
            let origin = CGPoint::new(
                centered_origin(bounds.origin.x, bounds.size.width, size.width),
                centered_origin(bounds.origin.y, bounds.size.height, size.height),
            );
            if frame.origin != origin {
                self.view.setFrameOrigin(origin);
            }
        }
    }

    fn update_text_indicator(
        &mut self,
        displays: &[DisplayWorkspaces],
        settings: &MenuBarSettings,
        binding_mode: &str,
    ) {
        let item = self.status_item.ns_status_item();
        let active_workspace = active_status_workspace(displays);
        let visible = active_workspace.is_some();
        if item.isVisible() != visible {
            item.setVisible(visible);
        }
        let Some(active_workspace) = active_workspace else {
            return;
        };
        let Some(button) = item.button(self.mtm) else { return };
        let text = self.text_indicator.get_or_insert_with(|| {
            self.view.setHidden(true);
            button.setAlignment(NSTextAlignment::Center);
            TextIndicator::default()
        });
        let notice = self.update_symbol.and_then(notice_image);
        let notice = notice.as_deref();
        let show_fullscreen = settings.show_fullscreen_indicator;
        let (style, mode_title) = settings.text_indicator(binding_mode);
        let highlight = settings.show_binding_mode
            && settings.binding_mode_style == BindingModeStyle::Highlight;
        let binding_changed = text.binding_mode != binding_mode;
        let workspaces = || displays.iter().flat_map(|display| &display.workspaces);
        // Reserve enough space for every workspace, fullscreen state, and highlight. Compare
        // borrowed labels so switching workspaces does not allocate a new width key.
        if (!highlight && binding_changed)
            || text.show_fullscreen != show_fullscreen
            || !workspaces()
                .map(|workspace| (workspace.index, workspace.name.as_str()))
                .eq(text.labels.iter().map(|(index, name)| (*index, name.as_str())))
        {
            let styles: &[TextIndicatorStyle] = if highlight {
                &[TextIndicatorStyle::Plain, TextIndicatorStyle::Badge]
            } else {
                &[style]
            };
            text.images.clear();
            let mut width: f64 = 0.0;
            text.labels.clear();
            for workspace in workspaces() {
                for fullscreen in [false, true].into_iter().take(1 + usize::from(show_fullscreen)) {
                    for &style in styles {
                        let image = text.workspace_image(workspace, fullscreen, style, settings);
                        set_status_workspace(
                            &button, workspace, fullscreen, mode_title, image, notice,
                        );
                        // fittingSize would wrap the title to the current item length.
                        width = width.max(button.intrinsicContentSize().width.ceil());
                    }
                }
                text.labels.push((workspace.index, workspace.name.clone()));
            }
            text.show_fullscreen = show_fullscreen;
            if self.prev_width != width {
                item.setLength(width);
                self.prev_width = width;
            }
            // Measuring changes the button. Restore it even if the workspace stayed put.
            text.displayed_workspace = None;
        }
        let fullscreen = show_fullscreen && active_workspace.has_fullscreen;
        let displayed = text
            .displayed_workspace
            .as_ref()
            .map(|(index, name, fullscreen)| (*index, name.as_str(), *fullscreen));
        if binding_changed
            || displayed != Some((active_workspace.index, &active_workspace.name, fullscreen))
        {
            let image = text.workspace_image(active_workspace, fullscreen, style, settings);
            set_status_workspace(&button, active_workspace, fullscreen, mode_title, image, notice);
            let update = if notice.is_some() {
                ", update ready"
            } else {
                ""
            };
            let described = image.is_some() || mode_title != binding_mode || notice.is_some();
            let description = described.then(|| {
                let name = text_indicator_label(active_workspace, fullscreen);
                let label = if binding_mode.is_empty() {
                    format!("Rift, {name}{update}")
                } else {
                    format!("Rift, {name}, binding mode {binding_mode}{update}")
                };
                NSString::from_str(&label)
            });
            let label = description.unwrap_or_else(|| button.title());
            button.setAccessibilityLabel(Some(&label));
            text.binding_mode.clear();
            text.binding_mode.push_str(binding_mode);
            text.displayed_workspace =
                Some((active_workspace.index, active_workspace.name.clone(), fullscreen));
        }
    }
}

const BADGE_SIDE: f64 = 20.0;
const BADGE_CANVAS: CGSize = CGSize::new(BADGE_SIDE, BADGE_SIDE);
const BADGE_INSET: f64 = 3.0;
const BADGE_CONTENT: f64 = BADGE_SIDE - 2.0 * BADGE_INSET;
const MAX_BADGE_WIDTH: f64 = 160.0;
const PLAIN_SYMBOL_CONTENT: CGSize = CGSize::new(15.0, 13.0);

pub fn text_indicator_image(
    label: &str,
    symbol: Option<&str>,
    style: TextIndicatorStyle,
) -> Option<Retained<NSImage>> {
    if let Some(symbol) = symbol.filter(|s| !s.trim().is_empty()).and_then(Symbol::named) {
        return match style {
            TextIndicatorStyle::Plain => plain_symbol(symbol),
            TextIndicatorStyle::Badge => badge_symbol(&symbol),
        };
    }
    (style == TextIndicatorStyle::Badge).then(|| badge_label(label)).flatten()
}

fn badge_image(size: CGSize, draw: impl Fn(&CGContext, CGRect) + 'static) -> Retained<NSImage> {
    let handler = RcBlock::new(move |r: CGRect| {
        let Some(ctx) = NSGraphicsContext::currentContext() else {
            return Bool::NO;
        };
        let cg = ctx.CGContext();
        unsafe { CGContext::begin_transparency_layer(Some(&cg), None) };
        CGContext::set_rgb_fill_color(Some(&cg), 0.0, 0.0, 0.0, 1.0);
        add_rounded_rect(
            &cg,
            r.origin.x,
            r.origin.y,
            r.size.width,
            r.size.height,
            CORNER_RADIUS,
        );
        CGContext::fill_path(Some(&cg));
        CGContext::save_g_state(Some(&cg));
        draw(&cg, r);
        CGContext::restore_g_state(Some(&cg));
        CGContext::end_transparency_layer(Some(&cg));
        Bool::YES
    });
    let image = NSImage::imageWithSize_flipped_drawingHandler(size, false, &handler);
    image.setTemplate(true);
    image
}

fn plain_symbol(symbol: Retained<NSImage>) -> Option<Retained<NSImage>> {
    let rect = Symbol::centered(&symbol, BADGE_CANVAS, PLAIN_SYMBOL_CONTENT)?;
    let handler = RcBlock::new(move |_: CGRect| {
        symbol.drawInRect_fromRect_operation_fraction(
            rect,
            CGRect::ZERO,
            NSCompositingOperation::SourceOver,
            1.0,
        );
        Bool::YES
    });
    let image = NSImage::imageWithSize_flipped_drawingHandler(BADGE_CANVAS, false, &handler);
    image.setTemplate(true);

    Some(image)
}

fn badge_symbol(symbol: &NSImage) -> Option<Retained<NSImage>> {
    let config =
        NSImageSymbolConfiguration::configurationWithPointSize_weight(BADGE_CONTENT, unsafe {
            NSFontWeightSemibold
        })
        .configurationByApplyingConfiguration(
            &NSImageSymbolConfiguration::configurationPreferringMonochrome(),
        );
    let symbol = symbol.imageWithSymbolConfiguration(&config)?;
    let rect = Symbol::centered(&symbol, BADGE_CANVAS, CGSize::new(BADGE_CONTENT, BADGE_CONTENT))?;
    Some(badge_image(BADGE_CANVAS, move |_, _| {
        symbol.drawInRect_fromRect_operation_fraction(
            rect,
            CGRect::ZERO,
            NSCompositingOperation::DestinationOut,
            1.0,
        );
    }))
}

fn badge_label(label: &str) -> Option<Retained<NSImage>> {
    if label.trim().is_empty() {
        return None;
    }
    let line = build_cached_text_line(label, &build_text_attrs(&NSFont::menuBarFontOfSize(0.0)))?;
    let width = (line.width.ceil() + 2.0 * BADGE_INSET).max(BADGE_SIDE);
    if width > MAX_BADGE_WIDTH {
        return None;
    }
    let ct_line = line.line;
    Some(badge_image(CGSize::new(width, BADGE_SIDE), move |cg, r| {
        CGContext::set_text_matrix(Some(cg), CGAffineTransform {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        });
        let ink = unsafe { ct_line.image_bounds(Some(cg)) };
        if ink.size.width <= 0.0 || ink.size.height <= 0.0 {
            return;
        }
        let scale = (BADGE_CONTENT / ink.size.height)
            .min((r.size.width - 2.0 * BADGE_INSET) / ink.size.width)
            .min(1.0);
        let x = r.origin.x + r.size.width / 2.0 - (ink.origin.x + ink.size.width / 2.0) * scale;
        let y = r.origin.y + r.size.height / 2.0 - (ink.origin.y + ink.size.height / 2.0) * scale;
        CGContext::set_blend_mode(Some(cg), CGBlendMode::DestinationOut);
        CGContext::set_rgb_fill_color(Some(cg), 1.0, 1.0, 1.0, 1.0);
        CGContext::translate_ctm(Some(cg), x, y);
        CGContext::scale_ctm(Some(cg), scale, scale);
        CGContext::set_text_position(Some(cg), 0.0, 0.0);
        unsafe { ct_line.draw(cg) };
    }))
}

fn workspace_symbol_name<'a>(
    workspace: &Workspace,
    fullscreen: bool,
    settings: &'a MenuBarSettings,
) -> Option<&'a str> {
    (!fullscreen && !workspace.name.is_empty())
        .then(|| settings.workspace_symbols.get(&workspace.name))
        .flatten()
        .map(String::as_str)
        .filter(|symbol| !symbol.trim().is_empty())
}

fn set_status_workspace(
    button: &NSStatusBarButton,
    workspace: &Workspace,
    fullscreen: bool,
    binding_mode: &str,
    image: Option<&NSImage>,
    notice: Option<&NSImage>,
) {
    let title = if image.is_some() {
        Cow::Borrowed(binding_mode)
    } else {
        decorated_title(workspace, fullscreen, binding_mode)
    };
    set_status_button_content(button, &title, image, notice);
}

fn set_status_button_content(
    button: &NSStatusBarButton,
    title: &str,
    image: Option<&NSImage>,
    notice: Option<&NSImage>,
) {
    // Changing the title can reset the status button's image and image position.
    match notice {
        Some(notice) => button.setAttributedTitle(&title_with_symbol(title, notice)),
        None => button.setTitle(&NSString::from_str(title)),
    }
    let title_is_empty = title.is_empty() && notice.is_none();
    button.setImage(image);
    button.setImagePosition(match (image.is_some(), title_is_empty) {
        (true, true) => NSCellImagePosition::ImageOnly,
        (true, false) => NSCellImagePosition::ImageLeading,
        (false, _) => NSCellImagePosition::NoImage,
    });
}

fn active_status_workspace(displays: &[DisplayWorkspaces]) -> Option<&Workspace> {
    displays
        .iter()
        .find(|display| display.is_active_context)
        .or_else(|| displays.first())
        .and_then(|display| display.workspaces.iter().find(|workspace| workspace.is_active))
}

fn status_title<'a>(
    displays: &'a [DisplayWorkspaces],
    show_fullscreen: bool,
    binding_mode: &str,
) -> Cow<'a, str> {
    active_status_workspace(displays).map_or(Cow::Borrowed(""), |workspace| {
        decorated_title(
            workspace,
            show_fullscreen && workspace.has_fullscreen,
            binding_mode,
        )
    })
}

fn decorated_title<'a>(
    workspace: &'a Workspace,
    fullscreen: bool,
    binding_mode: &str,
) -> Cow<'a, str> {
    let label = text_indicator_label(workspace, fullscreen);
    if binding_mode.is_empty() {
        label
    } else {
        format!("{label} · {binding_mode}").into()
    }
}

fn text_indicator_label(workspace: &Workspace, fullscreen: bool) -> Cow<'_, str> {
    let label = workspace_label(workspace, ActiveWorkspaceLabel::Name);
    if fullscreen {
        format!("[{label}]").into()
    } else {
        label
    }
}

#[derive(Default)]
struct MenuIconLayout {
    size: CGSize,
    workspaces: Vec<WorkspaceRenderData>,
    separators: Vec<f64>,
    separator_line: Option<CachedTextLine>,
    binding_mode: Option<(f64, CachedTextLine)>,
    notice: Option<(f64, Retained<NSImage>)>,
}

impl MenuIconLayout {
    fn push_notice(&mut self, image: Retained<NSImage>) {
        let x = self.size.width + NOTICE_SPACING;
        self.size.width = x + image.size().width;
        self.notice = Some((x, image));
    }
}

struct WorkspaceRenderData {
    bg_rect: CGRect,
    fill_alpha: f64,
    windows: Vec<CGRect>,
    label_line: Option<CachedTextLine>,
    fullscreen_brackets: bool,
}

struct WorkspaceRenderInput<'a> {
    display_uuid: &'a str,
    space: SpaceId,
    workspace: &'a Workspace,
    label: Cow<'a, str>,
    fullscreen_brackets: bool,
    show_windows: bool,
}

fn render_inputs<'a>(
    displays: &'a [DisplayWorkspaces],
    settings: &MenuBarSettings,
) -> Vec<WorkspaceRenderInput<'a>> {
    let show_windows = settings.display_style == WorkspaceDisplayStyle::Layout;
    displays
        .iter()
        .filter(|display| !settings.current_display_only || display.is_active_context)
        .flat_map(|display| {
            display
                .workspaces
                .iter()
                .filter(|workspace| match settings.mode {
                    MenuBarDisplayMode::All => {
                        settings.show_empty || workspace.window_count > 0 || workspace.is_active
                    }
                    MenuBarDisplayMode::Active => workspace.is_active,
                })
                .map(move |workspace| WorkspaceRenderInput {
                    display_uuid: &display.display_uuid,
                    space: display.space,
                    workspace,
                    label: if show_windows {
                        Cow::Borrowed("")
                    } else {
                        let label = workspace_label(workspace, settings.active_label);
                        if settings.show_fullscreen_indicator && workspace.has_fullscreen {
                            Cow::Owned(format!("[{label}]"))
                        } else {
                            label
                        }
                    },
                    fullscreen_brackets: show_windows
                        && settings.show_fullscreen_indicator
                        && workspace.has_fullscreen,
                    show_windows,
                })
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
struct MenuIconRenderKey {
    workspaces: Vec<WorkspaceRenderKey>,
}

#[derive(Debug, PartialEq, Eq)]
struct WorkspaceRenderKey {
    display_uuid: String,
    space: SpaceId,
    workspace_id: String,
    label: String,
    fullscreen_brackets: bool,
    show_windows: bool,
    is_active: bool,
    window_count: usize,
    window_frames: Vec<[u64; 4]>,
}

impl MenuIconRenderKey {
    fn from_inputs(inputs: &[WorkspaceRenderInput<'_>]) -> Self {
        let workspaces = inputs
            .iter()
            .map(|input| WorkspaceRenderKey {
                display_uuid: input.display_uuid.to_owned(),
                space: input.space,
                workspace_id: input.workspace.id.clone(),
                label: input.label.to_string(),
                fullscreen_brackets: input.fullscreen_brackets,
                show_windows: input.show_windows,
                is_active: input.workspace.is_active,
                window_count: input
                    .show_windows
                    .then_some(input.workspace.window_count)
                    .unwrap_or_default(),
                window_frames: input
                    .show_windows
                    .then(|| input.workspace.windows.iter().map(frame_bits).collect())
                    .unwrap_or_default(),
            })
            .collect();
        Self { workspaces }
    }

    fn matches_inputs(&self, inputs: &[WorkspaceRenderInput<'_>]) -> bool {
        self.workspaces.len() == inputs.len()
            && self.workspaces.iter().zip(inputs).all(|(key, input)| {
                key.display_uuid == input.display_uuid
                    && key.space == input.space
                    && key.workspace_id == input.workspace.id
                    && key.label == input.label
                    && key.fullscreen_brackets == input.fullscreen_brackets
                    && key.show_windows == input.show_windows
                    && key.is_active == input.workspace.is_active
                    && (!input.show_windows || key.window_count == input.workspace.window_count)
                    && (!input.show_windows
                        || (key.window_frames.len() == input.workspace.windows.len()
                            && key.window_frames.iter().copied().eq(input
                                .workspace
                                .windows
                                .iter()
                                .map(frame_bits))))
            })
    }
}

struct CachedTextLine {
    line: CFRetained<CTLine>,
    width: f64,
    ascent: f64,
    descent: f64,
}

struct MenuIconView {
    canvas: Canvas,
    layout: Rc<RefCell<MenuIconLayout>>,
    text_attrs: Retained<NSDictionary<NSAttributedStringKey, AnyObject>>,
}

#[inline]
fn centered_origin(container_origin: f64, container_size: f64, content_size: f64) -> f64 {
    container_origin + (container_size - content_size) / 2.0
}

fn workspace_label(workspace: &Workspace, label_style: ActiveWorkspaceLabel) -> Cow<'_, str> {
    match label_style {
        ActiveWorkspaceLabel::Index => Cow::Owned((workspace.index + 1).to_string()),
        ActiveWorkspaceLabel::Name if !workspace.name.is_empty() => {
            Cow::Borrowed(workspace.name.as_str())
        }
        ActiveWorkspaceLabel::Name => Cow::Owned((workspace.index + 1).to_string()),
    }
}

#[inline]
fn workspace_cell_rect(x: f64, width: f64, height: f64) -> CGRect {
    // Keep the centered stroke entirely inside its cell so the first and last
    // borders are not clipped by the view bounds.
    let stroke_inset = BORDER_WIDTH / 2.0;
    CGRect::new(
        CGPoint::new(x + stroke_inset, stroke_inset),
        CGSize::new(width - BORDER_WIDTH, height - BORDER_WIDTH),
    )
}

fn as_any_object<T: Message>(obj: &T) -> &AnyObject {
    unsafe { &*(obj as *const T as *const AnyObject) }
}

fn layout_title(mode: &LayoutMode) -> &'static str {
    match mode {
        LayoutMode::Traditional => "Traditional",
        LayoutMode::Bsp => "BSP",
        LayoutMode::Floating => "Floating",
        LayoutMode::Stack => "Stack",
        LayoutMode::MasterStack => "Master Stack",
        LayoutMode::Scrolling => "Scrolling",
    }
}

fn frame_bits(frame: &CGRect) -> [u64; 4] {
    [
        frame.origin.x.to_bits(),
        frame.origin.y.to_bits(),
        frame.size.width.to_bits(),
        frame.size.height.to_bits(),
    ]
}

fn make_menu(mtm: MainThreadMarker, title: &str) -> Rc<Menu> {
    let menu = Menu::new(&Ui::new(mtm));
    menu.ns_menu().setTitle(&NSString::from_str(title));
    Rc::new(menu)
}

impl MenuActionHandler {
    fn add(
        self: &Rc<Self>,
        menu: &Menu,
        mtm: MainThreadMarker,
        title: &str,
        action: impl Fn(&Self) + 'static,
    ) -> Retained<NSMenuItem> {
        let handler = self.clone();
        let item = MenuItem::new(&Ui::new(mtm), title).on_activate(move |_| action(&handler));
        let native = item.ns_menu_item().retain();
        menu.add(item);
        native
    }
}

fn add_submenu(
    menu: &Menu,
    mtm: MainThreadMarker,
    title: &str,
) -> (Retained<NSMenuItem>, Rc<Menu>) {
    let submenu = make_menu(mtm, title);
    let item = MenuItem::new(&Ui::new(mtm), title).submenu(submenu.clone());
    let native = item.ns_menu_item().retain();
    menu.add(item);
    (native, submenu)
}

fn set_menu_item_checked(item: &NSMenuItem, checked: bool) {
    let state = if checked {
        NSControlStateValueOn
    } else {
        NSControlStateValueOff
    };
    if item.state() != state {
        item.setState(state);
    }
}

fn set_menu_item_hotkey(item: &NSMenuItem, hotkey: Option<&Hotkey>) {
    let (key, modifiers) = hotkey
        .and_then(menu_hotkey_to_key_equivalent)
        .unwrap_or(("", NSEventModifierFlags::empty()));
    item.setKeyEquivalent(&NSString::from_str(key));
    item.setKeyEquivalentModifierMask(modifiers);
}

fn workspace_menu_title(workspace: &Workspace) -> String {
    if workspace.name.is_empty() {
        format!("Workspace {}", workspace.index + 1)
    } else {
        format!("{} ({})", workspace.name, workspace.index + 1)
    }
}

fn layout_file_title(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    (!stem.starts_with('.')).then(|| stem.to_owned())
}

fn layout_library_files_in(directory: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut layouts = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .filter(|path| {
            path.extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("ron"))
        })
        .filter_map(|path| layout_file_title(&path).map(|title| (title, path)))
        .collect::<Vec<_>>();
    layouts.sort_by(|(title_a, path_a), (title_b, path_b)| {
        title_a
            .to_ascii_lowercase()
            .cmp(&title_b.to_ascii_lowercase())
            .then_with(|| path_a.cmp(path_b))
    });
    layouts
}

/// A symbol sized to sit beside the workspaces, in the menu bar's own color.
fn notice_image(symbol: &str) -> Option<Retained<NSImage>> {
    let config =
        NSImageSymbolConfiguration::configurationWithPointSize_weight(NOTICE_SIZE, unsafe {
            NSFontWeightMedium
        })
        .configurationByApplyingConfiguration(
            &NSImageSymbolConfiguration::configurationWithHierarchicalColor(&NSColor::labelColor()),
        );
    Symbol::named(symbol)?.imageWithSymbolConfiguration(&config)
}

struct BuiltStatusMenu {
    menu: Rc<Menu>,
    update: Rc<OnceCell<UpdateItem>>,
    layout_items: Vec<(LayoutMode, Retained<NSMenuItem>)>,
    workspace_item: Retained<NSMenuItem>,
    workspace_submenu: Rc<Menu>,
    next_workspace_item: Retained<NSMenuItem>,
    prev_workspace_item: Retained<NSMenuItem>,
    tiling_item: Retained<NSMenuItem>,
    reload_item: Retained<NSMenuItem>,
    quit_item: Retained<NSMenuItem>,
    restore_workspace_menu: Rc<Menu>,
    restore_space_menu: Rc<Menu>,
}

fn build_static_menu(mtm: MainThreadMarker, handler: &Rc<MenuActionHandler>) -> BuiltStatusMenu {
    // Focus-follows-mouse must stand down while this menu tracks, or the
    // pointer raises whatever window sits underneath and dismisses it.
    let reactor = handler.reactor_tx.clone();
    let pid = std::process::id() as i32;
    let update = Rc::new(OnceCell::<UpdateItem>::new());
    let notice = update.clone();
    let menu = Rc::new(Menu::new(&Ui::new(mtm)).on_tracking(move |open| {
        if open && let Some(item) = notice.get() {
            item.refresh();
        }
        reactor.send(if open {
            ReactorEvent::MenuOpened(pid)
        } else {
            ReactorEvent::MenuClosed(pid)
        });
    }));
    menu.ns_menu().setTitle(&NSString::from_str("Rift"));

    let proceed = handler.clone();
    let _ = update.set(UpdateItem::new(&Ui::new(mtm), &menu, &UPDATES, move || {
        proceed.emit(MenuAction::Update)
    }));

    let tiling_item = handler.add(&menu, mtm, "Tiling", |h| {
        h.emit(MenuAction::ToggleSpaceActivated)
    });
    set_menu_item_checked(&tiling_item, false);
    menu.add_separator();

    let (workspace_item, workspace_submenu) = add_submenu(&menu, mtm, "Workspace");
    let next_workspace_item = handler.add(&workspace_submenu, mtm, "Next Workspace", |h| {
        h.emit(MenuAction::NextWorkspace)
    });
    let prev_workspace_item = handler.add(&workspace_submenu, mtm, "Previous Workspace", |h| {
        h.emit(MenuAction::PrevWorkspace)
    });
    workspace_submenu.add_separator();
    workspace_item.setEnabled(false);

    let (_, layout_submenu) = add_submenu(&menu, mtm, "Layout");
    let modes = [
        LayoutMode::Traditional,
        LayoutMode::Bsp,
        LayoutMode::Floating,
        LayoutMode::Stack,
        LayoutMode::MasterStack,
        LayoutMode::Scrolling,
    ];
    let mut layout_items = Vec::with_capacity(modes.len());
    for mode in modes {
        let item = handler.add(&layout_submenu, mtm, layout_title(&mode), move |h| {
            h.emit(MenuAction::SetLayout(mode))
        });
        set_menu_item_checked(&item, false);
        layout_items.push((mode, item));
    }

    let (_, saved_layouts_menu) = add_submenu(&menu, mtm, "Saved Layouts");
    handler.add(&saved_layouts_menu, mtm, "Save Layout As…", |h| {
        if let Some(path) = h.choose_save_path() {
            h.emit(MenuAction::SaveLayout(path));
        }
    });
    handler.add(&saved_layouts_menu, mtm, "Update Master Layout", |h| {
        h.emit(MenuAction::SaveMasterFile)
    });
    handler.add(
        &saved_layouts_menu,
        mtm,
        "Restore Master Layout on All Displays",
        |h| h.restore_master(RestoreScope::Displays),
    );
    saved_layouts_menu.add_separator();
    let (_, restore_workspace_menu) = add_submenu(&saved_layouts_menu, mtm, "Restore Workspace");
    let (_, restore_space_menu) = add_submenu(&saved_layouts_menu, mtm, "Restore Space");

    menu.add_separator();
    let reload_item =
        handler.add(&menu, mtm, "Reload Config", |h| h.emit(MenuAction::ReloadConfig));
    let settings_item =
        handler.add(&menu, mtm, "Settings…", |h| h.emit(MenuAction::OpenSettings));
    settings_item.setKeyEquivalent(&NSString::from_str(","));
    settings_item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);

    menu.add_separator();
    let (_, help_menu) = add_submenu(&menu, mtm, "Help");
    handler.add(&help_menu, mtm, "Documentation", |h| {
        h.emit(MenuAction::OpenDocumentation)
    });
    handler.add(&help_menu, mtm, "GitHub", |h| h.emit(MenuAction::OpenGitHub));
    handler.add(&help_menu, mtm, "Matrix", |h| h.emit(MenuAction::OpenMatrix));

    menu.add_separator();
    let sponsor_item = handler.add(&menu, mtm, "Sponsor Rift on GitHub", |h| {
        h.emit(MenuAction::OpenSponsor)
    });
    if objc2::available!(macos = 14.4, ..) {
        sponsor_item.setSubtitle(Some(&NSString::from_str("help fund continued development")));
    }

    menu.add_separator();
    let quit_item = handler.add(&menu, mtm, "Quit Rift", |h| h.emit(MenuAction::QuitRift));

    BuiltStatusMenu {
        menu,
        update,
        layout_items,
        workspace_item,
        workspace_submenu,
        next_workspace_item,
        prev_workspace_item,
        tiling_item,
        reload_item,
        quit_item,
        restore_workspace_menu,
        restore_space_menu,
    }
}

#[derive(Default)]
struct MenuShortcuts {
    toggle_space_activation: Option<Hotkey>,
    next_workspace: Option<Hotkey>,
    prev_workspace: Option<Hotkey>,
    quit_rift: Option<Hotkey>,
    switch_workspace_by_index: HashMap<usize, Hotkey>,
    switch_workspace_by_name: HashMap<String, Hotkey>,
    reload_config: Option<Hotkey>,
}

impl MenuShortcuts {
    fn from_hotkeys(hotkeys: &[(Hotkey, WmCommand)]) -> Self {
        let mut out = Self::default();

        for (hotkey, command) in hotkeys {
            match command {
                WmCommand::Wm(WmCmd::ToggleSpaceActivated)
                | WmCommand::ReactorCommand(ReactorTopCommand::Reactor(
                    ReactorCommand::ToggleSpaceActivated,
                )) => {
                    out.toggle_space_activation.get_or_insert_with(|| hotkey.clone());
                }
                WmCommand::Wm(WmCmd::NextWorkspace)
                | WmCommand::ReactorCommand(ReactorTopCommand::Layout(
                    LayoutCommand::NextWorkspace(_),
                )) => {
                    out.next_workspace.get_or_insert_with(|| hotkey.clone());
                }
                WmCommand::Wm(WmCmd::PrevWorkspace)
                | WmCommand::ReactorCommand(ReactorTopCommand::Layout(
                    LayoutCommand::PrevWorkspace(_),
                )) => {
                    out.prev_workspace.get_or_insert_with(|| hotkey.clone());
                }
                WmCommand::Wm(WmCmd::SwitchToWorkspace(WorkspaceSelector::Index(i)))
                | WmCommand::ReactorCommand(ReactorTopCommand::Layout(
                    LayoutCommand::SwitchToWorkspace(i),
                )) => {
                    out.switch_workspace_by_index.entry(*i).or_insert_with(|| hotkey.clone());
                }
                WmCommand::Wm(WmCmd::SwitchToWorkspace(WorkspaceSelector::Name(name))) => {
                    out.switch_workspace_by_name
                        .entry(name.clone())
                        .or_insert_with(|| hotkey.clone());
                }
                WmCommand::ReactorCommand(ReactorTopCommand::Reactor(
                    ReactorCommand::SaveAndExit,
                )) => {
                    out.quit_rift.get_or_insert_with(|| hotkey.clone());
                }
                WmCommand::Wm(WmCmd::ReloadConfig) => {
                    out.reload_config.get_or_insert_with(|| hotkey.clone());
                }

                _ => {}
            }
        }

        out
    }
}

fn menu_hotkey_to_key_equivalent(hotkey: &Hotkey) -> Option<(&'static str, NSEventModifierFlags)> {
    let key = match hotkey.key_code {
        KeyCode::KeyA => "a",
        KeyCode::KeyB => "b",
        KeyCode::KeyC => "c",
        KeyCode::KeyD => "d",
        KeyCode::KeyE => "e",
        KeyCode::KeyF => "f",
        KeyCode::KeyG => "g",
        KeyCode::KeyH => "h",
        KeyCode::KeyI => "i",
        KeyCode::KeyJ => "j",
        KeyCode::KeyK => "k",
        KeyCode::KeyL => "l",
        KeyCode::KeyM => "m",
        KeyCode::KeyN => "n",
        KeyCode::KeyO => "o",
        KeyCode::KeyP => "p",
        KeyCode::KeyQ => "q",
        KeyCode::KeyR => "r",
        KeyCode::KeyS => "s",
        KeyCode::KeyT => "t",
        KeyCode::KeyU => "u",
        KeyCode::KeyV => "v",
        KeyCode::KeyW => "w",
        KeyCode::KeyX => "x",
        KeyCode::KeyY => "y",
        KeyCode::KeyZ => "z",
        KeyCode::Digit0 => "0",
        KeyCode::Digit1 => "1",
        KeyCode::Digit2 => "2",
        KeyCode::Digit3 => "3",
        KeyCode::Digit4 => "4",
        KeyCode::Digit5 => "5",
        KeyCode::Digit6 => "6",
        KeyCode::Digit7 => "7",
        KeyCode::Digit8 => "8",
        KeyCode::Digit9 => "9",
        KeyCode::Minus => "-",
        KeyCode::Equal => "=",
        KeyCode::BracketLeft => "[",
        KeyCode::BracketRight => "]",
        KeyCode::Semicolon => ";",
        KeyCode::Quote => "'",
        KeyCode::Backquote => "`",
        KeyCode::Backslash => "\\",
        KeyCode::Comma => ",",
        KeyCode::Period => ".",
        KeyCode::Slash => "/",
        _ => return None,
    };

    let mut flags = NSEventModifierFlags::empty();
    if hotkey.modifiers.intersects(Modifiers::META) {
        flags.insert(NSEventModifierFlags::Command);
    }
    if hotkey.modifiers.intersects(Modifiers::CONTROL) {
        flags.insert(NSEventModifierFlags::Control);
    }
    if hotkey.modifiers.intersects(Modifiers::ALT) {
        flags.insert(NSEventModifierFlags::Option);
    }
    if hotkey.modifiers.intersects(Modifiers::SHIFT) {
        flags.insert(NSEventModifierFlags::Shift);
    }

    Some((key, flags))
}

struct MenuActionHandler {
    action_tx: UnboundedSender<MenuAction>,
    reactor_tx: ReactorSender,
    layout_folder: RefCell<PathBuf>,
}

impl MenuActionHandler {
    fn new(action_tx: UnboundedSender<MenuAction>, reactor_tx: ReactorSender) -> Rc<Self> {
        Rc::new(Self {
            action_tx,
            reactor_tx,
            layout_folder: RefCell::new(PathBuf::new()),
        })
    }

    fn emit(&self, action: MenuAction) { let _ = self.action_tx.send(action); }

    fn set_layout_folder(&self, path: PathBuf) { *self.layout_folder.borrow_mut() = path; }

    fn set_default_layout_directory(&self, panel: &NSSavePanel) {
        let directory = self.layout_folder.borrow();
        if std::fs::create_dir_all(&*directory).is_ok() {
            let path = NSString::from_str(&directory.to_string_lossy());
            let url = NSURL::fileURLWithPath_isDirectory(&path, true);
            panel.setDirectoryURL(Some(&url));
        }
    }

    fn restrict_to_layout_files(panel: &NSSavePanel) {
        #[link(name = "UniformTypeIdentifiers", kind = "framework")]
        unsafe extern "C" {}
        // SAFETY: UTType returns an autoreleased type for the extension and
        // NSSavePanel accepts an NSArray<UTType *> on the main thread.
        unsafe {
            let extension = NSString::from_str("ron");
            let ron: Option<Retained<AnyObject>> = objc2::msg_send![
                objc2::class!(UTType), typeWithFilenameExtension: &*extension
            ];
            if let Some(ron) = ron {
                let types = NSArray::from_slice(&[&*ron]);
                let _: () = objc2::msg_send![panel, setAllowedContentTypes: &*types];
            }
        }
        panel.setAllowsOtherFileTypes(false);
    }

    fn choose_save_path(&self) -> Option<PathBuf> {
        let panel = SavePanel::new(&Ui::new(MainThreadMarker::new()?)).filename("layout.ron");
        self.set_default_layout_directory(panel.ns_save_panel());
        Self::restrict_to_layout_files(panel.ns_save_panel());
        panel.ns_save_panel().setCanCreateDirectories(true);
        panel.choose()
    }

    fn choose_layout_path(&self) -> Option<PathBuf> {
        let panel = OpenPanel::new(&Ui::new(MainThreadMarker::new()?)).files();
        self.set_default_layout_directory(panel.ns_open_panel());
        Self::restrict_to_layout_files(panel.ns_open_panel());
        panel.ns_open_panel().setAllowsMultipleSelection(false);
        panel.choose()
    }

    fn validate_layout_path(path: PathBuf) -> Option<PathBuf> {
        match LayoutEngine::validate_file(path.clone()) {
            Ok(_) => Some(path),
            Err(error) => {
                let mtm = MainThreadMarker::new()?;
                let alert = NSAlert::new(mtm);
                alert.setMessageText(&NSString::from_str("Couldn’t Load Layout"));
                alert.setInformativeText(&NSString::from_str(&format!(
                    "The layout file at “{}” could not be read.\n\n{error}",
                    path.display()
                )));
                let _ = alert.runModal();
                None
            }
        }
    }

    fn restore_master(&self, scope: RestoreScope) {
        if Self::validate_layout_path(restore_file()).is_some() {
            self.emit(MenuAction::RestoreMasterFile(scope));
        }
    }

    fn restore_layout(&self, path: Option<PathBuf>, scope: RestoreScope) {
        if let Some(path) = path.and_then(Self::validate_layout_path) {
            self.emit(MenuAction::RestoreLayout {
                path,
                scope,
                source: RestoreSource::SavedActiveSpace,
            });
        }
    }
}

#[cfg(test)]
mod layout_library_tests {
    use super::*;

    fn workspace(id: &str, index: usize, name: &str, active: bool, layout: &str) -> Workspace {
        Workspace {
            id: id.to_owned(),
            index,
            name: name.to_owned(),
            layout_mode: layout.to_owned(),
            is_active: active,
            window_count: 0,
            windows: Vec::new(),
            has_fullscreen: false,
        }
    }

    #[test]
    fn layout_library_only_lists_visible_ron_files_in_name_order() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("Work.RON"), "").unwrap();
        std::fs::write(directory.path().join("gaming.ron"), "").unwrap();
        std::fs::write(directory.path().join("notes.txt"), "").unwrap();
        std::fs::write(directory.path().join(".hidden.ron"), "").unwrap();
        std::fs::create_dir(directory.path().join("nested.ron")).unwrap();

        let layouts = layout_library_files_in(directory.path());
        let names = layouts.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>();

        assert_eq!(names, ["gaming", "Work"]);
    }

    fn displays() -> Vec<DisplayWorkspaces> {
        (1..=2)
            .map(|number| DisplayWorkspaces {
                display_uuid: format!("display-{number}"),
                space: SpaceId::new(number),
                is_active_context: number == 1,
                workspaces: vec![
                    workspace("one", 0, "main", true, "bsp"),
                    workspace("two", 1, "web", false, "stack"),
                ],
            })
            .collect()
    }

    #[test]
    fn text_title_names_only_the_active_workspace_on_the_active_display() {
        let mut displays = displays();
        displays[0].workspaces[0].is_active = false;
        displays[0].workspaces[1].is_active = true;
        assert_eq!(status_title(&displays, false, ""), "web");
        let settings = MenuBarSettings {
            workspace_symbols: [("web".into(), "book".into()), ("main".into(), " ".into())].into(),
            ..Default::default()
        };
        let active_symbol = |displays: &[DisplayWorkspaces], fullscreen| {
            workspace_symbol_name(active_status_workspace(displays).unwrap(), fullscreen, &settings)
        };
        assert_eq!(active_symbol(&displays, false), Some("book"));
        assert_eq!(active_symbol(&displays, true), None);
        displays[0].is_active_context = false;
        displays[1].is_active_context = true;
        assert_eq!(status_title(&displays, false, ""), "main");
        assert_eq!(active_symbol(&displays, false), None);
        displays[1].workspaces[0].name = "Web".into();
        assert_eq!(active_symbol(&displays, false), None);

        displays[1].workspaces[0].name.clear();
        displays[1].workspaces[0].has_fullscreen = true;
        assert_eq!(status_title(&displays, false, "resize"), "1 · resize");
        assert_eq!(status_title(&displays, true, "resize"), "[1] · resize");
        assert_eq!(status_title(&[], true, "resize"), "");
    }

    #[test]
    fn each_display_filters_independently_and_retains_active_empty_workspaces() {
        let mut displays = displays();
        for display in &mut displays {
            for workspace in &mut display.workspaces {
                workspace.window_count = 0;
            }
        }
        displays[1].workspaces[1].window_count = 1;
        for display_style in [WorkspaceDisplayStyle::Label, WorkspaceDisplayStyle::Layout] {
            let mut settings = MenuBarSettings {
                display_style,
                ..Default::default()
            };
            let inputs = render_inputs(&displays, &settings);
            assert_eq!(inputs.len(), 3);
            assert_eq!(
                inputs.iter().filter(|input| input.workspace.is_active).count(),
                2
            );
            assert_eq!(inputs[0].display_uuid, "display-1");
            assert_eq!(inputs[1].display_uuid, "display-2");
            settings.show_empty = true;
            assert_eq!(render_inputs(&displays, &settings).len(), 4);
            settings.current_display_only = true;
            for active in 0..2 {
                for (index, display) in displays.iter_mut().enumerate() {
                    display.is_active_context = index == active;
                }
                let inputs = render_inputs(&displays, &settings);
                assert_eq!(inputs.len(), 2);
                assert!(inputs.iter().all(|input| input.space == SpaceId::new(active as u64 + 1)));
            }
            settings.current_display_only = false;
            settings.mode = MenuBarDisplayMode::Active;
            let inputs = render_inputs(&displays, &settings);
            assert_eq!(inputs.len(), 2);
            assert!(inputs.iter().all(|input| input.workspace.is_active));
        }
    }

    #[test]
    fn grouped_geometry_highlights_both_displays_without_outer_gaps() {
        let mut displays = displays();
        displays[0].workspaces[1].name = "Development".into();
        displays[0].workspaces[1].index = 9;
        let attrs = build_text_attrs(&NSFont::systemFontOfSize_weight(FONT_SIZE, unsafe {
            NSFontWeightMedium
        }));
        for display_style in [WorkspaceDisplayStyle::Label, WorkspaceDisplayStyle::Layout] {
            let settings = MenuBarSettings {
                display_style,
                show_empty: true,
                ..Default::default()
            };
            let inputs = render_inputs(&displays, &settings);
            let layout = build_layout(&inputs, &attrs, "");
            let cells = &layout.workspaces;
            assert_eq!(cells.len(), 4);
            assert_eq!(cells[0].fill_alpha, 1.0);
            assert_eq!(cells[2].fill_alpha, 1.0);
            if display_style == WorkspaceDisplayStyle::Label {
                assert_eq!(cells[1].fill_alpha, 0.0);
                assert_eq!(cells[3].fill_alpha, 0.0);
            }
            if display_style == WorkspaceDisplayStyle::Label {
                for cell in cells {
                    let line = cell.label_line.as_ref().unwrap();
                    assert!(cell.bg_rect.size.width >= line.width + 2.0 * LABEL_PADDING);
                    assert!(cell.bg_rect.size.width >= LABEL_HEIGHT);
                }
            }
            let inset = if display_style == WorkspaceDisplayStyle::Label {
                0.0
            } else {
                BORDER_WIDTH / 2.0
            };
            assert_eq!(layout.separators, vec![
                cells[1].bg_rect.max().x + inset + SEPARATOR_SPACING
            ]);
            assert_eq!(cells[0].bg_rect.origin.x, inset);
            assert_eq!(cells[3].bg_rect.max().x + inset, layout.size.width);
            let single = build_layout(&render_inputs(&displays[..1], &settings), &attrs, "");
            assert!(single.separators.is_empty());
            assert!(single.separator_line.is_none());
            assert_eq!(build_layout(&[], &attrs, "").size.width, 0.0);
        }
    }

    #[test]
    fn fullscreen_indicator_brackets_labels_and_layouts_only_when_enabled() {
        let mut displays = displays();
        displays[0].workspaces[1].name = "Development".into();
        displays[0].workspaces[1].has_fullscreen = true;
        let labels = |displays: &[DisplayWorkspaces], settings: &MenuBarSettings| {
            render_inputs(displays, settings)
                .iter()
                .map(|input| input.label.to_string())
                .collect::<Vec<_>>()
        };
        let mut settings = MenuBarSettings {
            display_style: WorkspaceDisplayStyle::Label,
            active_label: ActiveWorkspaceLabel::Name,
            show_empty: true,
            ..Default::default()
        };
        assert_eq!(labels(&displays, &settings)[1], "Development");

        settings.show_fullscreen_indicator = true;
        let enabled = labels(&displays, &settings);
        assert_eq!(enabled[1], "[Development]");
        assert_eq!(enabled.iter().filter(|label| label.starts_with('[')).count(), 1);
        let key = MenuIconRenderKey::from_inputs(&render_inputs(&displays, &settings));
        displays[0].workspaces[1].has_fullscreen = false;
        assert!(!key.matches_inputs(&render_inputs(&displays, &settings)));
        assert_eq!(labels(&displays, &settings)[1], "Development");

        // Layout style draws miniatures, not labels.
        displays[0].workspaces[1].has_fullscreen = true;
        settings.display_style = WorkspaceDisplayStyle::Layout;
        assert!(labels(&displays, &settings).iter().all(String::is_empty));
        let inputs = render_inputs(&displays, &settings);
        let attrs = build_text_attrs(&NSFont::systemFontOfSize(12.0));
        let layout = build_layout(&inputs, &attrs, "");
        assert!(layout.workspaces[1].fullscreen_brackets);
        assert_eq!(
            layout.workspaces.iter().filter(|w| w.fullscreen_brackets).count(),
            1
        );
        let key = MenuIconRenderKey::from_inputs(&inputs);
        settings.show_fullscreen_indicator = false;
        let inputs = render_inputs(&displays, &settings);
        assert!(!key.matches_inputs(&inputs));
        let plain = build_layout(&inputs, &attrs, "");
        assert!(plain.workspaces.iter().all(|w| !w.fullscreen_brackets));
        assert!(layout.size.width > plain.size.width);
    }

    #[test]
    fn render_key_tracks_second_display_identity_order_and_state() {
        let base = displays();
        let settings = MenuBarSettings {
            display_style: WorkspaceDisplayStyle::Label,
            show_empty: true,
            ..Default::default()
        };
        let key = MenuIconRenderKey::from_inputs(&render_inputs(&base, &settings));
        assert!(key.matches_inputs(&render_inputs(&base, &settings)));
        let mut changed = base.clone();
        changed[1].workspaces[0].is_active = false;
        assert!(!key.matches_inputs(&render_inputs(&changed, &settings)));
        changed = base.clone();
        changed.reverse();
        assert!(!key.matches_inputs(&render_inputs(&changed, &settings)));
        changed = base.clone();
        changed.pop();
        assert!(!key.matches_inputs(&render_inputs(&changed, &settings)));
        changed = base.clone();
        changed[1].display_uuid = "replacement".into();
        assert!(!key.matches_inputs(&render_inputs(&changed, &settings)));
        changed = base.clone();
        changed[1].is_active_context = true;
        changed[0].is_active_context = false;
        assert!(key.matches_inputs(&render_inputs(&changed, &settings)));
    }
}

fn build_text_attrs(font: &NSFont) -> Retained<NSDictionary<NSAttributedStringKey, AnyObject>> {
    let dict = NSMutableDictionary::<NSAttributedStringKey, AnyObject>::new();
    unsafe {
        dict.setObject_forKeyedSubscript(
            Some(as_any_object(font)),
            ProtocolObject::from_ref(NSFontAttributeName),
        );
        dict.setObject_forKeyedSubscript(
            Some(as_any_object(&*NSNumber::numberWithBool(true))),
            ProtocolObject::from_ref::<NSString>(
                kCTForegroundColorFromContextAttributeName.as_ref(),
            ),
        );
    }
    unsafe { Retained::cast_unchecked(dict) }
}

fn build_cached_text_line(
    label: &str,
    attrs: &NSDictionary<NSAttributedStringKey, AnyObject>,
) -> Option<CachedTextLine> {
    if label.is_empty() {
        return None;
    }

    let label_ns = NSString::from_str(label);
    let cf_string: &CFString = label_ns.as_ref();
    let cf_dict_ref: &CFDictionary<NSAttributedStringKey, AnyObject> = attrs.as_ref();
    let cf_dict: &CFDictionary = cf_dict_ref.as_opaque();
    let attr_string = unsafe { CFAttributedString::new(None, Some(cf_string), Some(cf_dict)) }?;
    let line: CFRetained<CTLine> = unsafe { CTLine::with_attributed_string(attr_string.as_ref()) };

    let mut ascent: CGFloat = 0.0;
    let mut descent: CGFloat = 0.0;
    let mut leading: CGFloat = 0.0;
    let line_ref: &CTLine = line.as_ref();
    let width = unsafe { line_ref.typographic_bounds(&mut ascent, &mut descent, &mut leading) };

    Some(CachedTextLine {
        line,
        width: width as f64,
        ascent: ascent as f64,
        descent: descent as f64,
    })
}

impl MenuIconView {
    fn new(mtm: MainThreadMarker) -> Self { Self::build(mtm, true) }

    fn build(mtm: MainThreadMarker, clear_background: bool) -> Self {
        let font = NSFont::systemFontOfSize_weight(FONT_SIZE, unsafe { NSFontWeightMedium });
        let text_attrs = build_text_attrs(font.as_ref());
        let layout = Rc::new(RefCell::new(MenuIconLayout::default()));
        let draw_layout = layout.clone();
        let canvas = Canvas::new(&Ui::new(mtm), move |cg, bounds| {
            draw_menu_icon(cg, bounds, &draw_layout.borrow(), clear_background)
        });
        Self { canvas, layout, text_attrs }
    }

    fn set_layout(&self, layout: MenuIconLayout) {
        *self.layout.borrow_mut() = layout;
        self.canvas.redraw();
    }
}
impl std::ops::Deref for MenuIconView {
    type Target = NSView;

    fn deref(&self) -> &NSView { self.canvas.ns_view() }
}

/// An embedded indicator preview backed by sample workspaces.
pub struct MenuBarPreview {
    view: MenuIconView,
    displays: Vec<DisplayWorkspaces>,
}
impl MenuBarPreview {
    pub fn new(ui: &Ui) -> Self {
        let frame = |x, y, w, h| CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));
        let workspaces = [
            ("Writing", vec![
                frame(0.0, 0.0, 600.0, 800.0),
                frame(600.0, 0.0, 600.0, 800.0),
            ]),
            ("Development", vec![
                frame(0.0, 0.0, 800.0, 800.0),
                frame(800.0, 0.0, 400.0, 400.0),
                frame(800.0, 400.0, 400.0, 400.0),
            ]),
            ("Reading", vec![frame(0.0, 0.0, 1200.0, 800.0)]),
            ("Planning", vec![]),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (name, windows))| Workspace {
            id: name.into(),
            index: i,
            name: name.into(),
            layout_mode: "bsp".into(),
            is_active: i == 1,
            window_count: windows.len(),
            windows,
            has_fullscreen: name == "Reading",
        })
        .collect();
        // The containing native material owns the backdrop. Clear only the
        // standalone status-item surface, never an embedded menu bar's backing.
        let view = MenuIconView::build(ui.mtm(), false);
        Self {
            view,
            displays: vec![
                DisplayWorkspaces {
                    display_uuid: "preview".into(),
                    space: SpaceId::new(1),
                    is_active_context: true,
                    workspaces,
                },
                DisplayWorkspaces {
                    display_uuid: "preview-secondary".into(),
                    space: SpaceId::new(2),
                    is_active_context: false,
                    workspaces: vec![Workspace {
                        id: "mail".into(),
                        index: 0,
                        name: "Mail".into(),
                        layout_mode: "bsp".into(),
                        is_active: true,
                        window_count: 1,
                        windows: vec![frame(0.0, 0.0, 1200.0, 800.0)],
                        has_fullscreen: false,
                    }],
                },
            ],
        }
    }

    pub fn update(&self, settings: &MenuBarSettings) {
        self.view.setHidden(!settings.enabled);
        self.view.set_layout(self.layout(&self.displays, settings));
    }

    fn layout(&self, displays: &[DisplayWorkspaces], settings: &MenuBarSettings) -> MenuIconLayout {
        let binding_mode = if settings.show_binding_mode {
            "resize"
        } else {
            ""
        };
        if settings.display_style == WorkspaceDisplayStyle::Text {
            let title = status_title(displays, settings.show_fullscreen_indicator, binding_mode);
            return title_layout(&title);
        }
        build_layout(
            &render_inputs(displays, settings),
            &self.view.text_attrs,
            binding_mode,
        )
    }

    /// Render one example with the same drawing path as the menu bar indicator.
    pub fn choice_image(
        &self,
        style: WorkspaceDisplayStyle,
        label: ActiveWorkspaceLabel,
    ) -> Retained<NSImage> {
        let settings = MenuBarSettings {
            enabled: true,
            mode: MenuBarDisplayMode::All,
            display_style: style,
            active_label: label,
            current_display_only: true,
            show_binding_mode: false,
            show_fullscreen_indicator: false,
            ..Default::default()
        };
        let mut workspace = self.displays[0].workspaces[0].clone();
        workspace.is_active = style == WorkspaceDisplayStyle::Text;
        let displays = [DisplayWorkspaces {
            display_uuid: "example".into(),
            space: SpaceId::new(1),
            is_active_context: true,
            workspaces: vec![workspace],
        }];
        let layout = self.layout(&displays, &settings);
        let size = CGSize::new(layout.size.width.max(1.0), 20.0);
        let handler = RcBlock::new(move |bounds: CGRect| {
            let Some(context) = NSGraphicsContext::currentContext() else {
                return Bool::NO;
            };
            let cg = context.CGContext();
            CGContext::save_g_state(Some(&cg));
            CGContext::translate_ctm(Some(&cg), bounds.origin.x, bounds.origin.y);
            draw_menu_icon(&cg, CGRect::new(CGPoint::ZERO, bounds.size), &layout, false);
            CGContext::restore_g_state(Some(&cg));
            Bool::YES
        });
        NSImage::imageWithSize_flipped_drawingHandler(size, false, &handler)
    }

    pub fn width(&self) -> f64 { self.view.layout.borrow().size.width }
}
impl cgs::ui::view::NativeView for MenuBarPreview {
    fn ns_view(&self) -> &NSView { self.view.canvas.ns_view() }
}

/// Preview geometry for the text style, in the menu bar's own font like the native title.
fn title_layout(title: &str) -> MenuIconLayout {
    let attrs = build_text_attrs(&NSFont::menuBarFontOfSize(0.0));
    let line = build_cached_text_line(title, &attrs);
    let size = CGSize::new(line.as_ref().map_or(0.0, |line| line.width.ceil()), LABEL_HEIGHT);
    MenuIconLayout {
        size,
        binding_mode: line.map(|line| (0.0, line)),
        ..Default::default()
    }
}

fn label_cell_width(text_width: f64) -> f64 {
    // Keep breathing room around narrow glyphs such as 1 without clipping names.
    LABEL_HEIGHT.max((text_width * 2.0).ceil() / 2.0 + 2.0 * LABEL_PADDING)
}

fn build_layout(
    inputs: &[WorkspaceRenderInput<'_>],
    text_attrs: &NSDictionary<NSAttributedStringKey, AnyObject>,
    binding_mode: &str,
) -> MenuIconLayout {
    let count = inputs.len();
    let mut workspaces = Vec::with_capacity(count);
    let height = if inputs.first().is_some_and(|input| !input.show_windows) {
        LABEL_HEIGHT
    } else {
        CELL_HEIGHT
    };
    let mut width = 0.0;
    let mut previous_display = None;
    let mut separators = Vec::new();
    let mut separator_line = None;
    for input in inputs {
        let workspace = input.workspace;
        let display = (input.display_uuid, input.space);
        if let Some(previous) = previous_display {
            width += if previous == display {
                if input.show_windows {
                    CELL_SPACING
                } else {
                    LABEL_SPACING
                }
            } else {
                let line = separator_line.get_or_insert_with(|| {
                    // AeroSpace's largeTitle.bold pipe, rendered at half scale.
                    let font = NSFont::systemFontOfSize_weight(13.0, unsafe { NSFontWeightBold });
                    build_cached_text_line("|", &build_text_attrs(&font))
                        .expect("nonempty separator")
                });
                separators.push(width + SEPARATOR_SPACING);
                2.0 * SEPARATOR_SPACING + line.width
            };
        }
        previous_display = Some(display);
        let label_line = build_cached_text_line(&input.label, text_attrs);
        let cell_width = if input.show_windows {
            CELL_WIDTH
        } else {
            label_cell_width(label_line.as_ref().map_or(0.0, |line| line.width))
        };
        if input.fullscreen_brackets {
            width += 4.0;
        }
        let bg_rect = if input.show_windows {
            workspace_cell_rect(width, cell_width, height)
        } else {
            CGRect::new(CGPoint::new(width, 0.0), CGSize::new(cell_width, height))
        };
        width += cell_width + if input.fullscreen_brackets { 4.0 } else { 0.0 };

        let fill_alpha = if input.show_windows {
            if workspace.is_active {
                1.0
            } else if workspace.window_count > 0 {
                0.45
            } else {
                0.0
            }
        } else if workspace.is_active {
            1.0
        } else {
            0.0
        };

        let windows = if input.show_windows && !workspace.windows.is_empty() {
            const MIN_TILE_SIZE: f64 = 2.0;
            const WIN_GAP: f64 = 0.75;
            let layout = compute_window_layout_metrics(&workspace.windows, bg_rect, CONTENT_INSET);
            workspace
                .windows
                .iter()
                .rev()
                .map(|window| layout.rect_for(window, MIN_TILE_SIZE, WIN_GAP))
                .collect()
        } else {
            Vec::new()
        };

        workspaces.push(WorkspaceRenderData {
            bg_rect,
            fill_alpha,
            windows,
            label_line,
            fullscreen_brackets: input.fullscreen_brackets,
        });
    }

    let binding_mode = build_cached_text_line(binding_mode, text_attrs).map(|line| {
        let x = width + SEPARATOR_SPACING;
        width = x + line.width;
        (x, line)
    });
    MenuIconLayout {
        workspaces,
        separators,
        separator_line,
        binding_mode,
        notice: None,
        size: CGSize::new(width, height),
    }
}

fn add_rounded_rect(ctx: &CGContext, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let ctx = Some(ctx);
    let r = r.min(w / 2.0).min(h / 2.0);
    CGContext::begin_path(ctx);
    CGContext::move_to_point(ctx, x + r, y + h);
    CGContext::add_line_to_point(ctx, x + w - r, y + h);
    CGContext::add_arc_to_point(ctx, x + w, y + h, x + w, y + h - r, r);
    CGContext::add_line_to_point(ctx, x + w, y + r);
    CGContext::add_arc_to_point(ctx, x + w, y, x + w - r, y, r);
    CGContext::add_line_to_point(ctx, x + r, y);
    CGContext::add_arc_to_point(ctx, x, y, x, y + r, r);
    CGContext::add_line_to_point(ctx, x, y + h - r);
    CGContext::add_arc_to_point(ctx, x, y + h, x + r, y + h, r);
    CGContext::close_path(ctx);
}

fn draw_menu_icon(cg: &CGContext, bounds: CGRect, layout: &MenuIconLayout, clear_background: bool) {
    if clear_background {
        CGContext::clear_rect(Some(cg), bounds);
    }
    // AppKit text controls may leave a flipped text matrix in an embedded
    // drawing context. Core Text needs its own upright point-space matrix.
    CGContext::set_text_matrix(Some(cg), CGAffineTransform {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        tx: 0.0,
        ty: 0.0,
    });
    CGContext::set_alpha(Some(cg), 1.0);
    CGContext::set_blend_mode(Some(cg), CGBlendMode::Normal);
    unsafe {
        CGContext::begin_transparency_layer(Some(cg), None);
    }

    let y_offset = (bounds.size.height - layout.size.height) / 2.0;
    // Resolve dynamic AppKit color at draw time, under the view's effective appearance.
    let foreground = NSColor::labelColor();
    foreground.setStroke();
    CGContext::set_line_width(Some(cg), BORDER_WIDTH);

    for workspace in layout.workspaces.iter() {
        let is_label = workspace.label_line.is_some();
        let corner_radius = if is_label {
            LABEL_CORNER_RADIUS
        } else {
            CORNER_RADIUS
        };
        CGContext::set_line_width(
            Some(cg),
            if is_label {
                LABEL_BORDER_WIDTH
            } else {
                BORDER_WIDTH
            },
        );
        if is_label {
            unsafe {
                CGContext::begin_transparency_layer(Some(cg), None);
            }
        }
        let rect = workspace.bg_rect;
        let bg_y = rect.origin.y + y_offset;

        if workspace.fill_alpha > 0.0 {
            add_rounded_rect(
                cg,
                rect.origin.x,
                bg_y,
                rect.size.width,
                rect.size.height,
                corner_radius,
            );
            if is_label {
                foreground.setFill();
            } else {
                foreground.colorWithAlphaComponent(workspace.fill_alpha).setFill();
            }
            CGContext::fill_path(Some(cg));
        }

        // SwiftUI's strokeBorder is entirely inside the cell; an active
        // label is a solid shape without an additional outline.
        if !is_label || workspace.fill_alpha == 0.0 {
            let inset = if is_label {
                LABEL_BORDER_WIDTH / 2.0
            } else {
                0.0
            };
            add_rounded_rect(
                cg,
                rect.origin.x + inset,
                bg_y + inset,
                rect.size.width - 2.0 * inset,
                rect.size.height - 2.0 * inset,
                corner_radius - inset,
            );
            CGContext::stroke_path(Some(cg));
        }

        for window in &workspace.windows {
            add_rounded_rect(
                cg,
                window.origin.x,
                window.origin.y + y_offset,
                window.size.width,
                window.size.height,
                1.5,
            );
            foreground.setFill();
            CGContext::fill_path(Some(cg));

            CGContext::save_g_state(Some(cg));
            CGContext::set_blend_mode(Some(cg), CGBlendMode::DestinationOut);
            CGContext::set_rgb_stroke_color(Some(cg), 1.0, 1.0, 1.0, 1.0);
            CGContext::set_line_width(Some(cg), 1.5);
            add_rounded_rect(
                cg,
                window.origin.x,
                window.origin.y + y_offset,
                window.size.width,
                window.size.height,
                1.5,
            );
            CGContext::stroke_path(Some(cg));
            CGContext::restore_g_state(Some(cg));
        }

        if workspace.fullscreen_brackets {
            CGContext::save_g_state(Some(cg));
            foreground.setStroke();
            CGContext::set_line_width(Some(cg), 1.0);
            CGContext::begin_path(Some(cg));
            for (x, inward) in [
                (rect.origin.x - 3.0, 2.0),
                (rect.origin.x + rect.size.width + 3.0, -2.0),
            ] {
                CGContext::move_to_point(Some(cg), x + inward, bg_y);
                CGContext::add_line_to_point(Some(cg), x, bg_y);
                CGContext::add_line_to_point(Some(cg), x, bg_y + rect.size.height);
                CGContext::add_line_to_point(Some(cg), x + inward, bg_y + rect.size.height);
            }
            CGContext::stroke_path(Some(cg));
            CGContext::restore_g_state(Some(cg));
        }

        if let Some(label_line) = &workspace.label_line {
            let text_x = centered_origin(rect.origin.x, rect.size.width, label_line.width);
            let baseline_y =
                centered_origin(bg_y, rect.size.height, label_line.ascent + label_line.descent)
                    + label_line.descent;

            CGContext::save_g_state(Some(cg));
            if workspace.fill_alpha > 0.0 {
                CGContext::set_blend_mode(Some(cg), CGBlendMode::DestinationOut);
                CGContext::set_rgb_fill_color(Some(cg), 1.0, 1.0, 1.0, 1.0);
            } else {
                foreground.setFill();
            }
            CGContext::set_text_position(Some(cg), text_x as CGFloat, baseline_y as CGFloat);
            let line_ref: &CTLine = label_line.line.as_ref();
            unsafe { line_ref.draw(cg) };
            CGContext::restore_g_state(Some(cg));
        }
        if is_label {
            CGContext::end_transparency_layer(Some(cg));
        }
    }

    if let Some((x, line)) = &layout.binding_mode {
        foreground.setFill();
        let baseline = centered_origin(y_offset, layout.size.height, line.ascent + line.descent)
            + line.descent;
        CGContext::set_text_position(Some(cg), *x, baseline);
        unsafe { line.line.draw(cg) };
    }

    if let Some((x, image)) = &layout.notice {
        let size = image.size();
        let y = centered_origin(y_offset, layout.size.height, size.height);
        image.drawInRect(CGRect::new(CGPoint::new(*x, y), size));
    }

    if let Some(line) = &layout.separator_line {
        foreground.setFill();
        CGContext::set_alpha(Some(cg), 0.6);
        // Center the glyph plus bottom padding, as in AeroSpace's HStack.
        let baseline = centered_origin(
            y_offset,
            layout.size.height,
            line.ascent + line.descent + SEPARATOR_BOTTOM_PADDING,
        ) + line.descent
            + SEPARATOR_BOTTOM_PADDING;
        for &x in &layout.separators {
            CGContext::set_text_position(Some(cg), x, baseline);
            unsafe {
                line.line.draw(cg);
            }
        }
    }
    CGContext::end_transparency_layer(Some(cg));
}
