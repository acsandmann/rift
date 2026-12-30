//! Interface preferences. Previews are event-driven native views, never windows.
use cgs::ui::app::Application;
use cgs::ui::controls::{Button, NumberSlider, PathField, SymbolPicker};
use cgs::ui::image::ImageView;
use cgs::ui::input::KeyRecorder;
use cgs::ui::layout::{GroupBox, HStack, Spacer, VStack, uniform_insets};
use cgs::ui::settings::{Section, SettingsPage, SettingsRow, ValidationMessage};
use cgs::ui::style::Font;
use cgs::ui::tabs::TabSelector;
use cgs::ui::text::{Caption, Label};
use cgs::ui::view::{NativeControl, NativeView, WeakView};
use cgs::ui::{Insets, Ui};
use objc2_app_kit::*;
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_foundation::NSString;

use super::interface_preview::StackPreview;
use super::*;
use crate::common::config::*;
use crate::sys::hotkey::Hotkey;
use crate::ui::menu_bar::{MenuBarPreview, text_indicator_image};

fn workspace_symbols(f: &mut FormBuilder, preview: &HStack) -> Rc<PageHost> {
    let ui = f.ui;
    let host = Rc::new(PageHost::content_sized(&ui));
    let selected = Rc::new(RefCell::new(String::new()));
    let binding = Rc::new(Cell::new(false));
    let style = Rc::new(Cell::new(TextIndicatorStyle::default()));
    let icon = Rc::new(ImageView::new(&ui, &NSImage::new()));
    let label = Rc::new(Label::new(&ui, "").font(&NSFont::menuBarFontOfSize(0.0)).truncating());
    preview.add(icon.clone());
    preview.add(label.clone());
    let show = {
        let (selected, binding, style) = (selected.clone(), binding.clone(), style.clone());
        move |name: &str, value: &str| {
            selected.replace(name.to_owned());
            let image = text_indicator_image(name, Some(value), style.get());
            let view = icon.ns_image_view();
            view.setImage(image.as_deref());
            view.setAccessibilityLabel(
                image.is_some().then(|| NSString::from_str(name)).as_deref(),
            );
            view.setAccessibilityElement(image.is_some());
            icon.set_hidden(image.is_none());
            label.set_hidden(image.is_some() && !binding.get());
            match (image.is_some(), binding.get()) {
                (true, _) => label.set_text("resize"),
                (false, true) => label.set_text(&format!("{name} · resize")),
                (false, false) => label.set_text(name),
            }
        }
    };
    let model = f.model.clone();
    let rows = RefCell::new(Vec::<(String, Rc<SymbolPicker>)>::new());
    let state = |s: &ConfigSource| {
        let mut names = Vec::new();
        for name in (0..s.virtual_workspaces.default_workspace_count)
            .map(|i| s.virtual_workspaces.workspace_name(i))
            .chain(s.settings.ui.menu_bar.workspace_symbols.keys().cloned())
        {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        (names, s.settings.ui.menu_bar.clone())
    };
    f.sync_when(&host, state, move |host, (names, settings)| {
        let mut rows = rows.borrow_mut();
        if !rows.iter().map(|(name, _)| name).eq(names) {
            rows.clear();
            let mut section = Section::new(&ui, "Workspace symbols");
            for name in names {
                let message = Rc::new(ValidationMessage::new(&ui));
                let (error, model, target, preview) = (
                    Rc::downgrade(&message),
                    model.clone(),
                    name.clone(),
                    show.clone(),
                );
                let picker = Rc::new(SymbolPicker::new(&ui).reset_title("Use Name").on_change(
                    move |value| {
                        let key = target.clone();
                        preview(&key, value.as_deref().unwrap_or_default());
                        Model::submit(
                            &model,
                            Box::new(move |s| {
                                let symbols = &mut s.settings.ui.menu_bar.workspace_symbols;
                                match value {
                                    Some(value) => {
                                        symbols.insert(key, value);
                                    }
                                    None => {
                                        symbols.remove(&key);
                                    }
                                }
                                Ok(())
                            }),
                            error.clone(),
                        );
                    },
                ));
                section =
                    section.row(SettingsRow::with_validation(&ui, name, picker.clone(), message));
                rows.push((name.clone(), picker));
            }
            let hint =
                "In Text style, choose a symbol for each workspace. Select Use Name to reset.";
            host.set_page(section.footer(Caption::new(&ui, hint)));
        }
        let enabled = settings.enabled && settings.display_style == WorkspaceDisplayStyle::Text;
        for (name, picker) in rows.iter() {
            picker.set_enabled(enabled);
            picker.set_value(settings.workspace_symbols.get(name).map(String::as_str));
        }
        let (indicator_style, mode_title) = settings.text_indicator("resize");
        binding.set(!mode_title.is_empty());
        style.set(indicator_style);
        let active = names.iter().find(|n| **n == *selected.borrow()).or_else(|| names.first());
        if let Some(name) = active {
            show(
                name,
                settings.workspace_symbols.get(name).map_or("", String::as_str),
            );
        }
    });
    host
}

pub(super) fn menu_bar(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    f.tooltips = true;
    let indicator = Rc::new(MenuBarPreview::new(&ui));
    indicator.height(24.0);
    let width = indicator.ns_view().widthAnchor().constraintEqualToConstant(100.0);
    width.setActive(true);
    let disabled = Rc::new(Caption::single_line(&ui, "Rift indicator is hidden"));
    let text = Rc::new(HStack::new(&ui).spacing(4.0));
    let symbols = workspace_symbols(&mut f, &text);
    let bar = HStack::new(&ui)
        .spacing(10.0)
        .insets(Insets {
            top: 12.0,
            left: 12.0,
            bottom: 12.0,
            right: 12.0,
        })
        .push(Label::new(&ui, "").font(&NSFont::systemFontOfSize(16.0)))
        .push(Label::new(&ui, "Finder").font(&NSFont::systemFontOfSize(12.0)))
        .push(Spacer::new(&ui))
        .push(disabled.clone())
        .push(indicator.clone())
        .push(text.clone())
        .push(Label::new(&ui, "9:41").font(&NSFont::systemFontOfSize(12.0)));
    let stage = GroupBox::stage_with_insets(&ui, bar, uniform_insets(0.0));
    f.sync_when(
        &indicator,
        |s| s.settings.ui.menu_bar.clone(),
        move |view, settings| {
            let is_text = settings.display_style == WorkspaceDisplayStyle::Text;
            text.set_hidden(!settings.enabled || !is_text);
            if is_text {
                view.set_hidden(true);
            } else {
                view.update(settings);
            }
            width.setConstant(if settings.enabled && !is_text {
                view.width()
            } else {
                0.0
            });
            disabled.set_hidden(settings.enabled);
        },
    );
    let preview_caption = Rc::new(Caption::new(&ui, ""));
    f.sync_when(
        &preview_caption,
        |s| {
            (
                s.settings.ui.menu_bar.enabled,
                s.settings.ui.menu_bar.current_display_only,
                s.settings.ui.menu_bar.display_style,
            )
        },
        |caption, (enabled, current_display_only, style)| {
            caption.set_text(if !enabled {
                "Turn on the indicator to see workspace information in your menu bar."
            } else if *style == WorkspaceDisplayStyle::Text {
                "Live preview · last workspace edited"
            } else if *current_display_only {
                "Live preview · current display · Development is active"
            } else {
                "Live preview · two displays separated by a divider"
            });
        },
    );
    let preview = Section::form(&ui, "").content(stage).footer(preview_caption);
    let visibility = f.fields(
        Section::new(&ui, "Menu bar"),
        &["enabled", "show_binding_mode"],
        |s| &s.settings.ui.menu_bar,
        |s| &mut s.settings.ui.menu_bar,
    );
    let display = f
        .field(
            "current_display_only",
            |s| &s.settings.ui.menu_bar,
            |s| &mut s.settings.ui.menu_bar,
        )
        .description("Follows the display with the active macOS menu bar.");
    let workspace_filters_enabled = |s: &ConfigSource| {
        let settings = &s.settings.ui.menu_bar;
        settings.enabled && settings.display_style != WorkspaceDisplayStyle::Text
    };
    f.enabled(&display, workspace_filters_enabled);
    let mode = f.popup(
        "Workspaces to show",
        vec![
            ("All workspaces", MenuBarDisplayMode::All),
            ("Active workspace", MenuBarDisplayMode::Active),
        ],
        |s| s.settings.ui.menu_bar.mode,
        |s, value| s.settings.ui.menu_bar.mode = value,
    );
    f.enabled(&mode, workspace_filters_enabled);
    let empty = f.field(
        "show_empty",
        |s| &s.settings.ui.menu_bar,
        |s| &mut s.settings.ui.menu_bar,
    );
    let empty_hint = Rc::new(Caption::new(&ui, ""));
    f.sync_when(
        &empty_hint,
        |s| s.settings.ui.menu_bar.mode,
        |hint, mode| {
            hint.set_text(if *mode == MenuBarDisplayMode::All {
                "The active workspace is always included."
            } else {
                "Choose All workspaces to include empty workspaces."
            });
        },
    );
    let empty = empty.description_view(empty_hint);
    f.enabled(&empty, move |s| {
        workspace_filters_enabled(s) && s.settings.ui.menu_bar.mode == MenuBarDisplayMode::All
    });
    let workspaces = Section::new(&ui, "Workspaces").row(display).row(mode).row(empty);
    let message = Rc::new(ValidationMessage::new(&ui));
    let weak_model = f.model.clone();
    let error = Rc::downgrade(&message);
    const STYLES: [(&str, WorkspaceDisplayStyle, ActiveWorkspaceLabel); 4] = [
        (
            "Layout",
            WorkspaceDisplayStyle::Layout,
            ActiveWorkspaceLabel::Index,
        ),
        (
            "Index",
            WorkspaceDisplayStyle::Label,
            ActiveWorkspaceLabel::Index,
        ),
        ("Name", WorkspaceDisplayStyle::Label, ActiveWorkspaceLabel::Name),
        ("Text", WorkspaceDisplayStyle::Text, ActiveWorkspaceLabel::Name),
    ];
    let style = Rc::new(
        TabSelector::choices(&ui, &STYLES.map(|(name, _, _)| (name, None))).on_change(
            move |index| {
                Model::submit(
                    &weak_model,
                    Box::new(move |s| {
                        if let Some(&(_, style, label)) = STYLES.get(index) {
                            let settings = &mut s.settings.ui.menu_bar;
                            settings.display_style = style;
                            if style == WorkspaceDisplayStyle::Label {
                                settings.active_label = label;
                            }
                        }
                        Ok(())
                    }),
                    error.clone(),
                );
            },
        ),
    );
    for (index, (name, display, label)) in STYLES.into_iter().enumerate() {
        let image = indicator.choice_image(display, label);
        let control = style.ns_segmented_control();
        control.setImage_forSegment(Some(&image), index as isize);
        control.setToolTip_forSegment(
            Some(&objc2_foundation::NSString::from_str(name)),
            index as isize,
        );
    }
    style.accessibility_label(
        "Show workspaces as: layouts, indexes, names, or current workspace text",
    );
    f.sync_when(
        &style,
        |s| {
            let settings = &s.settings.ui.menu_bar;
            (settings.display_style, settings.active_label, settings.enabled)
        },
        |style, (display_style, active_label, enabled)| {
            let index = STYLES.iter().position(|&(_, display, label)| {
                display == *display_style
                    && (display != WorkspaceDisplayStyle::Label || label == *active_label)
            });
            style.set_selected(index.unwrap_or_default());
            style.ns_segmented_control().setEnabled(*enabled);
        },
    );
    let style = f.row("Show workspaces as", style, message);
    let fullscreen = f.field(
        "show_fullscreen_indicator",
        |s| &s.settings.ui.menu_bar,
        |s| &mut s.settings.ui.menu_bar,
    );
    let text_indicator_style = f.field(
        "text_indicator_style",
        |s| &s.settings.ui.menu_bar,
        |s| &mut s.settings.ui.menu_bar,
    );
    f.enabled(&text_indicator_style, |s| {
        let settings = &s.settings.ui.menu_bar;
        settings.enabled && settings.display_style == WorkspaceDisplayStyle::Text
    });
    let binding_mode_style = f.field(
        "binding_mode_style",
        |s| &s.settings.ui.menu_bar,
        |s| &mut s.settings.ui.menu_bar,
    );
    f.enabled(&binding_mode_style, |s| {
        let m = &s.settings.ui.menu_bar;
        m.enabled && m.show_binding_mode && m.display_style == WorkspaceDisplayStyle::Text
    });
    let appearance = Section::new(&ui, "Appearance")
        .row(style)
        .row(fullscreen)
        .row(text_indicator_style)
        .row(binding_mode_style);
    let message = Rc::new(ValidationMessage::new(&ui));
    let error = Rc::downgrade(&message);
    let weak_model = f.model.clone();
    let path = Rc::new(PathField::new(&ui).directories().on_change(move |path| {
        Model::submit(
            &weak_model,
            Box::new(move |s| {
                s.settings.ui.menu_bar.layout_folder = path;
                Ok(())
            }),
            error.clone(),
        );
    }));
    f.sync_when(
        &path,
        |s| s.settings.ui.menu_bar.layout_folder.clone(),
        |path, value| path.set_value(value),
    );
    let row = f.row("Layout folder", path, message);
    let row = f
        .schema_metadata(row, MenuBarSettings::field("layout_folder").unwrap(), |s| {
            &s.settings.ui.menu_bar
        })
        .wide();
    f.finish(
        SettingsPage::new(&ui, "")
            .section(preview)
            .section(visibility)
            .section(workspaces)
            .section(appearance)
            .section(symbols)
            .section(Section::new(&ui, "Custom images").row(row).footer(Caption::new(
                &ui,
                "Used in the menu that opens when you click the indicator. Does not change the menu bar preview.",
            ))),
    )
}

pub(super) const OVERVIEW_SHORTCUTS: [(OverviewCommand, &str); 5] = [
    (OverviewCommand::ZoomIn, "Zoom In"),
    (OverviewCommand::ZoomOut, "Zoom Out"),
    (OverviewCommand::ActualSize, "Actual Size"),
    (OverviewCommand::FitWorkspace, "Fit Current Workspace"),
    (OverviewCommand::FitAllWorkspaces, "Fit All Workspaces"),
];

pub(super) fn overview(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    f.tooltips = true;
    let visibility = f.fields(
        Section::new(&ui, "Workspaces"),
        &[
            "enabled",
            "show_empty_workspaces",
            "window_previews",
            "hide_toolbar",
            "window_layout",
        ],
        |s| &s.settings.ui.mission_control,
        |s| &mut s.settings.ui.mission_control,
    );
    let visibility = visibility.row(overview_initial_zoom(&mut f));
    let permission = Rc::new(Caption::new(&ui, ""));
    f.sync(&permission, |caption, _| {
        caption.set_text(screen_recording_status())
    });
    let status = Rc::downgrade(&permission);
    let check = Button::new(&ui, "Check Screen Recording Access…").on_click(move || {
        if !CGPreflightScreenCaptureAccess() && !CGRequestScreenCaptureAccess() {
            Application::open(
                "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
            );
        }
        if let Some(status) = status.upgrade() {
            status.set_text(screen_recording_status());
        }
    });
    let recording = Section::new(&ui, "Screen Recording")
        .content(VStack::new(&ui).spacing(8.0).push(permission).push(check));
    let transitions = f.fields(
        Section::new(&ui, "Transitions"),
        &["fade_enabled"],
        |s| &s.settings.ui.mission_control,
        |s| &mut s.settings.ui.mission_control,
    );
    let duration = f.field(
        "fade_duration_ms",
        |s| &s.settings.ui.mission_control,
        |s| &mut s.settings.ui.mission_control,
    );
    f.enabled(&duration, |s| {
        s.settings.ui.mission_control.enabled && s.settings.ui.mission_control.fade_enabled
    });
    let mut shortcuts = Section::new(&ui, "Keyboard Shortcuts").row(f.field(
        "prevent_wrapping",
        |s| &s.settings.ui.mission_control,
        |s| &mut s.settings.ui.mission_control,
    ));
    for (action, label) in OVERVIEW_SHORTCUTS {
        let controls = Rc::new(VStack::new(&ui).spacing(4.));
        let message = Rc::new(ValidationMessage::new(&ui));
        let model = Rc::downgrade(model);
        let error = Rc::downgrade(&message);
        let last = RefCell::new(None);
        f.sync(&controls, move |controls, source| {
            let settings = &source.settings.ui.mission_control;
            let mut bindings: Vec<_> = settings
                .keymap()
                .iter()
                .filter(|(_, command)| **command == action)
                .map(|(key, _)| (key.clone(), source.hotkey(key)))
                .collect();
            // Show the familiar Command shortcut first when legacy aliases are present.
            bindings.sort_by_key(|(_, key)| {
                key.as_ref()
                    .is_none_or(|key| key.modifiers != crate::sys::hotkey::Modifiers::META)
            });
            let current = (settings.enabled, bindings);
            if last.borrow().as_ref() == Some(&current) {
                return;
            }
            let mut rows = Vec::new();
            let mut line = HStack::new(&ui).spacing(5.).spacer(&ui);
            for (i, (key, hotkey)) in current.1.iter().enumerate() {
                if i != 0 && i % 4 == 0 {
                    rows.push(Rc::new(line));
                    line = HStack::new(&ui).spacing(5.).spacer(&ui);
                }
                let recorder = overview_recorder(
                    &ui,
                    action,
                    label,
                    Some((key, hotkey.as_ref())),
                    &model,
                    &error,
                    None,
                );
                line.add(recorder.flat_field(&ui));
            }
            if current.1.is_empty() {
                let add = overview_recorder(&ui, action, label, None, &model, &error, None);
                rows.push(Rc::new(line.push(add.flat_field(&ui))));
            } else {
                let pending = Rc::new(HStack::new(&ui).spacer(&ui));
                let add = overview_recorder(
                    &ui,
                    action,
                    label,
                    None,
                    &model,
                    &error,
                    Some(WeakView::new(&pending)),
                );
                pending.add(add.flat_field(&ui));
                pending.set_hidden(true);
                let reveal = pending.clone();
                let plus = Button::new(&ui, "").symbol("plus.circle.fill").borderless().on_click(
                    move || {
                        reveal.set_hidden(false);
                        add.begin_recording();
                    },
                );
                let name = format!("Add a shortcut for {label}");
                plus.accessibility_label(&name);
                plus.tooltip(&name);
                plus.width(20.);
                plus.ns_button().setContentTintColor(Some(&NSColor::secondaryLabelColor()));
                rows.push(Rc::new(line.push(plus)));
                rows.push(pending);
            }
            controls.set_children(rows);
            WeakView::new(controls).set_enabled(settings.enabled);
            last.replace(Some(current));
        });
        shortcuts = shortcuts.row(f.row(label, controls, message));
    }
    let gestures = super::gestures::link_section(&mut f, Some(super::gestures::Target::Overview));
    f.finish(
        SettingsPage::new(&ui, "")
            .section(visibility)
            .section(recording)
            .section(transitions.row(duration))
            .section(gestures)
            .section(shortcuts)
            .section(Caption::new(&ui, "Enabling Overview requires restarting Rift.")),
    )
}

/// A fixed zoom factor, or a fit computed each time Overview opens.
fn overview_initial_zoom(f: &mut FormBuilder) -> SettingsRow {
    use OverviewInitialZoom::*;
    let ui = f.ui;
    let field = MissionControlSettings::field("initial_zoom").unwrap();
    let get = |s: &ConfigSource| s.settings.ui.mission_control.initial_zoom;
    let (slider, input, message) = f.numeric_controls(
        field.title,
        100.0,
        false,
        |_| Some((OVERVIEW_MIN_ZOOM * 100.0, OVERVIEW_MAX_ZOOM * 100.0)),
        move |s| match get(s) {
            Zoom(zoom) => zoom,
            _ => DEFAULT_OVERVIEW_ZOOM,
        },
        |s, zoom| s.settings.ui.mission_control.initial_zoom = Zoom(zoom),
    );
    let slider = slider.unwrap();
    slider.set_step(5.0);
    slider.width(90.0);
    let change = f.assign(
        get,
        |s, value| s.settings.ui.mission_control.initial_zoom = value,
        Rc::downgrade(&message),
    );
    // Switching back from a fit restores the last fixed zoom.
    let fixed = Rc::new(Cell::new(OverviewInitialZoom::default()));
    let last = fixed.clone();
    let popup = Rc::new(ChoicePopup::new(
        &ui,
        [
            ("Fixed zoom", None),
            ("Fit current workspace", Some(FitWorkspace)),
            ("Fit all workspaces", Some(FitAllWorkspaces)),
        ],
        move |fit| change(fit.unwrap_or(last.get())),
    ));
    popup.accessibility_label(field.title);
    popup.set_badge(&None, Some("Default"));
    let value = input.unit_field(&ui, "%");
    // The bezel hosts the field’s view; keep its Rust owner with the row.
    let zoom = Rc::new(HStack::new(&ui).spacing(8.0).push(slider).push(value).keep(input));
    let control = HStack::new(&ui).spacing(8.0).push(zoom.clone()).push(popup.clone());
    f.sync_when(&popup, get, move |popup, value| {
        let fit = (!matches!(value, Zoom(_))).then_some(*value);
        if fit.is_none() {
            fixed.set(*value);
        }
        popup.select_or_first(&fit);
        zoom.set_hidden(fit.is_some());
    });
    let row = f.row(field.title, control, message);
    f.schema_metadata(row, field, |s| &s.settings.ui.mission_control)
}

fn overview_recorder(
    ui: &Ui,
    action: OverviewCommand,
    label: &str,
    binding: Option<(&String, Option<&Hotkey>)>,
    model: &Weak<Model>,
    error: &Weak<ValidationMessage>,
    pending: Option<WeakView>,
) -> Rc<KeyRecorder> {
    use super::commands::{recorded_key, recording_guard, shortcut};
    let old = binding.map(|(key, _)| key.clone());
    let original = binding.and_then(|(_, hotkey)| hotkey.map(shortcut));
    let recorder = Rc::new_cyclic(|weak: &Weak<KeyRecorder>| {
        let (weak, model, error) = (weak.clone(), model.clone(), error.clone());
        let (old, original) = (old.clone(), original.clone());
        let (submit, message) = (model.clone(), error.clone());
        let mut capture = recording_guard(model.clone(), error.clone());
        let target = old.clone();
        let validation = error.clone();
        KeyRecorder::new(ui)
            .placeholder("Add Shortcut")
            .capture(move |recording| {
                let result = capture(recording);
                if !recording {
                    report(&validation, &Ok(()));
                }
                if (!recording || result.is_err())
                    && let Some(view) = pending.as_ref().and_then(WeakView::load)
                {
                    view.setHidden(true);
                }
                result
            })
            .conflict(move |value| {
                let result = recorded_key(value)
                    .ok_or_else(|| "This key cannot be assigned as a shortcut".to_owned())
                    .and_then(|key| {
                        model
                            .upgrade()
                            .ok_or_else(|| "Settings has closed".to_owned())?
                            .source
                            .borrow()
                            .validate_overview_shortcut(action, target.as_deref(), Some(&key))
                    });
                report(&error, &result);
                result.err()
            })
            .on_change(move |value| {
                if let Some(recorder) = weak.upgrade() {
                    recorder.set_value(original.clone());
                    if let (None, Some(key)) = (&original, &old) {
                        recorder.set_title(key);
                    }
                }
                if old.is_some() || value.is_some() {
                    let old = old.clone();
                    let new = value.as_ref().and_then(recorded_key);
                    Model::submit(
                        &submit,
                        Box::new(move |source| {
                            source.edit_overview_shortcut(action, old.as_deref(), new)
                        }),
                        message.clone(),
                    );
                }
            })
    });
    recorder.control_size(NSControlSize::Small);
    recorder.accessibility_label(&format!(
        "{} {label} shortcut",
        if old.is_some() { "Change" } else { "Add" }
    ));
    recorder.set_value(original.clone());
    if let (None, Some(key)) = (&original, &old) {
        recorder.set_title(key);
    }
    recorder
}

fn screen_recording_status() -> &'static str {
    if CGPreflightScreenCaptureAccess() {
        "Screen Recording access is granted. Window previews are available."
    } else {
        "Window previews require Screen Recording access. Allow Rift in System Settings > Privacy & Security > Screen Recording, then reopen Overview. macOS may require restarting Rift."
    }
}

