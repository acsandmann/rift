use cgs::ui::app::Application;
use cgs::ui::controls::{
    Button, ChipEdit, LayoutPreview, NumberField, Popup, PreviewAnimation, PreviewWindow,
    ValueChips,
};
use cgs::ui::input::{KeyRecorder, ModifierRecorder, Modifiers};
use cgs::ui::layout::{Disclosure, HStack, Spacer, VStack};
use cgs::ui::settings::{Section, SettingsPage, SettingsRow, ValidationMessage};
use cgs::ui::tabs::TabSelector;
use cgs::ui::text::{Caption, Label, SubsectionTitle};
use cgs::ui::view::{Metrics, NativeControl, NativeView, WeakView};
use cgs::ui::window::Alert;
use cgs::ui::{CGPoint, CGRect, CGSize, Insets, Ui};

use super::*;
use crate::common::config::*;
use crate::layout_engine::Orientation;
use crate::sys::updates::UPDATES;

/// Popup choices for every layout mode.
pub(super) fn layouts() -> &'static [(&'static str, LayoutMode)] {
    static LAYOUTS: std::sync::LazyLock<Vec<(&'static str, LayoutMode)>> =
        std::sync::LazyLock::new(|| {
            LayoutMode::CONFIG_CHOICES
                .iter()
                .enumerate()
                .map(|(index, choice)| (choice.0, LayoutMode::from_config_choice(index).unwrap()))
                .collect()
        });
    &LAYOUTS
}

pub(super) fn layout_title(mode: LayoutMode) -> &'static str {
    LayoutMode::CONFIG_CHOICES[mode.config_choice_index()].0
}

fn insertion() -> Vec<(&'static str, WindowInsertionPoint)> {
    vec![
        ("Next to selection", WindowInsertionPoint::NextToSelection),
        ("End of layout", WindowInsertionPoint::EndOfTree),
    ]
}
fn arrangement() -> Vec<(&'static str, Orientation)> {
    vec![
        ("Horizontal", Orientation::Horizontal),
        ("Vertical", Orientation::Vertical),
    ]
}

pub(super) fn build(ui: Ui, model: &Rc<Model>, id: Category) -> Page {
    match id {
        Category::General => general(ui, model),
        Category::Workspaces => super::editors::workspaces(ui, model),
        Category::Rules => super::editors::rules(ui, model),
        Category::Keyboard => super::commands::keyboard(ui, model),
        Category::Mouse => input(ui, model),
        Category::MenuBar => super::interface::menu_bar(ui, model),
        Category::Overview => super::interface::overview(ui, model),
        Category::StackTabs => super::interface::stack_tabs(ui, model),
        Category::Animations => super::animations::page(ui, model),
        Category::About => super::about::page(ui, model),
        Category::Advanced => advanced(ui, model),
        Category::Layouts => unreachable!("Layouts owns its inline inspector"),
    }
}

fn general(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    let section = f.schema_section("Startup", "general", |s| &s.settings, |s| &mut s.settings);
    let updates = update_settings(&mut f, model);
    f.finish(SettingsPage::new(&ui, "").section(section).section(updates))
}

/// Each step needs the one before it. Unavailable automation can still be turned off, but
/// not on.
fn update_settings(f: &mut FormBuilder, model: &Rc<Model>) -> Section {
    let homebrew = UPDATES.homebrew().is_some();
    let service = crate::sys::service::SERVICE.is_current();

    let download = f.field("auto_download_updates", |s| &s.settings, |s| &mut s.settings);
    let download = if homebrew {
        download.description("Rift’s menu bar icon shows when an update is ready.")
    } else {
        download.warning("Requires Rift to be installed with Homebrew.")
    };
    f.enabled(&download, move |s| homebrew || s.settings.auto_download_updates);

    let install = f
        .field("auto_install_updates", |s| &s.settings, |s| &mut s.settings)
        .description("The new version is used the next time Rift starts.");
    f.enabled(&install, move |s| {
        homebrew && s.settings.auto_download_updates || s.settings.auto_install_updates
    });

    let message = Rc::new(ValidationMessage::new(&f.ui));
    let change = f.assign(
        |s| s.settings.auto_restart_after_updates,
        |s, value| s.settings.auto_restart_after_updates = value,
        Rc::downgrade(&message),
    );
    let input = Switch::new(&f.ui);
    let (ui, view, model) = (f.ui, WeakView::new(&input), Rc::downgrade(model));
    let input = Rc::new(input.on_change(move |on| {
        change(on);
        if on && let Some(window) = view.load().and_then(|view| view.window()) {
            recommend_persistence(&ui, &window, &model);
        }
    }));
    f.sync_when(
        &input,
        |s| s.settings.auto_restart_after_updates,
        |input, value| input.set_value(*value),
    );
    let field = crate::common::config::Settings::field("auto_restart_after_updates").unwrap();
    let restart = f.row(field.title, input, message);
    let restart = f.schema_metadata(restart, field, |s| &s.settings);
    let restart = if service {
        restart.description("Waits until your Mac has been idle for five minutes.")
    } else {
        restart.warning("Requires Rift to be started with “rift service start”.")
    };
    f.enabled(&restart, move |s| {
        let s = &s.settings;
        homebrew && service && s.auto_download_updates && s.auto_install_updates
            || s.auto_restart_after_updates
    });
    Section::new(&ui, "Updates").row(download).row(install).row(restart)
}

/// Unattended restarts lose the arrangement unless Rift saves it.
fn recommend_persistence(ui: &Ui, window: &objc2_app_kit::NSWindow, model: &Weak<Model>) {
    if model
        .upgrade()
        .is_none_or(|model| model.source.borrow().settings.persist_state_between_restarts)
    {
        return;
    }
    let model = model.clone();
    Alert::new(
        ui,
        "Keep your layout when Rift restarts?",
        "Rift will restart on its own after updates. Turn on “Persist state between restarts” so your windows return to the same layout.",
    )
    .button("Turn On")
    .button("Not Now")
    .show_sheet(window, move |response| {
        if response == objc2_app_kit::NSAlertFirstButtonReturn {
            Model::submit(
                &model,
                Box::new(|source| {
                    source.settings.persist_state_between_restarts = true;
                    Ok(())
                }),
                Weak::new(),
            );
        }
    });
}

/// The shared new-window position each layout follows unless it overrides it.
pub(super) fn window_position(f: &mut FormBuilder) -> SettingsRow {
    f.inherited_popup(
        "New window position",
        insertion(),
        |s| s.settings.layout.base.window_insertion_point,
        |_| WindowInsertionPoint::default(),
        |s, v| s.settings.layout.base.window_insertion_point = v,
    )
    .tooltip("Where layouts insert new windows, unless a layout chooses its own.")
}

/// A screen-shaped spacing preview, 16:10 like a Mac display.
pub(super) const PREVIEW: CGSize = CGSize::new(192.0, 120.0);

/// Spacing on a representative desktop, shared or as `display` sees it, following
/// slider drags live.
pub(super) fn gap_preview(
    ui: Ui,
    f: &mut FormBuilder,
    display: Option<String>,
    size: CGSize,
) -> impl NativeView {
    let preview = Rc::new(LayoutPreview::new(&ui, size));
    let illustration = preview.clone();
    let update: Rc<dyn Fn(&ConfigSource)> = Rc::new(move |s| {
        let size = illustration.canvas_size();
        let gaps = s.settings.layout.gaps.effective_for_display(display.as_deref());
        // Compress gaps so small ones stay visible and large ones still leave room for windows.
        let scaled = |v: f64| v.clamp(0.0, 200.0).sqrt() * size.width / 140.0;
        let left = scaled(gaps.outer.left);
        let top = scaled(gaps.outer.top);
        let width = (size.width - left - scaled(gaps.outer.right)).max(24.0);
        let height = (size.height - top - scaled(gaps.outer.bottom)).max(24.0);
        let horizontal = scaled(gaps.inner.horizontal);
        let vertical = scaled(gaps.inner.vertical);
        let half = ((width - horizontal) / 2.0).max(8.0);
        let right = left + half + horizontal;
        let half_height = ((height - vertical) / 2.0).max(8.0);
        let window = |id, x, y, height| {
            PreviewWindow::new(id, CGRect::new(CGPoint::new(x, y), CGSize::new(half, height)))
        };
        illustration.set_windows(
            &[
                window(0, left, top, height),
                window(1, right, top, half_height),
                window(2, right, top + half_height + vertical, half_height),
            ],
            PreviewAnimation::default(),
        );
    });
    f.live_preview = Some(update.clone());
    f.sync.push(Box::new(move |source| update(source)));
    preview.accessibility_label("Preview of screen edges and spacing between windows");
    preview
}