pub(super) fn stack_tabs(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    f.tooltips = true;
    let preview = Rc::new(StackPreview::new(&ui));
    preview.height(280.0);
    preview.accessibility_label("Stack Tabs preview. Select an example window using its tab.");
    f.sync_when(
        &preview,
        |s| s.settings.ui.stack_line.clone(),
        |view, settings| view.update(settings),
    );
    let caption = Rc::new(Caption::new(&ui, ""));
    f.sync_when(
        &caption,
        |s| s.settings.ui.stack_line.enabled,
        |caption, enabled| {
            caption.set_text(if *enabled {
                "Example macOS apps. Select or close a tab."
            } else {
                "Tabs are hidden. Example windows remain stacked."
            });
        },
    );
    let interaction = f.fields(
        Section::new(&ui, "Behavior"),
        &["enabled", "hover"],
        |s| &s.settings.ui.stack_line,
        |s| &mut s.settings.ui.stack_line,
    );
    let reset_preview = Rc::downgrade(&preview);
    let reset = Button::new(&ui, "Reset preview").borderless().on_click(move || {
        if let Some(preview) = reset_preview.upgrade() {
            preview.reset();
        }
    });
    reset.ns_button().setControlSize(NSControlSize::Small);
    reset.ns_button().setFont(Some(&Font::caption()));
    let footer = HStack::new(&ui).spacing(12.0).push(caption).push(Spacer::new(&ui)).push(reset);
    let weak_preview = Rc::downgrade(&preview);
    f.live_preview = Some(Rc::new(move |source| {
        if let Some(preview) = weak_preview.upgrade() {
            preview.update(&source.settings.ui.stack_line);
        }
    }));
    let mut placement = f.fields(
        Section::new(&ui, "Placement & size"),
        &["horiz_placement", "vert_placement"],
        |s| &s.settings.ui.stack_line,
        |s| &mut s.settings.ui.stack_line,
    );
    for (key, title, min, max, get, set) in [
        (
            "thickness",
            "Thickness",
            20.0,
            64.0,
            (|s: &ConfigSource| s.settings.ui.stack_line.thickness) as fn(&ConfigSource) -> f64,
            (|s: &mut ConfigSource, v| s.settings.ui.stack_line.thickness = v)
                as fn(&mut ConfigSource, f64),
        ),
        (
            "spacing",
            "Spacing",
            0.0,
            100.0,
            (|s: &ConfigSource| s.settings.ui.stack_line.spacing) as fn(&ConfigSource) -> f64,
            (|s: &mut ConfigSource, v| s.settings.ui.stack_line.spacing = v)
                as fn(&mut ConfigSource, f64),
        ),
    ] {
        let (slider, input, message) =
            f.numeric_controls(title, 1.0, false, move |_| Some((min, max)), get, set);
        let slider = slider.unwrap();
        if key == "thickness" {
            slider.set_step(4.0);
        }
        let row = f.row(title, NumberSlider::with_unit(&ui, slider, input, "pt"), message);
        placement = placement.row(f.schema_metadata(
            row,
            StackLineSettings::field(key).unwrap(),
            |s| &s.settings.ui.stack_line,
        ));
    }
    let stage = GroupBox::stage_with_insets(&ui, preview, uniform_insets(0.0));
    f.finish(
        SettingsPage::new(&ui, "")
            .section(Section::form(&ui, "").content(stage).footer(footer))
            .section(interaction)
            .section(placement),
    )
}