/// Screen edges, in the order spacing editors list them.
pub(super) const EDGES: [&str; 4] = ["Top", "Right", "Bottom", "Left"];
/// Directions between windows.
pub(super) const AXES: [&str; 2] = ["Horizontal", "Vertical"];

/// An outer edge (`EDGES`) or inner axis (`AXES`) of the effective spacing.
/// `None` reads the first and writes every one.
pub(super) fn spacing_gap(
    source: &ConfigSource,
    display: Option<&str>,
    outer: bool,
    axis: Option<usize>,
) -> f64 {
    let gaps = source.settings.layout.gaps.effective_for_display(display);
    let axis = axis.unwrap_or(0);
    if outer {
        [
            gaps.outer.top,
            gaps.outer.right,
            gaps.outer.bottom,
            gaps.outer.left,
        ][axis]
    } else {
        [gaps.inner.horizontal, gaps.inner.vertical][axis]
    }
}

/// Writes global spacing, or a display override seeded from the effective values.
pub(super) fn set_spacing_gap(
    source: &mut ConfigSource,
    display: Option<&str>,
    outer: bool,
    axis: Option<usize>,
    value: f64,
) {
    let gaps = &mut source.settings.layout.gaps;
    let mut effective = gaps.effective_for_display(display);
    let slots: &mut [&mut f64] = if outer {
        let o = &mut effective.outer;
        &mut [&mut o.top, &mut o.right, &mut o.bottom, &mut o.left]
    } else {
        let i = &mut effective.inner;
        &mut [&mut i.horizontal, &mut i.vertical]
    };
    for (index, slot) in slots.iter_mut().enumerate() {
        if axis.is_none_or(|axis| axis == index) {
            **slot = value;
        }
    }
    match (display, outer) {
        (Some(display), true) => {
            gaps.per_display.entry(display.to_owned()).or_default().outer = Some(effective.outer)
        }
        (Some(display), false) => {
            gaps.per_display.entry(display.to_owned()).or_default().inner = Some(effective.inner)
        }
        (None, true) => gaps.outer = effective.outer,
        (None, false) => gaps.inner = effective.inner,
    }
}

/// Shared spacing. Simple sets every edge, and both directions between windows, with
/// one slider each; Custom sets each value. Switching only changes the controls, so
/// custom values stay until a simple slider is moved.
pub(super) fn layout_spacing(ui: Ui, model: &Rc<Model>) -> Page {
    let source = model.source.borrow();
    let gaps = source.settings.layout.gaps.effective_for_display(None);
    let custom = gaps.outer.top != gaps.outer.bottom
        || gaps.outer.top != gaps.outer.left
        || gaps.outer.top != gaps.outer.right
        || gaps.inner.horizontal != gaps.inner.vertical;
    drop(source);
    let mut f = FormBuilder::new(ui, model);
    // Built first, so the sliders preview their drags in it.
    let preview = gap_preview(ui, &mut f, None, PREVIEW);
    let alignment = cgs::ui::settings::FormAlignment::new(180.0);
    let mut simple = Section::form(&ui, "").aligned(&alignment);
    let mut detailed = Section::form(&ui, "").aligned(&alignment);
    for (outer, title, names) in [
        (true, "Screen edges", &EDGES[..]),
        (false, "Between windows", &AXES[..]),
    ] {
        let (slider, input, message) = f.numeric_controls(
            title,
            1.0,
            true,
            |_| Some((0.0, 100.0)),
            move |source| spacing_gap(source, None, outer, None),
            move |source, value| set_spacing_gap(source, None, outer, None, value),
        );
        let value = input.unit_field(&ui, "pt");
        input.min_width(Metrics::VALUE_FIELD_WIDTH);
        // The bezel hosts the field’s view; keep its Rust owner with the row.
        let slider = slider.unwrap();
        let control = HStack::new(&ui).spacing(8.0).push(slider.clone()).push(value).keep(input);
        simple = simple.row(f.row(title, control, message).stretch_slider(slider.ns_slider()));
        let mut messages = Vec::new();
        let fields = names
            .iter()
            .enumerate()
            .map(|(axis, name)| {
                let (_, input, message) = f.numeric_controls(
                    &format!("{title}, {name}"),
                    1.0,
                    true,
                    |_| None,
                    move |source| spacing_gap(source, None, outer, Some(axis)),
                    move |source, value| set_spacing_gap(source, None, outer, Some(axis), value),
                );
                messages.push(message);
                (*name, input)
            })
            .collect::<Vec<_>>();
        let first = objc2::Message::retain(fields[0].1.ns_text_field());
        let control = messages.into_iter().fold(
            VStack::new(&ui)
                .spacing(2.0)
                .push(cgs::ui::controls::number_field_group(&ui, "pt", fields)),
            |stack, message| stack.push(message),
        );
        detailed = detailed.row(SettingsRow::new(&ui, title, control).label_baseline(&first));
    }
    let (simple, detailed) = (Rc::new(simple), Rc::new(detailed));
    simple.set_hidden(custom);
    detailed.set_hidden(!custom);
    let (weak_simple, weak_detailed) = (Rc::downgrade(&simple), Rc::downgrade(&detailed));
    let mode = TabSelector::new(&ui, &["Simple", "Custom"]).on_change(move |index| {
        if let (Some(simple), Some(detailed)) = (weak_simple.upgrade(), weak_detailed.upgrade()) {
            simple.set_hidden(index != 0);
            detailed.set_hidden(index == 0);
        }
    });
    mode.set_selected(usize::from(custom));
    mode.accessibility_label("Spacing controls");
    let page = VStack::new(&ui)
        .spacing(12.0)
        .push(stage(&ui, preview, Some(Box::new(mode))))
        .push(simple)
        .push(detailed);
    alignment.apply();
    f.finish(page)
}

pub(super) fn centered(ui: &Ui, view: impl NativeView) -> HStack {
    let (leading, trailing) = (Spacer::new(ui), Spacer::new(ui));
    let equal = leading.ns_view().widthAnchor();
    let other = trailing.ns_view().widthAnchor();
    let row = HStack::new(ui).push(leading).push(view).push(trailing);
    // Equal margins once both share the row.
    equal.constraintEqualToAnchor(&other).setActive(true);
    row
}

/// A spacing preview centered above its editor, like a display arrangement, with an
/// optional control beneath it.
pub(super) fn stage(
    ui: &Ui,
    preview: impl NativeView,
    below: Option<Box<dyn NativeView>>,
) -> VStack {
    let stage = VStack::new(ui).spacing(10.0).insets(Insets {
        top: 4.0,
        left: 0.0,
        bottom: 4.0,
        right: 0.0,
    });
    let stage = stage.push(centered(ui, preview));
    match below {
        Some(view) => stage.push(centered(ui, view)),
        None => stage,
    }
}

/// A ratio as a percentage, without float noise such as `56.99999999999999`.
pub(super) fn percentage_text(ratio: f64) -> String {
    format!("{:.2}", ratio * 100.0)
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

type Following = (&'static str, &'static str, fn(&str) -> String);
const SHARED_POSITION: Following = ("Use shared setting", "Shared", |value| {
    format!("Shared setting: {value}")
});
const AUTOMATIC: Following = ("Automatic", "Automatic", |value| {
    format!("{value}, to suit the master side")
});

pub(super) fn layout_options(ui: Ui, model: &Rc<Model>, mode: LayoutMode) -> Page {
    let mut f = FormBuilder::new(ui, model);
    f.tooltips = true;
    let alignment = cgs::ui::settings::FormAlignment::new(180.0);
    let subsection = |title: &str| {
        let title = SubsectionTitle::new(&ui, title);
        title
            .ns_text_field()
            .setFont(Some(&objc2_app_kit::NSFont::systemFontOfSize_weight(
                objc2_app_kit::NSFont::smallSystemFontSize(),
                unsafe { objc2_app_kit::NSFontWeightMedium },
            )));
        Section::form(&ui, "").aligned(&alignment).content(title)
    };
    let options = || match mode {
        LayoutMode::MasterStack => subsection("Master area"),
        LayoutMode::Scrolling => subsection("Column sizing"),
        _ => Section::form(&ui, "").aligned(&alignment),
    };
    // A layout either follows the shared position or overrides it.
    macro_rules! insertion_point {
        ($layout:ident) => {
            f.following_popup(
                "New window position",
                SHARED_POSITION,
                insertion(),
                |s| s.settings.layout.$layout.base.window_insertion_point,
                |s| s.settings.layout.base.window_insertion_point.unwrap_or_default(),
                |s, v| s.settings.layout.$layout.base.window_insertion_point = v,
            )
            .tooltip("Where this layout inserts new windows. Use shared setting follows New window position in Shared settings.")
        };
    }
    let mut page = VStack::new(&ui).spacing(12.0);
    let section = match mode {
        LayoutMode::Traditional => f
            .fields(
                options(),
                &["equalize_nodes"],
                |s| &s.settings.layout.traditional,
                |s| &mut s.settings.layout.traditional,
            )
            .row(insertion_point!(traditional)),
        LayoutMode::Bsp => f
            .fields(
                options(),
                &["split_by_aspect_ratio"],
                |s| &s.settings.layout.bsp,
                |s| &mut s.settings.layout.bsp,
            )
            .row(insertion_point!(bsp))
            .row(aspect_ratio(&mut f)),
        LayoutMode::Stack => f
            .fields(
                options(),
                &[
                    "stack_offset",
                    "default_orientation",
                    "prevent_focus_escape",
                ],
                |s| &s.settings.layout.stack,
                |s| &mut s.settings.layout.stack,
            )
            .row(insertion_point!(stack)),
        LayoutMode::MasterStack => {
            let master = options().row(
                f.percentage(
                    "Master width",
                    |_| (5.0, 95.0),
                    |s| s.settings.layout.master_stack.master_ratio,
                    |s, v| s.settings.layout.master_stack.master_ratio = v,
                )
                .suffix("%"),
            );
            page = page.push(f.fields(
                master,
                &["master_count", "master_side"],
                |s| &s.settings.layout.master_stack,
                |s| &mut s.settings.layout.master_stack,
            ));
            let natural = |s: &ConfigSource| match s.settings.layout.master_stack.master_side {
                MasterStackSide::Left | MasterStackSide::Right => Orientation::Vertical,
                MasterStackSide::Top | MasterStackSide::Bottom => Orientation::Horizontal,
            };
            f.fields(
                subsection("Arrangement"),
                &["new_window_placement"],
                |s| &s.settings.layout.master_stack,
                |s| &mut s.settings.layout.master_stack,
            )
            .row(f.following_popup(
                "Master arrangement",
                AUTOMATIC,
                arrangement(),
                |s| s.settings.layout.master_stack.master_arrangement,
                natural,
                |s, v| s.settings.layout.master_stack.master_arrangement = v,
            ))
            .row(f.following_popup(
                "Stack arrangement",
                AUTOMATIC,
                arrangement(),
                |s| s.settings.layout.master_stack.stack_arrangement,
                natural,
                |s, v| s.settings.layout.master_stack.stack_arrangement = v,
            ))
            .row(insertion_point!(master_stack))
        }
        LayoutMode::Scrolling => {
            let sizing = options()
                .row(
                    f.percentage(
                        "Default column width",
                        |s| {
                            let scrolling = &s.settings.layout.scrolling;
                            (
                                scrolling.min_column_width_ratio * 100.0,
                                scrolling.max_column_width_ratio * 100.0,
                            )
                        },
                        |s| s.settings.layout.scrolling.column_width_ratio,
                        |s, v| s.settings.layout.scrolling.column_width_ratio = v,
                    )
                    .suffix("%"),
                )
                .row(width_presets(&mut f));
            page = page.push(f.fields(
                sizing,
                &[
                    "preserve_window_sizes",
                    "min_column_width_ratio",
                    "max_column_width_ratio",
                ],
                |s| &s.settings.layout.scrolling,
                |s| &mut s.settings.layout.scrolling,
            ));
            let navigation = f
                .fields(
                    subsection("Navigation"),
                    &["alignment", "focus_navigation_style"],
                    |s| &s.settings.layout.scrolling,
                    |s| &mut s.settings.layout.scrolling,
                )
                // Unset means animated, so only turning it off is written.
                .row(
                    f.switch(
                        "Animate navigation",
                        |s| s.settings.layout.scrolling.animate.unwrap_or(true),
                        |s, v| s.settings.layout.scrolling.animate = (!v).then_some(false),
                    )
                    .description("Recommended")
                    .tooltip("Recommended. Motion shows where columns move as the strip scrolls."),
                );
            page = page.push(navigation);
            subsection("Window placement").row(insertion_point!(scrolling))
        }
        LayoutMode::Floating => return f.finish(page),
    };
    let page = page.push(section);
    alignment.apply();
    f.finish(page)
}

/// BSP’s single-window shape: Automatic fills the space; Custom keeps a width-to-height
/// ratio, entered in its own field rather than mixed with a keyword.
fn aspect_ratio(f: &mut FormBuilder) -> SettingsRow {
    const SIXTEEN_NINE: f64 = 16.0 / 9.0;
    let ui = f.ui;
    let message = Rc::new(ValidationMessage::new(&ui));
    let ratio = |s: &ConfigSource| s.settings.layout.bsp.single_window_aspect_ratio;
    let change = f.assign(
        ratio,
        |s, v| s.settings.layout.bsp.single_window_aspect_ratio = v,
        Rc::downgrade(&message),
    );
    let field = Rc::new(NumberField::new(&ui).range(0.1, 10.0).on_change({
        let change = change.clone();
        move |value| change(Some(value))
    }));
    field.accessibility_label("Width-to-height ratio");
    let model = f.model.clone();
    let mode = Rc::new(Popup::new(&ui).sections([["Automatic"], ["Custom"]]).on_change(
        move |index| {
            let custom = model.upgrade().and_then(|model| ratio(&model.source.borrow()));
            change(if index == 0 {
                None
            } else {
                custom.or(Some(SIXTEEN_NINE))
            });
        },
    ));
    mode.accessibility_label("Single window aspect ratio");
    mode.set_item_badge(0, Some("Default"));
    let value = field.unit_field(&ui, ": 1");
    field.min_width(Metrics::VALUE_FIELD_WIDTH);
    let custom = Rc::new(
        HStack::new(&ui)
            .spacing(8.0)
            .push(value)
            .push(Caption::single_line(&ui, "1.78 is 16:9")),
    );
    let weak = Rc::downgrade(&custom);
    f.sync_when(&mode, ratio, move |mode, ratio| {
        mode.set_selected(usize::from(ratio.is_some()));
        if let Some(custom) = weak.upgrade() {
            custom.set_hidden(ratio.is_none());
        }
    });
    f.sync_when(&field, ratio, |field, ratio| {
        field.set_value(ratio.unwrap_or(SIXTEEN_NINE))
    });
    let control = HStack::new(&ui).spacing(10.0).push(mode).push(custom).keep(field);
    f.row("Single window aspect ratio", control, message).tooltip(
        "Automatic fills the available space with a single window. Custom keeps it at a fixed width-to-height shape.",
    )
}

/// Scrolling’s width presets as chips, in percent of the screen width.
fn width_presets(f: &mut FormBuilder) -> SettingsRow {
    let message = Rc::new(ValidationMessage::new(&f.ui));
    // A chip collection contains distinct controls and structural operations;
    // keep each submission as an ordered transaction rather than coalescing it.
    let model = f.model.clone();
    let error = Rc::downgrade(&message);
    let chips = Rc::new(
        ValueChips::new(&f.ui, "Width preset", "%", 5.0, 100.0)
            .compact()
            .format(|percent| percentage_text(percent / 100.0))
            .on_edit(move |edit| {
                let snapshot = model.upgrade().map(|model| {
                    model.source.borrow().settings.layout.scrolling.preset_column_widths.clone()
                });
                let Some(snapshot) = snapshot else { return };
                Model::submit(
                    &model,
                    Box::new(move |source| {
                        let widths = &mut source.settings.layout.scrolling.preset_column_widths;
                        if let ChipEdit::Add(percent) = edit {
                            widths.push(percent / 100.0);
                            return Ok(());
                        }
                        let resolve = |index: usize| -> Option<usize> {
                            let value = snapshot.get(index)?;
                            if widths.as_slice() == snapshot {
                                return Some(index);
                            }
                            // Duplicates have no stable record identity. If a snapshot
                            // has shifted, only an unambiguous value can identify a chip.
                            if snapshot.iter().filter(|item| *item == value).count() != 1 {
                                return None;
                            }
                            let mut candidates =
                                widths.iter().enumerate().filter(|(_, v)| *v == value);
                            let (found, _) = candidates.next()?;
                            candidates.next().is_none().then_some(found)
                        };
                        let conflict =
                            || "Width presets changed elsewhere. Try the edit again.".to_owned();
                        match edit {
                            ChipEdit::Change(index, percent) => {
                                let index = resolve(index).ok_or_else(conflict)?;
                                widths[index] = percent / 100.0;
                            }
                            ChipEdit::Remove(index) => {
                                let index = resolve(index).ok_or_else(conflict)?;
                                widths.remove(index);
                            }
                            ChipEdit::Move(from, to) if from != to => {
                                let (source, target) = (
                                    resolve(from).ok_or_else(conflict)?,
                                    resolve(to).ok_or_else(conflict)?,
                                );
                                let width = widths.remove(source);
                                let target =
                                    target - usize::from(source < target) + usize::from(from < to);
                                widths.insert(target, width);
                            }
                            ChipEdit::Move(..) => {}
                            ChipEdit::Add(_) => unreachable!(),
                        }
                        Ok(())
                    }),
                    error.clone(),
                );
            }),
    );
    f.sync_when(
        &chips,
        |s| s.settings.layout.scrolling.preset_column_widths.clone(),
        |chips, widths| {
            chips.set_values(&widths.iter().map(|width| width * 100.0).collect::<Vec<_>>());
        },
    );
    f.row("Width presets", chips, message).tooltip(
        "Column widths the preset column width command cycles through, as percentages of the screen width. Drag widths to reorder them; click to adjust, or hover to remove.",
    )
}

fn input(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    let mut page = SettingsPage::new(&ui, "");
    let section = f.schema_section("Focus", "pointer", |s| &s.settings, |s| &mut s.settings);
    page = page.section(section);
    let section = f.schema_section(
        "Workspace swipes",
        "main",
        |s| &s.settings.gestures,
        |s| &mut s.settings.gestures,
    );
    let tuning = f.schema_section(
        "",
        "advanced",
        |s| &s.settings.gestures,
        |s| &mut s.settings.gestures,
    );
    page = page.section(section.content(Disclosure::new(&ui, "Advanced swipe settings", tuning)));
    let mut section = Section::new(&ui, "Scrolling layout gestures")
        .description("These gestures navigate the Scrolling layout strip.");
    let mut tuning = Section::new(&ui, "");
    for field in ScrollingGestureSettings::fields() {
        let row = f.schema_field(
            field,
            |s| &s.settings.layout.scrolling.gestures,
            |s| &mut s.settings.layout.scrolling.gestures,
        );
        if let Some(row) = row {
            if matches!(field.key, "vertical_tolerance" | "workspace_switch_threshold") {
                tuning = tuning.row(row);
            } else {
                section = section.row(row);
            }
        }
    }
    page =
        page.section(section.content(Disclosure::new(&ui, "Advanced scrolling settings", tuning)));

    let mut section = Section::new(&ui, "Drag & Drop");

    for field in DragDropSettings::fields() {
        let row = if field.key == "modifier" {
            let row = f.text(
                field.title,
                |s| s.settings.drag_drop.modifier.to_string(),
                |s, value| {
                    s.settings.drag_drop.modifier =
                        value.parse().map_err(|error: anyhow::Error| error.to_string())?;

                    Ok(())
                },
            );

            Some(f.schema_metadata(row, field, |s| &s.settings.drag_drop))
        } else {
            f.schema_field(field, |s| &s.settings.drag_drop, |s| &mut s.settings.drag_drop)
        };

        if let Some(row) = row {
            section = section.row(row);
        }
    }

    page = page.section(section);

    let section = Section::new(&ui, "Pointer movement").row(f.popup(
        "Horizontal pointer warp",
        vec![
            ("Disabled", None),
            ("Top to bottom", Some(HorizontalMouseWarp::TopToBottom)),
            ("Bottom to top", Some(HorizontalMouseWarp::BottomToTop)),
        ],
        |s| s.settings.horizontal_mouse_warp,
        |s, v| s.settings.horizontal_mouse_warp = v,
    ));
    page = page.section(section);
    page = page.section(Disclosure::new(
        &ui,
        "Advanced focus settings",
        focus_suspend(&mut f),
    ));
    f.finish(page)
}

fn advanced(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    let path = model.env.config_path.to_string_lossy().into_owned();
    let (open, reveal) = (path.clone(), path.clone());
    let message = Rc::new(ValidationMessage::new(&ui));
    let error = Rc::downgrade(&message);
    let env = Rc::downgrade(&model.env);
    let actions = HStack::new(&ui)
        .push(Button::new(&ui, "Open…").on_click(move || {
            Application::open(&open);
        }))
        .push(Button::new(&ui, "Reveal in Finder").on_click(move || Application::reveal(&reveal)))
        .push(Button::new(&ui, "Reload").on_click(move || {
            if let Some(env) = env.upgrade() {
                let error = error.clone();
                env.send(Action::Reload, Box::new(move |result| report(&error, &result)));
            }
        }));
    let location = Label::new(&ui, &path).wrapping().max_lines(1).selectable();
    location.tooltip(&path);
    let file = f
        .fields(
            Section::new(&ui, "Configuration file").content(location),
            &["hot_reload"],
            |s| &s.settings,
            |s| &mut s.settings,
        )
        .content(actions)
        .footer(message);
    let startup = super::editors::strings(
        &mut f,
        "Startup commands",
        |s| s.settings.run_on_start.clone(),
        |s, values| s.settings.run_on_start = values,
    );
    let switching = Section::new(&ui, "Workspace switching").row(f.field(
        "auto_switch_workspace_on_activation",
        |s| &s.settings,
        |s| &mut s.settings,
    ));
    let blacklist = super::editors::strings(
        &mut f,
        "Autofocus blacklist",
        |s| s.settings.auto_focus_blacklist.clone(),
        |s, values| s.settings.auto_focus_blacklist = values,
    );
    f.finish(
        SettingsPage::new(&ui, "")
            .section(file)
            .section(startup)
            .section(switching)
            .section(blacklist),
    )
}

fn focus_suspend(f: &mut FormBuilder) -> Section {
    use super::commands::{from_rift_modifiers, recorded_key, to_rift_modifiers};
    use crate::sys::hotkey::{Hotkey, HotkeySpec};
    let ui = f.ui;
    let message = Rc::new(ValidationMessage::new(&ui));
    let submit = {
        let model = f.model.clone();
        let error = Rc::downgrade(&message);
        move |value: Option<HotkeySpec>| {
            Model::submit(
                &model,
                Box::new(move |s| {
                    s.settings.focus_follows_mouse_disable_hotkey = value;
                    Ok(())
                }),
                error.clone(),
            )
        }
    };
    let record = submit.clone();
    let error = Rc::downgrade(&message);
    let recorder = Rc::new(KeyRecorder::new(&ui).on_change(move |value| {
        let Some(key) = value else { return record(None) };
        match recorded_key(&key).and_then(|text| text.parse::<Hotkey>().ok()) {
            Some(key) => record(Some(HotkeySpec::Hotkey(key))),
            None => report(&error, &Err("This key cannot be assigned as a shortcut".into())),
        }
    }));
    let record = submit.clone();
    let modifier_recorder = Rc::new(ModifierRecorder::new(&ui).on_change(move |flags| {
        record((!flags.is_empty()).then(|| HotkeySpec::ModifiersOnly {
            modifiers: to_rift_modifiers(flags),
        }));
    }));
    f.sync_when(
        &recorder,
        |s| {
            (
                match &s.settings.focus_follows_mouse_disable_hotkey {
                    Some(HotkeySpec::Hotkey(key)) => Some(key.clone()),
                    _ => None,
                },
                s.settings.focus_follows_mouse,
            )
        },
        |recorder, (key, enabled)| {
            recorder.set_value(None);
            if let Some(key) = key {
                recorder.set_title(&key.to_string());
            }
            recorder.set_enabled(*enabled);
        },
    );
    f.sync_when(
        &modifier_recorder,
        |s| {
            (
                match &s.settings.focus_follows_mouse_disable_hotkey {
                    Some(HotkeySpec::ModifiersOnly { modifiers }) => {
                        from_rift_modifiers(*modifiers)
                    }
                    _ => Modifiers::empty(),
                },
                s.settings.focus_follows_mouse,
            )
        },
        |recorder, (modifiers, enabled)| {
            recorder.set_value(*modifiers);
            recorder.set_enabled(*enabled);
        },
    );
    let clear = Button::new(&ui, "Clear").on_click(move || submit(None));
    Section::new(&ui, "Suspend pointer focus while held")
        .description("Record either a shortcut or modifiers. Recording one replaces the other.")
        .row(SettingsRow::new(&ui, "Shortcut", recorder))
        .row(SettingsRow::new(&ui, "Modifiers only", modifier_recorder))
        .content(clear)
        .footer(message)
}
