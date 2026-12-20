use cgs::ui::collection::SettingsList;
use cgs::ui::controls::{
    AddRemoveControl, Button, Checkbox, IconButton, NumberField, Popup, SheetActions,
};
use cgs::ui::image::Image;
use cgs::ui::input::{SearchField, TextField};
use cgs::ui::layout::{
    Disclosure, Divider, GroupBox, HStack, ScrollView, Spacer, VStack, uniform_insets,
};
use cgs::ui::menu::{Menu, MenuItem};
use cgs::ui::settings::{Section, SettingsPage, SettingsRow, Validation, ValidationMessage};
use cgs::ui::text::{Caption, Label, SectionTitle};
use cgs::ui::view::{Metrics, NativeControl, NativeView, PageHost, WeakView};
use cgs::ui::window::Popover;
use cgs::ui::{CGPoint, Insets, Ui};
use objc2_app_kit::NSAccessibility;

use super::pages::{layouts, optional_number};
use super::*;
use crate::common::config::*;

/// Workspace records use a native collection and a small attached detail editor.
type WorkspaceEntry = (usize, String, Option<LayoutMode>);

/// Retain only the open editor, so its controls stay synchronized with ConfigActor.
fn record_editor(
    ui: Ui,
    model: &Rc<Model>,
    title: &str,
    build: impl FnOnce(&Rc<Model>) -> Page,
    scrolling: bool,
) {
    record_editor_with_delete(ui, model, title, build, scrolling, None);
}

fn record_editor_with_delete(
    ui: Ui,
    model: &Rc<Model>,
    title: &str,
    build: impl FnOnce(&Rc<Model>) -> Page,
    scrolling: bool,
    delete_rule: Option<usize>,
) {
    let parent = model.env.window.borrow().clone();
    if !parent.is_open() {
        return;
    }
    let draft = model.draft();
    let page = Rc::new(build(&draft));
    page.synchronize(&draft);
    *draft.draft.as_ref().unwrap().page.borrow_mut() = Some(page.clone());
    let weak = Rc::downgrade(model);
    let cancel = Rc::new(SheetActions::new(&ui));
    cancel.set_on_cancel(move || {
        if let Some(model) = weak.upgrade() {
            model.close_sheet();
        }
    });
    cancel.set_changed(draft.draft.as_ref().is_some_and(|d| *draft.source.borrow() != d.base));
    let dirty_cancel = Rc::downgrade(&cancel);
    *draft.draft.as_ref().unwrap().changed.borrow_mut() = Some(Box::new(move |dirty| {
        if let Some(cancel) = dirty_cancel.upgrade() {
            cancel.set_changed(dirty);
        }
    }));
    let message = Rc::new(ValidationMessage::new(&ui));
    let error = Rc::downgrade(&message);
    let weak = Rc::downgrade(model);
    let weak_draft = Rc::downgrade(&draft);
    cancel.set_on_done(move || {
        // Commit the field editor before reading the draft, including numeric fields.
        let (Some(model), Some(draft)) = (weak.upgrade(), weak_draft.upgrade()) else {
            return;
        };
        if model.sheet.borrow().as_ref().is_some_and(|sheet| !sheet.end_editing()) {
            return;
        }
        let value = draft.source.borrow().clone();
        let base = draft.draft.as_ref().unwrap().base.clone();
        if value == base {
            model.close_sheet();
            return;
        }
        let weak = Rc::downgrade(&model);
        let error = error.clone();
        model.submit_edit(
            Box::new(move |source| {
                if *source != *base {
                    return Err(
                        "Settings changed elsewhere. Cancel and reopen this editor to try again."
                            .into(),
                    );
                }
                *source = value.as_ref().clone();
                Ok(())
            }),
            Box::new(move |result| {
                if let Some(model) = weak.upgrade() {
                    match result {
                        Ok(()) => {
                            model.close_sheet();
                        }
                        Err(text) => {
                            if let Some(error) = error.upgrade() {
                                error.set_validation(&Validation::Error(text));
                            }
                        }
                    }
                }
            }),
        );
    });
    let footer: Rc<dyn NativeView> = if let Some(index) = delete_rule {
        let weak = Rc::downgrade(model);
        let base = draft.draft.as_ref().unwrap().base.clone();
        let error = Rc::downgrade(&message);
        let delete = Button::new(&ui, "Delete Rule").on_click(move || {
            let Some(model) = weak.upgrade() else { return };
            let base = base.clone();
            let weak = Rc::downgrade(&model);
            let error = error.clone();
            model.submit_edit(
                Box::new(move |source| {
                    if *source != *base {
                        return Err(
                            "Settings changed elsewhere. Reopen this rule before deleting it."
                                .into(),
                        );
                    }
                    source.virtual_workspaces.app_rules.remove(index);
                    Ok(())
                }),
                Box::new(move |result| {
                    if let Some(model) = weak.upgrade() {
                        match result {
                            Ok(()) => model.close_sheet(),
                            Err(text) => {
                                if let Some(error) = error.upgrade() {
                                    error.set_validation(&Validation::Error(text));
                                }
                            }
                        }
                    }
                }),
            );
        });
        delete
            .ns_button()
            .setContentTintColor(Some(&objc2_app_kit::NSColor::systemRedColor()));
        Rc::new(HStack::new(&ui).push(delete).spacer(&ui).push(cancel))
    } else {
        cancel
    };
    let sheet = cgs::ui::settings::editor_sheet(
        &ui,
        title,
        page.view.clone(),
        scrolling.then_some(430.0),
        message,
        footer,
    );
    model.sheet.borrow_mut().take();
    *model.sheet_model.borrow_mut() = Some(draft);
    sheet.show(&parent);
    *model.sheet.borrow_mut() = Some(sheet);
}

pub(super) fn workspaces(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    let mode = VirtualWorkspaceSettings::field("mode").unwrap();
    let separate = f.switch(
        mode.title,
        |s| s.virtual_workspaces.mode == WorkspaceMode::PerDisplay,
        |s, on| {
            s.virtual_workspaces.mode = if on {
                WorkspaceMode::PerDisplay
            } else {
                WorkspaceMode::Global
            };
        },
    );
    let separate = f.schema_metadata(separate, mode, |s| &s.virtual_workspaces);
    let mut section = f.schema_rows(
        Section::new(&ui, "Workspace behavior").row(separate),
        "",
        |s| &s.virtual_workspaces,
        |s| &mut s.virtual_workspaces,
    );
    let defaults = workspace_popup(
        &mut f,
        "Default workspace",
        false,
        |s| Some(WorkspaceSelector::Index(s.virtual_workspaces.default_workspace)),
        |s, v| {
            if let Some(WorkspaceSelector::Index(i)) = v {
                s.virtual_workspaces.default_workspace = i;
            }
        },
    );
    section = section.row(defaults);
    let selected = Rc::new(Cell::new(None));
    let weak = Rc::downgrade(model);
    let edit_workspace: Rc<dyn Fn(usize)> = Rc::new(move |index| {
        if let Some(model) = weak.upgrade() {
            record_editor(
                ui,
                &model,
                &workspace_name(&model.source.borrow(), index),
                |draft| {
                    if index == draft.source.borrow().virtual_workspaces.default_workspace_count {
                        Arc::make_mut(&mut draft.source.borrow_mut())
                            .virtual_workspaces
                            .resize(index + 1);
                    }
                    workspace_detail(ui, draft, index)
                },
                false,
            );
        }
    });
    let open_added = edit_workspace.clone();
    let table = Rc::new(
        SettingsList::<WorkspaceEntry>::new(
            &ui,
            |item| item.1.clone(),
            |(i, name, layout): &WorkspaceEntry| {
                let layout = layout.map(super::pages::layout_title).unwrap_or("Default layout");
                if name == &format!("Workspace {}", i + 1) {
                    layout.to_string()
                } else {
                    format!("Workspace {} · {}", i + 1, layout)
                }
            },
        )
        .empty_message("No workspaces")
        .full_length()
        .symbol("rectangle.on.rectangle")
        .on_open(move |index| edit_workspace(index)),
    );
    let message = Rc::new(ValidationMessage::new(&ui));
    let weak = Rc::downgrade(model);
    let error = Rc::downgrade(&message);
    let weak_remove = weak.clone();
    let remove_error = error.clone();
    let remove_selected = selected.clone();
    let actions = Rc::new(
        AddRemoveControl::new(&ui)
            .on_add(move || {
                if let Some(model) = weak.upgrade() {
                    let index = model.source.borrow().virtual_workspaces.default_workspace_count;
                    if index >= MAX_WORKSPACES {
                        if let Some(error) = error.upgrade() {
                            error.set_validation(&Validation::Error(format!(
                                "Use at most {MAX_WORKSPACES} workspaces."
                            )));
                        }
                    } else {
                        open_added(index);
                    }
                }
            })
            .on_remove(move || {
                if let Some(index) = remove_selected.get() {
                    Model::submit(
                        &weak_remove,
                        Box::new(move |s| {
                            let i = index;
                            if i + 1 != s.virtual_workspaces.default_workspace_count {
                                return Err("Only the last workspace can be removed.".into());
                            }
                            if i == 0 {
                                return Err("Keep at least one workspace.".into());
                            }
                            s.virtual_workspaces.resize(i);
                            Ok(())
                        }),
                        remove_error.clone(),
                    );
                }
            }),
    );
    let weak_actions = Rc::downgrade(&actions);
    let weak_model = Rc::downgrade(model);
    let selection = selected.clone();
    table.set_on_select(move |index| {
        selection.set(index);
        if let (Some(actions), Some(model)) = (weak_actions.upgrade(), weak_model.upgrade()) {
            actions.set_remove_enabled(index.is_some_and(|i| {
                i > 0 && i + 1 == model.source.borrow().virtual_workspaces.default_workspace_count
            }));
        }
    });
    let weak_table = Rc::downgrade(&table);
    let weak_actions = Rc::downgrade(&actions);
    f.sync.push(Box::new(move |source| {
        let s = source;
        let values: Vec<WorkspaceEntry> = {
            (0..s.virtual_workspaces.default_workspace_count)
                .map(|i| {
                    (
                        i,
                        workspace_name(s, i),
                        Some(workspace_layout(s, i).unwrap_or(s.settings.layout.mode)),
                    )
                })
                .collect()
        };
        if let Some(table) = weak_table.upgrade() {
            let index = selected.get().filter(|i| *i < values.len());
            table.set_rows_if_changed(values);
            table.set_selected(index);
        }
        if let Some(actions) = weak_actions.upgrade() {
            actions.set_remove_enabled(selected.get().is_some_and(|i| {
                i > 0 && i + 1 == source.virtual_workspaces.default_workspace_count
            }));
        }
    }));
    f.finish(
        SettingsPage::new(&ui, "")
            .section(section)
            .section(Section::new(&ui, "Workspaces").content(table).footer(message))
            .bottom_bar(HStack::new(&ui).push(actions).spacer(&ui)),
    )
}

pub(super) fn workspace_detail(ui: Ui, model: &Rc<Model>, i: usize) -> Page {
    let mut f = FormBuilder::new(ui, model);
    let name = f.text(
        "Name",
        move |s| s.virtual_workspaces.workspace_names.get(i).cloned().unwrap_or_default(),
        move |s, v| {
            let old = s.virtual_workspaces.workspace_names.get(i).cloned();
            if s.virtual_workspaces.workspace_names.len() <= i {
                s.virtual_workspaces.workspace_names.resize(i + 1, String::new());
            }
            s.virtual_workspaces.workspace_names[i] = v.clone();
            if let Some(old) = old.filter(|v| !v.is_empty()) {
                for rule in &mut s.virtual_workspaces.workspace_rules {
                    if rule.workspace == WorkspaceSelector::Name(old.clone()) {
                        rule.workspace = WorkspaceSelector::Index(i);
                    }
                }
                for rule in &mut s.virtual_workspaces.app_rules {
                    if rule.workspace == Some(WorkspaceSelector::Name(old.clone())) {
                        rule.workspace = Some(WorkspaceSelector::Index(i));
                    }
                }
            }
            while s.virtual_workspaces.workspace_names.last().is_some_and(String::is_empty) {
                s.virtual_workspaces.workspace_names.pop();
            }
            Ok(())
        },
    );
    let values = layouts().to_vec();
    let layout = f.inherited_popup(
        "Layout",
        values,
        move |s| workspace_layout(s, i),
        |s| s.settings.layout.mode,
        move |s, mode| set_workspace_layout(s, i, mode),
    );
    let display = workspace_display_row(&mut f, model, i);
    f.finish(
        VStack::new(&ui)
            .spacing(16.0)
            .push(Section::new(&ui, "").row(name).row(layout))
            .push(display),
    )
}

/// The list is ordered intent; all mutations use the workspace sheet's draft.
fn workspace_display_row(f: &mut FormBuilder, model: &Rc<Model>, i: usize) -> Section {
    type Entry = (String, String, String);
    struct State {
        this: Weak<State>,
        ui: Ui,
        model: Weak<Model>,
        menu: Menu,
        list: std::cell::OnceCell<Rc<SettingsList<Entry>>>,
        controls: std::cell::OnceCell<Rc<AddRemoveControl>>,
        edit: std::cell::OnceCell<Rc<IconButton>>,
        field: Rc<TextField>,
        editing: RefCell<Option<String>>,
        status: Caption,
        message: Rc<ValidationMessage>,
        active: Cell<bool>,
    }
    impl State {
        fn change(&self, i: usize, edit: impl FnOnce(&mut Vec<String>) + Send + 'static) {
            if !self.active.get() {
                return;
            }
            Model::submit(
                &self.model,
                Box::new(move |s| {
                    let mut values = workspace_display(s, i).to_vec();
                    edit(&mut values);
                    set_workspace_display(s, i, values);
                    Ok(())
                }),
                Rc::downgrade(&self.message),
            );
        }

        fn enter(&self, value: Option<String>) {
            if !self.active.get() {
                return;
            }
            self.field.set_value(value.as_deref().unwrap_or(""));
            *self.editing.borrow_mut() = value;
            self.field.set_hidden(false);
            self.field.focus();
        }

        fn submit(&self, i: usize, value: &str) {
            if self.field.ns_view().isHidden() {
                return;
            }
            self.field.set_hidden(true);
            let value = value.trim().to_owned();
            let old = self.editing.borrow_mut().take();
            if value.is_empty() {
                return;
            }
            self.change(i, move |values| {
                if values.contains(&value) {
                    return;
                }
                if let Some(index) = old.and_then(|old| values.iter().position(|v| *v == old)) {
                    values[index] = value;
                } else {
                    values.push(value);
                }
            });
        }

        fn selected(&self) -> Option<String> {
            let list = self.list.get()?;
            list.row(list.selection()?).map(|entry| entry.0)
        }

        fn add_item(&self, ui: &Ui, i: usize, title: &str, value: String, saved: &[String]) {
            let owner = self.this.clone();
            let added = saved.contains(&value);
            let item = MenuItem::new(ui, title).on_click(move || {
                if let Some(state) = owner.upgrade() {
                    let value = value.clone();
                    state.change(i, move |values| {
                        if !values.contains(&value) {
                            values.push(value);
                        }
                    });
                }
            });
            item.set_checked(added);
            item.set_enabled(!added);
            self.menu.add(item);
        }

        fn refresh(&self, source: &ConfigSource, i: usize) {
            let (Some(model), Some(list)) = (self.model.upgrade(), self.list.get()) else {
                return;
            };
            let ui = self.ui;
            let displays = model.env.displays.borrow();
            let saved = workspace_display(source, i);
            list.set_rows_if_changed(
                saved
                    .iter()
                    .map(|value| {
                        if let Some(title) = display_preference_title(value) {
                            return (value.clone(), title.into(), String::new());
                        }
                        if let Some(name) = display_name(&displays, value).or_else(|| {
                            displays
                                .iter()
                                .any(|d| d.name.as_deref() == Some(value))
                                .then(|| value.clone())
                        }) {
                            return (value.clone(), name, String::new());
                        }
                        let uuid = value.len() == 36
                            && value.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
                        if uuid {
                            let id = &value[..8];
                            (
                                value.clone(),
                                "Unknown Display".into(),
                                format!("Not connected · {id}"),
                            )
                        } else {
                            (value.clone(), value.clone(), "Not connected".into())
                        }
                    })
                    .collect(),
            );
            self.menu.clear();
            self.menu.add_section_header("Connected Displays");
            for display in displays.iter() {
                let title = display_name(&displays, &display.display_uuid).unwrap_or_default();
                self.add_item(&ui, i, &title, display.display_uuid.clone(), saved);
            }
            self.menu.add_section_header("Automatic");
            for value in ["builtin", "left", "right", "top", "bottom"] {
                let title = display_preference_title(value).unwrap_or_default();
                self.add_item(&ui, i, title, value.into(), saved);
            }
            self.menu.add_separator();
            let owner = self.this.clone();
            self.menu.add(MenuItem::new(&ui, "Other Display…").on_click(move || {
                if let Some(state) = owner.upgrade() {
                    state.enter(None);
                }
            }));
            let active = source.virtual_workspaces.mode == WorkspaceMode::Global;
            self.active.set(active);
            list.ns_table_view().setEnabled(active);
            self.field.set_enabled(active);
            if !active {
                self.field.set_hidden(true);
            }
            let selected = active && list.selection().is_some();
            if let Some(controls) = self.controls.get() {
                WeakView::new(&**controls).set_enabled(active);
                controls.set_remove_enabled(selected);
            }
            if let Some(edit) = self.edit.get() {
                edit.set_enabled(selected);
            }
            self.status.set_text(if active {
                "Uses the first connected display in the list. Drag to reorder."
            } else {
                "To use display preferences, turn off “Displays have separate workspaces.”"
            });
        }
    }
    let ui = f.ui;
    let state = Rc::new_cyclic(|weak: &Weak<State>| {
        let owner = weak.clone();
        let field = Rc::new(
            TextField::new(&ui).placeholder("Display UUID or name").on_commit(move |value| {
                if let Some(state) = owner.upgrade() {
                    state.submit(i, &value);
                }
            }),
        );
        field.accessibility_label("Display UUID or name");
        field.set_hidden(true);
        let menu = Menu::new(&ui);
        menu.ns_menu().setAutoenablesItems(false);
        State {
            this: weak.clone(),
            ui,
            model: Rc::downgrade(model),
            menu,
            list: Default::default(),
            controls: Default::default(),
            edit: Default::default(),
            field,
            editing: RefCell::default(),
            status: Caption::new(&ui, ""),
            message: Rc::new(ValidationMessage::new(&ui)),
            active: Cell::new(false),
        }
    });
    let owner = Rc::downgrade(&state);
    let list = Rc::new(
        SettingsList::<Entry>::new(&ui, |entry| entry.1.clone(), |entry| entry.2.clone())
            .empty_message("Any display")
            .full_length()
            .symbol("display")
            .reorderable(true)
            .on_reorder(move |from, to| {
                if let Some(state) = owner.upgrade() {
                    state.change(i, move |values| {
                        if from < values.len() && to < values.len() {
                            let value = values.remove(from);
                            values.insert(to, value);
                        }
                    });
                }
            }),
    );
    list.ns_table_view()
        .setAccessibilityLabel(Some(&objc2_foundation::NSString::from_str(
            "Display Preferences",
        )));
    _ = state.list.set(list.clone());
    let add_owner = Rc::downgrade(&state);
    let owner = Rc::downgrade(&state);
    let controls = Rc::new(
        AddRemoveControl::new(&ui)
            .on_add(move || {
                let Some(state) = add_owner.upgrade() else { return };
                let Some(controls) = state.controls.get() else { return };
                let Some(add) = controls.ns_view().subviews().firstObject() else {
                    return;
                };
                let y = if add.isFlipped() {
                    add.bounds().size.height + 4.0
                } else {
                    -4.0
                };
                state.menu.popup(CGPoint::new(0.0, y), &add);
            })
            .on_remove(move || {
                if let Some(state) = owner.upgrade()
                    && let Some(value) = state.selected()
                {
                    state.change(i, move |values| values.retain(|v| *v != value));
                }
            }),
    );
    if let Some(add) = controls.ns_view().subviews().firstObject() {
        add.setAccessibilityLabel(Some(&objc2_foundation::NSString::from_str(
            "Add Display Preference",
        )));
        // The button retains the menu; this also exposes it to secondary clicks.
        unsafe { add.setMenu(Some(state.menu.ns_menu())) };
    }
    let owner = Rc::downgrade(&state);
    let edit = Rc::new(
        IconButton::new(&ui, "pencil", "Edit Display Preference").on_click(move || {
            if let Some(state) = owner.upgrade()
                && let Some(value) = state.selected()
            {
                state.enter(Some(value));
            }
        }),
    );
    _ = state.controls.set(controls.clone());
    _ = state.edit.set(edit.clone());
    let owner = Rc::downgrade(&state);
    list.set_on_select(move |selected| {
        if let Some(state) = owner.upgrade() {
            let enabled = state.active.get() && selected.is_some();
            if let Some(controls) = state.controls.get() {
                controls.set_remove_enabled(enabled);
            }
            if let Some(edit) = state.edit.get() {
                edit.set_enabled(enabled);
            }
        }
    });
    let owner = Rc::downgrade(&state);
    f.sync.push(Box::new(move |source| {
        if let Some(state) = owner.upgrade() {
            state.refresh(source, i);
        }
    }));
    let control = VStack::new(&ui)
        .spacing(8.0)
        .push(list)
        .push(HStack::new(&ui).push(controls).push(Spacer::new(&ui)).push(edit))
        .push(state.field.clone())
        .push(objc2::Message::retain(state.status.ns_view()));
    let message = state.message.clone();
    Section::new(&ui, "Display Preferences")
        .content(VStack::new(&ui).spacing(4.0).push(control.keep(state)).push(message))
}

fn display_preference_title(value: &str) -> Option<&'static str> {
    Some(match value {
        "builtin" => "Built-in Display",
        "left" => "Leftmost Display",
        "right" => "Rightmost Display",
        "top" => "Topmost Display",
        "bottom" => "Bottommost Display",
        _ => return None,
    })
}

fn selector_matches(selector: &WorkspaceSelector, i: usize, name: Option<&str>) -> bool {
    match selector {
        WorkspaceSelector::Index(index) => *index == i,
        WorkspaceSelector::Name(n) => Some(n.as_str()) == name,
    }
}
/// Change only this property's effective rule. Clearing removes every matching
/// override so an earlier rule cannot unexpectedly become effective again.
fn edit_workspace_rule<T>(
    s: &mut ConfigSource,
    i: usize,
    property: fn(&mut WorkspaceLayoutRule) -> &mut Option<T>,
    value: Option<T>,
) {
    let name = s.virtual_workspaces.workspace_name(i);
    let rules = &mut s.virtual_workspaces.workspace_rules;
    let matches = |r: &WorkspaceLayoutRule| selector_matches(&r.workspace, i, Some(&name));
    let target = rules.iter_mut().rposition(|r| matches(r) && property(r).is_some());
    if let Some(value) = value {
        if let Some(index) = target.or_else(|| rules.iter().rposition(matches)) {
            *property(&mut rules[index]) = Some(value);
        } else {
            let mut rule = WorkspaceLayoutRule {
                workspace: WorkspaceSelector::Name(name),
                layout: None,
                display: None,
            };
            *property(&mut rule) = Some(value);
            rules.push(rule);
        }
    } else {
        for rule in rules.iter_mut().filter(|r| matches(r)) {
            *property(rule) = None;
        }
        rules.retain(|rule| !matches(rule) || rule.layout.is_some() || rule.display.is_some());
    }
}

/// Give workspace `i` its own layout, or let it follow the default with `None`.
pub(super) fn set_workspace_layout(s: &mut ConfigSource, i: usize, mode: Option<LayoutMode>) {
    edit_workspace_rule(s, i, |rule| &mut rule.layout, mode);
}

/// Set ordered display intent; an empty collection removes the display property.
pub(super) fn set_workspace_display(s: &mut ConfigSource, i: usize, display: Vec<String>) {
    edit_workspace_rule(
        s,
        i,
        |rule| &mut rule.display,
        (!display.is_empty()).then_some(display),
    );
}

/// Ordered preferences from the last matching display rule, independently of layout.
pub(super) fn workspace_display(s: &ConfigSource, i: usize) -> &[String] {
    let name = s.virtual_workspaces.workspace_name(i);
    s.virtual_workspaces
        .workspace_rules
        .iter()
        .rev()
        .filter(|r| selector_matches(&r.workspace, i, Some(&name)))
        .find_map(|r| r.display.as_deref())
        .unwrap_or_default()
}

/// The layout workspace `i` sets for itself, if any.
pub(super) fn workspace_layout(s: &ConfigSource, i: usize) -> Option<LayoutMode> {
    let name = s.virtual_workspaces.workspace_name(i);
    s.virtual_workspaces
        .workspace_rules
        .iter()
        .rev()
        .filter(|r| selector_matches(&r.workspace, i, Some(&name)))
        .find_map(|r| r.layout)
}
pub(super) fn workspace_name(s: &ConfigSource, i: usize) -> String {
    s.virtual_workspaces.workspace_name(i)
}

fn workspace_popup(
    f: &mut FormBuilder,
    title: &str,
    optional: bool,
    get: impl Fn(&ConfigSource) -> Option<WorkspaceSelector> + 'static,
    set: impl Fn(&mut ConfigSource, Option<WorkspaceSelector>) + Copy + Send + 'static,
) -> SettingsRow {
    let message = Rc::new(ValidationMessage::new(&f.ui));
    let error = Rc::downgrade(&message);
    let model = f.model.clone();
    let input = Rc::new(Popup::new(&f.ui).on_change(move |i| {
        let target = if optional && i == 0 {
            None
        } else {
            Some(WorkspaceSelector::Index(i - usize::from(optional)))
        };
        Model::submit(
            &model,
            Box::new(move |s| {
                set(s, target);
                Ok(())
            }),
            error.clone(),
        );
    }));
    let weak = Rc::downgrade(&input);
    f.sync.push(Box::new(move |s| {
        if let Some(input) = weak.upgrade() {
            let mut names = Vec::new();
            if optional {
                names.push("Current workspace".into());
            }
            names.extend(
                (0..s.virtual_workspaces.default_workspace_count)
                    .map(|i| format!("{} · {}", i + 1, workspace_name(s, i))),
            );
            input.set_items(&names);
            let selection = match get(s) {
                Some(WorkspaceSelector::Index(i)) => i + usize::from(optional),
                Some(WorkspaceSelector::Name(n)) => s
                    .virtual_workspaces
                    .workspace_names
                    .iter()
                    .position(|v| *v == n)
                    .map(|i| i + usize::from(optional))
                    .unwrap_or(0),
                None => 0,
            };
            input.set_selected(selection);
        }
    }));
    f.row(title, input, message)
}

pub(super) fn rules(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    let visible = Rc::new(RefCell::new(Vec::<usize>::new()));
    let query = Rc::new(RefCell::new(String::new()));
    let filter = Rc::new(Cell::new(0usize));
    let message = Rc::new(ValidationMessage::new(&ui));
    let weak = Rc::downgrade(model);
    let edit_rule: Rc<dyn Fn(usize)> = Rc::new(move |index| {
        if let Some(model) = weak.upgrade() {
            let title = model
                .source
                .borrow()
                .virtual_workspaces
                .app_rules
                .get(index)
                .map(|rule| rule_name(&model, rule))
                .unwrap_or_else(|| "App Rule".into());
            record_editor_with_delete(
                ui,
                &model,
                &title,
                |draft| rule_detail(ui, draft, index),
                true,
                Some(index),
            );
        }
    });
    let edit_record = edit_rule;
    let indices = visible.clone();
    let edit_rule: Rc<dyn Fn(usize)> = Rc::new(move |row| {
        if let Some(&index) = indices.borrow().get(row) {
            edit_record(index);
        }
    });
    let action = edit_rule.clone();
    let app_names = Rc::downgrade(model);
    let table = Rc::new(
        SettingsList::<AppWorkspaceRule>::new(
            &ui,
            move |rule| {
                app_names
                    .upgrade()
                    .map(|model| rule_name(&model, rule))
                    .unwrap_or_else(|| rule_summary(rule))
            },
            rule_behavior,
        )
        .full_length()
        .empty_message("No matching rules")
        .symbol("macwindow")
        .images(application_icons(model, |rule: &AppWorkspaceRule| {
            rule.app_id.as_deref()
        }))
        .on_open(move |index| action(index))
        .reorderable(true)
        .on_reorder({
            let weak = Rc::downgrade(model);
            let error = Rc::downgrade(&message);
            let indices = visible.clone();
            move |from, to| {
                let indices = indices.borrow();
                let (Some(&from), Some(&to)) = (indices.get(from), indices.get(to)) else {
                    return;
                };
                Model::submit(
                    &weak,
                    Box::new(move |s| {
                        let rules = &mut s.virtual_workspaces.app_rules;
                        if from < rules.len() && to < rules.len() {
                            let rule = rules.remove(from);
                            rules.insert(to, rule);
                        }
                        Ok(())
                    }),
                    error.clone(),
                )
            }
        }),
    );
    let weak_table = Rc::downgrade(&table);
    if model.env.installed_applications.borrow().is_none() {
        model.env.send(Action::RefreshRuntime, Box::new(|_| {}));
    }
    let edit_action = edit_rule.clone();
    let edit = IconButton::new(&ui, "pencil", "Edit Rule…").on_click(move || {
        if let Some(index) = weak_table.upgrade().and_then(|table| table.selection()) {
            edit_action(index);
        }
    });
    let weak = Rc::downgrade(model);
    let add = Button::new(&ui, "Add").symbol("plus").on_click(move || {
        if let Some(model) = weak.upgrade() {
            add_rule(ui, &model);
        }
    });
    add.accessibility_label("Add App Rule…");
    add.tooltip("Add App Rule…");
    let weak = Rc::downgrade(model);
    let weak_table = Rc::downgrade(&table);
    let error = Rc::downgrade(&message);
    let indices = visible.clone();
    let remove_rule: Rc<dyn Fn()> = Rc::new(move || {
        if let Some(index) = weak_table
            .upgrade()
            .and_then(|table| table.selection())
            .and_then(|row| indices.borrow().get(row).copied())
        {
            Model::submit(
                &weak,
                Box::new(move |s| {
                    if index < s.virtual_workspaces.app_rules.len() {
                        s.virtual_workspaces.app_rules.remove(index);
                    }
                    Ok(())
                }),
                error.clone(),
            );
        }
    });
    let action = remove_rule.clone();
    let remove = Rc::new(IconButton::new(&ui, "trash", "Remove Rule").on_click(move || action()));
    let weak_table = Rc::downgrade(&table);
    table.set_context_menu(
        Menu::new(&ui)
            .item(MenuItem::new(&ui, "Edit Rule…").on_click(move || {
                if let Some(index) = weak_table.upgrade().and_then(|table| table.selection()) {
                    edit_rule(index);
                }
            }))
            .item(MenuItem::new(&ui, "Remove").on_click(move || remove_rule())),
    );
    remove.set_enabled(false);
    edit.set_enabled(false);
    let weak_remove = Rc::downgrade(&remove);
    let weak_edit = WeakView::new(&edit);
    table.set_on_select(move |selection| {
        if let Some(remove) = weak_remove.upgrade() {
            remove.set_enabled(selection.is_some());
        }
        weak_edit.set_enabled(selection.is_some());
    });
    let weak_table = Rc::downgrade(&table);
    let weak_model = Rc::downgrade(model);
    let indices = visible.clone();
    let search_query = query.clone();
    let search_index = Rc::new(RefCell::new(std::cell::OnceCell::new()));
    let cached_index = search_index.clone();
    let indexed_revision = Cell::new(None);
    let selected_filter = filter.clone();
    let refresh: Rc<dyn Fn()> = Rc::new(move || {
        let (Some(model), Some(table)) = (weak_model.upgrade(), weak_table.upgrade()) else {
            return;
        };
        let source = model.source.borrow();
        let query = search_query.borrow();
        let revision = model.source_revision.get();
        if indexed_revision.replace(Some(revision)) != Some(revision) {
            cached_index.borrow_mut().take();
        }
        let cached_index = cached_index.borrow();
        let metadata = (!query.is_empty()).then(|| {
            cached_index.get_or_init(|| {
                source
                    .virtual_workspaces
                    .app_rules
                    .iter()
                    .map(|rule| {
                        format!(
                            "{} {} {} {rule:?}",
                            rule_name(&model, rule),
                            rule_summary(rule),
                            rule_behavior(rule)
                        )
                        .to_lowercase()
                    })
                    .collect::<Vec<_>>()
            })
        });
        let matches: Vec<_> = source
            .virtual_workspaces
            .app_rules
            .iter()
            .enumerate()
            .filter(|(row, rule)| {
                let kind = match selected_filter.get() {
                    0 => true,
                    index => match &rule.workspace {
                        Some(WorkspaceSelector::Index(workspace)) => *workspace == index - 1,
                        Some(WorkspaceSelector::Name(name)) => {
                            *name == workspace_name(&source, index - 1)
                        }
                        None => false,
                    },
                };
                kind && metadata.is_none_or(|metadata| metadata[*row].contains(query.as_str()))
            })
            .collect();
        drop(cached_index);
        *indices.borrow_mut() = matches.iter().map(|(index, _)| *index).collect();
        table.set_rows_if_changed(matches.into_iter().map(|(_, rule)| rule.clone()).collect());
    });
    let names = Rc::downgrade(&table);
    let inventory_refresh = Rc::downgrade(&refresh);
    let inventory_index = search_index;
    model.env.application_views.borrow_mut().push(Box::new(move || {
        let (Some(table), Some(refresh)) = (names.upgrade(), inventory_refresh.upgrade()) else {
            return false;
        };
        inventory_index.borrow_mut().take();
        refresh();
        table.reload();
        true
    }));
    let update = refresh.clone();
    f.sync.push(Box::new(move |_| update()));
    let update = refresh.clone();
    let search = SearchField::new(&ui).placeholder("Search rules").on_change(move |value| {
        *query.borrow_mut() = value.to_lowercase();
        update();
    });
    let menu = Menu::new(&ui);
    let mut filter_items = Vec::new();
    let mut choices = vec!["All workspaces".to_owned()];
    choices.extend(
        (0..model.source.borrow().virtual_workspaces.default_workspace_count)
            .map(|index| workspace_name(&model.source.borrow(), index)),
    );
    for (index, title) in choices.into_iter().enumerate() {
        let filter = filter.clone();
        let update = refresh.clone();
        let item = MenuItem::new(&ui, &title).on_click(move || {
            filter.set(index);
            update();
        });
        filter_items.push(item.weak());
        menu.add(item);
    }
    let menu = menu.on_tracking(move |_| {
        for (index, item) in filter_items.iter().enumerate() {
            item.set_checked(filter.get() == index);
        }
    });
    let header = Rc::new(cgs::ui::settings::ShortcutPresentation::toolbar(
        &ui,
        add,
        Popup::actions(&ui, "Filter rules by workspace", menu),
    ));
    let mut page = f.finish(
        SettingsPage::new(&ui, "")
            .subtitle(
                "Choose which windows Rift manages and where they open. Drag rules to change their order.",
            )
            .section(search)
            .section(table)
            .bottom_bar(HStack::new(&ui).push(remove).spacer(&ui).push(edit))
            .section(message),
    );
    page.header = Some(header);
    page
}

fn rule_behavior(rule: &AppWorkspaceRule) -> String {
    let mut parts = vec![if rule.manage == Some(false) {
        "Ignore".into()
    } else if rule.floating == Some(true) {
        "Floating".into()
    } else if rule.floating == Some(false) {
        "Tiled".into()
    } else if rule.manage == Some(true) {
        "Manage".into()
    } else {
        "Automatic".into()
    }];
    if let Some(workspace) = &rule.workspace {
        parts.push(match workspace {
            WorkspaceSelector::Index(index) => format!("Workspace {}", index + 1),
            WorkspaceSelector::Name(name) => name.clone(),
        });
    }
    if rule.focus {
        parts.push("Focus".into());
    }
    if rule.disable_focus_follows_mouse == Some(true) {
        parts.push("No hover focus".into());
    }
    parts.join(" · ")
}

use super::applications::{AppMatch, Choice};

/// One application search/list used by both matcher editors.
fn application_picker(
    ui: Ui,
    model: &Rc<Model>,
    mut choose: impl FnMut(AppMatch) + 'static,
) -> VStack {
    let refreshing = Rc::new(Cell::new(false));
    let selecting = refreshing.clone();
    let list = Rc::new(
        SettingsList::new(
            &ui,
            |app: &Rc<Choice>| app.name.clone(),
            |app| app.target.0.clone().unwrap_or_default(),
        )
        .empty_message("No matching applications")
        .symbol("macwindow")
        .images(application_icons(model, |app: &Rc<Choice>| {
            app.target.0.as_deref()
        }))
        .on_select_item(move |app| {
            if let Some(app) = app.filter(|_| !selecting.get()) {
                choose(app.target.clone());
            }
        }),
    );
    // Keep five rows of space as the query and application inventory change.
    list.height(5.0 * list.ns_table_view().rowHeight());
    list.set_rows(model.env.inventory.borrow().matching(""));
    let weak_env = Rc::downgrade(&model.env);
    let weak_list = Rc::downgrade(&list);
    let search = Rc::new(
        SearchField::new(&ui)
            .placeholder("Search apps or bundle IDs")
            .on_change(move |query| {
                if let (Some(env), Some(list)) = (weak_env.upgrade(), weak_list.upgrade()) {
                    list.set_selected(None);
                    let rows = env.inventory.borrow().matching(&query.trim().to_lowercase());
                    let has_results = !rows.is_empty();
                    list.set_rows(rows);
                    if has_results {
                        list.scroll_to(0);
                    }
                }
            }),
    );
    let weak_env = Rc::downgrade(&model.env);
    let weak_list = Rc::downgrade(&list);
    let weak_search = Rc::downgrade(&search);
    model.env.application_views.borrow_mut().push(Box::new(move || {
        let (Some(env), Some(list), Some(search)) =
            (weak_env.upgrade(), weak_list.upgrade(), weak_search.upgrade())
        else {
            return false;
        };
        let rows = env.inventory.borrow().matching(&search.get_value().trim().to_lowercase());
        let selected = list
            .selected_row()
            .and_then(|selected| rows.iter().position(|app| app.target == selected.target));
        // Native reload/selection notifications must not change the user's matcher.
        refreshing.set(true);
        list.set_rows_if_changed(rows);
        list.set_selected(selected);
        refreshing.set(false);
        true
    }));
    if model.env.installed_applications.borrow().is_none() {
        model.env.send(Action::RefreshRuntime, Box::new(|_| {}));
    }
    search.accessibility_label("Search applications");
    search.control_size(objc2_app_kit::NSControlSize::Large);
    VStack::new(&ui)
        .insets(uniform_insets(12.0))
        .spacing(10.0)
        .push(search)
        .push(list)
}

fn application_icons<T, F: Fn(&T) -> Option<&str> + 'static>(
    model: &Rc<Model>,
    bundle_id: F,
) -> impl Fn(&T) -> Option<Image> + 'static {
    let env = Rc::downgrade(&model.env);
    move |item| env.upgrade()?.application_icons.get(bundle_id(item)?)
}

fn app_picker(
    ui: Ui,
    model: &Rc<Model>,
    initial: AppMatch,
    mut choose: impl FnMut(AppMatch) + 'static,
) -> (Rc<HStack>, Rc<Label>) {
    let title = Rc::new(Label::new(
        &ui,
        &model.env.inventory.borrow().display_name(&initial),
    ));
    let dismissal = Rc::new(RefCell::new(Weak::<Popover>::new()));
    let dismiss = dismissal.clone();
    let content = application_picker(ui, model, move |target| {
        choose(target);
        if let Some(popover) = dismiss.borrow().upgrade() {
            popover.close();
        }
    });
    // A popover sizes to its content, and the search field and list have no width of their own.
    content.width(360.0);
    let popover = Rc::new(Popover::new(&ui, content));
    *dismissal.borrow_mut() = Rc::downgrade(&popover);
    let button = Button::new(&ui, "Change…");
    let anchor = WeakView::new(&button);
    let button = button.on_click(move || {
        if let Some(view) = anchor.load() {
            popover.show(&view);
        }
    });
    (
        Rc::new(HStack::new(&ui).push(title.clone()).spacer(&ui).push(button)),
        title,
    )
}

fn add_rule(ui: Ui, model: &Rc<Model>) {
    // Use the same local draft as editing: an incomplete rule stays in the sheet
    // until the user supplies at least one matcher and commits it.
    record_editor(
        ui,
        model,
        "Add App Rule",
        |draft| {
            let index = draft.source.borrow().virtual_workspaces.app_rules.len();
            Arc::make_mut(&mut draft.source.borrow_mut())
                .virtual_workspaces
                .app_rules
                .push(AppWorkspaceRule::default());
            rule_detail(ui, draft, index)
        },
        true,
    );
}

fn rule_name(model: &Model, rule: &AppWorkspaceRule) -> String {
    rule.app_id
        .as_deref()
        .and_then(|id| model.env.inventory.borrow().name_for_bundle(id).map(str::to_owned))
        .map_or_else(
            || rule_summary(rule),
            |name| rule_summary_with_conditions(rule, Some(name)),
        )
}
fn rule_summary(r: &AppWorkspaceRule) -> String {
    let name = r
        .app_name
        .as_ref()
        .or(r.app_id.as_ref())
        .or(r.title_substring.as_ref())
        .or(r.title_regex.as_ref())
        .or(r.ax_subrole.as_ref())
        .or(r.ax_role.as_ref())
        .cloned()
        .or_else(|| {
            r.window_tags
                .map(|bits| format!("Raw window tags · {} selected", bits.count_ones()))
        });
    rule_summary_with_conditions(r, name)
}

fn rule_summary_with_conditions(rule: &AppWorkspaceRule, name: Option<String>) -> String {
    let sizes = rule.size.unwrap_or_default().comparisons();
    let resizable = rule.is_resizable.map(|v| if v { "Resizable" } else { "Not resizable" });
    if sizes == [None, None] && resizable.is_none() {
        return name.unwrap_or_else(|| "Any application".into());
    }
    let mut parts: Vec<_> = name.into_iter().collect();
    if let Some(label) = resizable {
        parts.push(label.into());
    }
    for (label, comparison) in ["Width", "Height"].into_iter().zip(sizes) {
        if let Some(c) = comparison {
            parts.push(format!(
                "{label} {} {} pt",
                <&str>::from(c.operator),
                c.threshold()
            ));
        }
    }
    parts.join(" · ")
}
/// Keep the long private-tag catalog out of the rule form.
fn window_tag_picker(f: &mut FormBuilder, model: &Rc<Model>, i: usize) -> SettingsRow {
    let ui = f.ui;
    let message = Rc::new(ValidationMessage::new(&ui));
    let summary = Rc::new(Label::new(&ui, "").truncating());
    let selected_count = Rc::new(Caption::single_line(&ui, ""));
    let weak_count = Rc::downgrade(&selected_count);
    let weak_summary = Rc::downgrade(&summary);
    f.sync.push(Box::new(move |source| {
        if let Some(summary) = weak_summary.upgrade() {
            let bits = source
                .virtual_workspaces
                .app_rules
                .get(i)
                .and_then(|r| r.window_tags)
                .unwrap_or(0);
            let names: Vec<_> = crate::sys::skylight::SLSWindowTags::from_bits_retain(bits)
                .iter_names()
                .map(|(name, _)| tag_label(name))
                .collect();
            if let Some(count) = weak_count.upgrade() {
                count.set_text(&format!("{} selected", bits.count_ones()));
            }
            let text = match names.len() {
                0 => "Not configured".to_string(),
                1..=2 => names.join(", "),
                count => format!("{}, {} +{}", names[0], names[1], count - 2),
            };
            summary.set_text(&text);
            summary.tooltip(&names.join(", "));
        }
    }));
    let mut catalog: Vec<_> = crate::sys::skylight::SLSWindowTags::all()
        .iter_names()
        .filter(|(_, tag)| tag.bits() <= i64::MAX as u64)
        .collect();
    // Alphabetical order avoids presenting particular private flags as recommendations.
    catalog.sort_by_key(|(name, _)| tag_label(name));
    let mut rows = VStack::new(&ui).spacing(0.0);
    let mut filters = Vec::new();
    for (name, tag) in catalog {
        let mask = tag.bits();
        let label = tag_label(name);
        let get = move |s: &ConfigSource| {
            s.virtual_workspaces
                .app_rules
                .get(i)
                .and_then(|r| r.window_tags)
                .is_some_and(|bits| bits & mask != 0)
        };
        let change = f.assign(
            get,
            move |s, checked| {
                if let Some(rule) = s.virtual_workspaces.app_rules.get_mut(i) {
                    let bits = rule.window_tags.unwrap_or(0);
                    let bits = if checked { bits | mask } else { bits & !mask };
                    rule.window_tags = (bits != 0).then_some(bits);
                }
            },
            Rc::downgrade(&message),
        );
        let checkbox = Rc::new(Checkbox::new(&ui, &label).on_change(change));
        checkbox.ns_button().setFont(Some(&cgs::ui::style::Font::caption()));
        checkbox.tooltip(&format!("{name} · bit {}", mask.trailing_zeros()));
        f.sync_when(&checkbox, get, |input, value| input.set_value(*value));
        let bit = Caption::single_line(&ui, &format!("Bit {}", mask.trailing_zeros()));
        bit.width(40.0);
        let row = Rc::new(
            HStack::new(&ui)
                .insets(Insets {
                    top: 6.0,
                    bottom: 6.0,
                    left: 10.0,
                    right: 10.0,
                })
                .push(checkbox)
                .spacer(&ui)
                .push(bit),
        );
        filters.push((
            format!("{label} {name} bit {}", mask.trailing_zeros()).to_lowercase(),
            Rc::downgrade(&row),
        ));
        rows = rows.push(row);
    }
    let empty = Rc::new(Caption::new(&ui, "No matching tags"));
    empty.set_hidden(true);
    let empty_search = empty.clone();
    let search = SearchField::new(&ui).placeholder("Search raw tags").on_change(move |query| {
        let query = query.trim().to_lowercase();
        let mut visible = 0;
        for (name, view) in &filters {
            if let Some(view) = view.upgrade() {
                let matches = name.contains(&query);
                view.set_hidden(!matches);
                visible += usize::from(matches);
            }
        }
        empty_search.set_hidden(visible != 0);
    });
    let scroll = ScrollView::new(&ui, rows.push(empty));
    scroll.fit_width();
    scroll.height(252.0);
    let raw = Section::new(&ui, "").row(f.text(
        "Tag bitmask (decimal)",
        move |s| {
            s.virtual_workspaces
                .app_rules
                .get(i)
                .and_then(|r| r.window_tags)
                .map(|v| v.to_string())
                .unwrap_or_default()
        },
        move |s, v| {
            let mask = if v.trim().is_empty() {
                None
            } else {
                let mask =
                    v.trim().parse::<u64>().map_err(|_| "Enter a positive integer bitmask")?;
                if mask == 0 || mask > i64::MAX as u64 {
                    return Err("Enter a mask from 1 to 9223372036854775807, or leave blank".into());
                }
                Some(mask)
            };
            let rule = s.virtual_workspaces.app_rules.get_mut(i).ok_or("Rule no longer exists")?;
            rule.window_tags = mask;
            Ok(())
        },
    ));

    let weak = Rc::downgrade(model);
    let error = Rc::downgrade(&message);
    let clear = Button::new(&ui, "Clear selection").borderless().on_click(move || {
        Model::submit(
            &weak,
            Box::new(move |source| {
                let rule = source
                    .virtual_workspaces
                    .app_rules
                    .get_mut(i)
                    .ok_or("Rule no longer exists")?;
                rule.window_tags = None;
                Ok(())
            }),
            error.clone(),
        );
    });
    let dismissal = Rc::new(RefCell::new(Weak::<Popover>::new()));
    let dismiss = dismissal.clone();
    let done = Button::new(&ui, "Done").on_click(move || {
        if let Some(popover) = dismiss.borrow().upgrade() {
            popover.close();
        }
    });
    let heading = HStack::new(&ui)
        .push(SectionTitle::new(&ui, "Raw window tags"))
        .spacer(&ui)
        .push(Caption::single_line(&ui, "Advanced use"));
    let warning = GroupBox::with_insets(
        &ui,
        Caption::new(
            &ui,
            "Low-level WindowServer flags can match unexpectedly and vary across apps and macOS versions. Use application or title matching for normal rules.",
        ),
        uniform_insets(10.0),
    );
    let list_header = HStack::new(&ui)
        .push(Caption::single_line(&ui, "Required tags"))
        .spacer(&ui)
        .push(selected_count);
    let footer = HStack::new(&ui).push(clear).spacer(&ui).push(done);
    let content = VStack::new(&ui)
        .spacing(10.0)
        .insets(uniform_insets(16.0))
        .push(heading)
        .push(warning)
        .push(search)
        .push(list_header)
        .push(GroupBox::with_insets(&ui, scroll, uniform_insets(0.0)))
        .push(Caption::new(
            &ui,
            "All selected bits must be present. Other bits are allowed.",
        ))
        .push(Disclosure::new(&ui, "Custom bitmask", raw).compact())
        .push(message.clone())
        .push(Divider::new(&ui))
        .push(footer);
    content.width(440.0);
    let popover = Rc::new(Popover::new(&ui, content));
    *dismissal.borrow_mut() = Rc::downgrade(&popover);
    let button = Button::new(&ui, "Configure…");
    let anchor = WeakView::new(&button);
    let button = button.on_click(move || {
        if let Some(view) = anchor.load() {
            popover.show(&view);
        }
    });
    SettingsRow::new(
        &ui,
        "Raw window tags",
        HStack::new(&ui).push(summary).spacer(&ui).push(button),
    )
    .description("Advanced use only. Low-level WindowServer flags can match unexpectedly.")
}

fn tag_label(name: &str) -> String {
    let label = name.to_lowercase().replace('_', " ");
    let mut chars = label.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
        .unwrap_or_default()
}

fn rule_detail(ui: Ui, model: &Rc<Model>, i: usize) -> Page {
    let mut f = FormBuilder::new(ui, model);
    let mut matches = Section::new(&ui, "Match windows").description(
        "All conditions must match. Leave the application unset to match across apps.",
    );
    let initial_rule = model.source.borrow().virtual_workspaces.app_rules.get(i).cloned();
    let existing = initial_rule
        .as_ref()
        .map(|r| (r.app_id.clone(), r.app_name.clone()))
        .unwrap_or_default();
    let weak = Rc::downgrade(model);
    let message = Rc::new(ValidationMessage::new(&ui));
    let error = Rc::downgrade(&message);
    let (picker_view, picker) = app_picker(ui, model, existing, move |target| {
        Model::submit(
            &weak,
            Box::new(move |s| {
                let rule =
                    s.virtual_workspaces.app_rules.get_mut(i).ok_or("Rule no longer exists")?;
                rule.app_id = target.0;
                rule.app_name = target.1;
                Ok(())
            }),
            error.clone(),
        );
    });
    let weak_picker = Rc::downgrade(&picker);
    let weak_model = Rc::downgrade(model);
    f.sync.push(Box::new(move |source| {
        if let Some(picker) = weak_picker.upgrade() {
            let target = source
                .virtual_workspaces
                .app_rules
                .get(i)
                .map(|r| (r.app_id.clone(), r.app_name.clone()))
                .unwrap_or_default();
            let name = weak_model
                .upgrade()
                .map(|model| model.env.inventory.borrow().display_name(&target))
                .unwrap_or_default();
            picker.set_text(&name);
        }
    }));
    let weak = Rc::downgrade(model);
    let error = Rc::downgrade(&message);
    let any_app = Rc::new(
        Button::new(&ui, "Any application").borderless().on_click(move || {
            Model::submit(
                &weak,
                Box::new(move |source| {
                    let rule = source
                        .virtual_workspaces
                        .app_rules
                        .get_mut(i)
                        .ok_or("Rule no longer exists")?;
                    rule.app_id = None;
                    rule.app_name = None;
                    Ok(())
                }),
                error.clone(),
            );
        }),
    );
    f.sync_when(
        &any_app,
        move |source| {
            source
                .virtual_workspaces
                .app_rules
                .get(i)
                .is_some_and(|rule| rule.app_id.is_some() || rule.app_name.is_some())
        },
        |button, constrained| button.set_hidden(!constrained),
    );
    matches = matches
        .row(SettingsRow::new(
            &ui,
            "Application",
            HStack::new(&ui).push(picker_view).push(any_app),
        ))
        .footer(message);
    let mut advanced = Section::new(&ui, "");
    for (title, field) in [
        ("Window title contains", 2),
        ("Title regex", 3),
        ("Bundle identifier", 0),
        ("Application name", 1),
        ("Accessibility role", 4),
        ("Accessibility subrole", 5),
    ] {
        let row = f.text(
            title,
            move |s| {
                s.virtual_workspaces
                    .app_rules
                    .get(i)
                    .and_then(|r| match field {
                        0 => r.app_id.clone(),
                        1 => r.app_name.clone(),
                        2 => r.title_substring.clone(),
                        3 => r.title_regex.clone(),
                        4 => r.ax_role.clone(),
                        _ => r.ax_subrole.clone(),
                    })
                    .unwrap_or_default()
            },
            move |s, v| {
                let Some(r) = s.virtual_workspaces.app_rules.get_mut(i) else {
                    return Err("Rule no longer exists".into());
                };
                let value = (!v.trim().is_empty()).then_some(v);
                match field {
                    0 => r.app_id = value,
                    1 => r.app_name = value,
                    2 => r.title_substring = value,
                    3 => r.title_regex = value,
                    4 => r.ax_role = value,
                    _ => r.ax_subrole = value,
                };
                Ok(())
            },
        );
        if field == 2 {
            matches = matches.row(row);
        } else {
            advanced = advanced.row(row);
        }
    }
    let workspace = workspace_popup(
        &mut f,
        "Workspace",
        true,
        move |s| s.virtual_workspaces.app_rules.get(i).and_then(|r| r.workspace.clone()),
        move |s, v| {
            if let Some(r) = s.virtual_workspaces.app_rules.get_mut(i) {
                r.workspace = v;
            }
        },
    );
    let actions = Section::new(&ui, "Window behavior")
        .row(workspace)
        .row(
            f.popup(
                "Floating",
                vec![
                    ("Unchanged", None),
                    ("Float", Some(true)),
                    ("Tile", Some(false)),
                ],
                move |s| s.virtual_workspaces.app_rules.get(i).and_then(|r| r.floating),
                move |s, v| {
                    if let Some(r) = s.virtual_workspaces.app_rules.get_mut(i) {
                        r.floating = v;
                        if v != Some(true) {
                            r.position = None;
                        }
                    }
                },
            )
            .help("Unchanged leaves the window’s floating state untouched (or inherits from other matching rules). Float keeps matching windows floating; Tile keeps them tiled."),
        )
        .row(f.switch(
            "Focus window",
            move |s| s.virtual_workspaces.app_rules.get(i).is_some_and(|r| r.focus),
            move |s, v| {
                if let Some(r) = s.virtual_workspaces.app_rules.get_mut(i) {
                    r.focus = v;
                }
            },
        ))
        .row(
            f.popup(
                "Focus follows mouse",
                vec![
                    ("Unchanged", None),
                    ("Disable while active", Some(true)),
                    ("Allow", Some(false)),
                ],
                move |s| {
                    s.virtual_workspaces
                        .app_rules
                        .get(i)
                        .and_then(|r| r.disable_focus_follows_mouse)
                },
                move |s, v| {
                    if let Some(r) = s.virtual_workspaces.app_rules.get_mut(i) {
                        r.disable_focus_follows_mouse = v;
                    }
                },
            )
            .help("Disable while active pauses focus-follows-mouse while a matching window is focused so moving the pointer away does not steal focus."),
        )
        .row(f.popup(
            "Management",
            vec![
                ("Automatic", None),
                ("Manage", Some(true)),
                ("Ignore", Some(false)),
            ],
            move |s| s.virtual_workspaces.app_rules.get(i).and_then(|r| r.manage),
            move |s, v| {
                if let Some(r) = s.virtual_workspaces.app_rules.get_mut(i) {
                    r.manage = v;
                }
            },
        ).help("Automatic manages normal windows and ignores special windows when appropriate. Manage always includes matching windows; Ignore excludes them."));
    let mut geometry = Section::new(&ui, "Initial size and position").description(
        "Leave blank to use the existing geometry. Position applies when floating. Size accepts points (pt) or percent of screen (%).",
    );
    for (title, horizontal) in [
        ("Horizontal position (%)", true),
        ("Vertical position (%)", false),
    ] {
        let row = f.text(
            title,
            move |s| {
                s.virtual_workspaces
                    .app_rules
                    .get(i)
                    .and_then(|r| r.position)
                    .map(|p| super::pages::percentage_text(if horizontal { p.x } else { p.y }))
                    .unwrap_or_default()
            },
            move |s, v| {
                let value = optional_number(&v)?;
                if let Some(r) = s.virtual_workspaces.app_rules.get_mut(i) {
                    r.position = value.map(|v| {
                        let mut p = r.position.unwrap_or(AppRulePosition { x: 0.0, y: 0.0 });
                        if horizontal {
                            p.x = v / 100.0;
                        } else {
                            p.y = v / 100.0;
                        }
                        p
                    });
                }
                Ok(())
            },
        );
        f.enabled(&row, move |s| {
            s.virtual_workspaces.app_rules.get(i).is_some_and(|r| r.floating == Some(true))
        });
        geometry = geometry.row(row);
    }
    matches = matches.row(
        f.popup(
            "Resizable",
            vec![
                ("Any", None),
                ("Resizable", Some(true)),
                ("Not resizable", Some(false)),
            ],
            move |s| s.virtual_workspaces.app_rules.get(i).and_then(|r| r.is_resizable),
            move |s, v| {
                if let Some(r) = s.virtual_workspaces.app_rules.get_mut(i) {
                    r.is_resizable = v;
                }
            },
        )
        .help("Matches whether macOS reports the window as resizable. Choose Not resizable to target fixed-size utility windows and panels."),
    );
    for (title, resize_title, width) in [
        ("Window width", "Width", true),
        ("Window height", "Height", false),
    ] {
        let (condition, resize) = rule_dimension_rows(&mut f, i, width, title, resize_title);
        advanced = advanced.row(condition);
        geometry = geometry.row(resize);
    }
    advanced = advanced.content(Caption::new(
        &ui,
        "Matches the window’s initial size, before Rift arranges it.",
    ));
    let raw_tags = Section::new(&ui, "").row(window_tag_picker(&mut f, model, i));
    let raw_tags_disclosure = Disclosure::new(&ui, "Raw WindowServer tags", raw_tags).compact();
    if initial_rule.as_ref().is_some_and(|r| r.window_tags.is_some()) {
        raw_tags_disclosure.set_expanded(true);
    }
    advanced = advanced.content(raw_tags_disclosure);
    let advanced_disclosure = Disclosure::new(&ui, "Advanced matching", advanced);
    if initial_rule.as_ref().is_some_and(|r| {
        (r.app_id.is_some() && r.app_name.is_some())
            || r.title_regex.is_some()
            || r.ax_role.is_some()
            || r.ax_subrole.is_some()
            || r.window_tags.is_some()
            || r.size.unwrap_or_default().comparisons() != [None, None]
    }) {
        advanced_disclosure.set_expanded(true);
    }
    matches = matches.content(advanced_disclosure);
    let geometry_disclosure = Disclosure::new(&ui, "Set initial size and position", geometry);
    if initial_rule.as_ref().is_some_and(|r| {
        r.position.is_some() || r.size.and_then(AppRuleDimensions::resize).is_some()
    }) {
        geometry_disclosure.set_expanded(true);
    }
    f.finish(
        VStack::new(&ui)
            .spacing(Metrics::SECTION_SPACING)
            .push(matches)
            .push(actions)
            .push(geometry_disclosure),
    )
}

fn rule_dimension_rows(
    f: &mut FormBuilder,
    i: usize,
    width: bool,
    title: &str,
    resize_title: &str,
) -> (SettingsRow, SettingsRow) {
    use strum::IntoEnumIterator;

    let ui = f.ui;
    let get = move |s: &ConfigSource| {
        let size = s.virtual_workspaces.app_rules.get(i)?.size?;
        if width { size.w } else { size.h }
    };
    let set = move |s: &mut ConfigSource, matching: bool, value: Option<RuleDimension>| {
        let rule = s.virtual_workspaces.app_rules.get_mut(i).ok_or("Rule no longer exists")?;
        let mut size = rule.size.unwrap_or_default();
        let axis = if width { &mut size.w } else { &mut size.h };
        if axis.is_some_and(|v| v.comparison().is_some() != matching) {
            return Err(if matching {
                "Clear the resize value first"
            } else {
                "Choose Any in Advanced matching first"
            }
            .into());
        }
        *axis = value;
        rule.size = (size.w.is_some() || size.h.is_some()).then_some(size);
        Ok(())
    };
    let comparison = move |s: &ConfigSource| get(s).and_then(RuleDimension::comparison);
    let message = Rc::new(ValidationMessage::new(&ui));
    let selected = Rc::new(Cell::new(None::<DimensionOperator>));
    // Operator changes reuse the current threshold. The draft stays empty until a number is entered.
    let change = f.change(
        move |s| comparison(s).map_or((None, None), |c| (Some(c.operator), Some(c.threshold()))),
        move |s, (operator, threshold)| {
            let threshold = threshold.or_else(|| comparison(s).map(DimensionComparison::threshold));
            let value = operator
                .zip(threshold)
                .map(|(op, threshold)| DimensionComparison::new(op, threshold))
                .transpose()?
                .map(RuleDimension::Match);
            set(s, true, value)
        },
        Rc::downgrade(&message),
    );
    let selection = selected.clone();
    let edit_threshold = change.clone();
    let number = Rc::new(NumberField::new(&ui).on_change_optional(move |value| {
        if let Some(op) = selection.get() {
            edit_threshold((value.map(|_| op), value));
        }
    }));
    number.accessibility_label(title);
    number.ns_number_formatter().setMaximumFractionDigits(340);
    let threshold_field = number.clone();
    let selection = selected.clone();
    let popup = Rc::new(ChoicePopup::new(
        &ui,
        std::iter::once(("Any", None))
            .chain(DimensionOperator::iter().map(|op| (op.into(), Some(op)))),
        move |op| {
            selection.set(op);
            threshold_field.set_enabled(op.is_some());
            if op.is_none() {
                threshold_field.set_inherited("Enter size");
            }
            change((op, None));
        },
    ));
    popup.accessibility_label(&format!("{title} comparison"));
    let resize_status = Rc::new(Caption::new(
        &ui,
        "Used for resizing in Initial size and position.",
    ));
    let controls = Rc::new(HStack::new(&ui).push(popup.clone()).push(number.clone()));
    let status = resize_status.clone();
    f.sync_when(&controls, get, move |_, value| {
        let comparison = value.and_then(RuleDimension::comparison);
        let op = comparison.map(|c| c.operator);
        selected.set(op);
        popup.select_or_first(&op);
        let resizing = matches!(value, Some(RuleDimension::Resize(_)));
        WeakView::new(popup.as_ref()).set_enabled(!resizing);
        status.set_hidden(!resizing);
        number.set_enabled(op.is_some());
        if let Some(c) = comparison {
            number.set_value(c.threshold());
        } else {
            number.set_inherited("Enter size");
        }
    });

    let placeholder = |percent: bool| if percent { "1–100" } else { "Points" };
    let wrap = |percent: bool, v: f64| {
        if percent {
            RuleSizeValue::Percent(v)
        } else {
            RuleSizeValue::Points(v)
        }
    };
    let resize_message = Rc::new(ValidationMessage::new(&ui));
    let is_percent = Rc::new(Cell::new(false));
    let current_num = Rc::new(Cell::new(None::<f64>));
    let resize_change = f.change(
        move |s| get(s).and_then(RuleDimension::resize_value),
        move |s, value| {
            if let Some(v) = value
                && !v.is_valid()
            {
                return Err(if v.is_relative() {
                    "Percentage must be between 0 and 100"
                } else {
                    "Size must be greater than 0"
                }
                .into());
            }
            set(s, false, value.map(RuleDimension::Resize))
        },
        Rc::downgrade(&resize_message),
    );
    let pct_for_num = is_percent.clone();
    let edit_resize = resize_change.clone();
    let resize_number = Rc::new(NumberField::new(&ui).on_change_optional(move |value| {
        edit_resize(value.map(|v| wrap(pct_for_num.get(), v)));
    }));
    resize_number.accessibility_label(resize_title);
    resize_number.ns_number_formatter().setMaximumFractionDigits(6);
    let pct_for_popup = is_percent.clone();
    let num_for_popup = current_num.clone();
    let field_for_popup = resize_number.clone();
    let unit_popup = Rc::new(ChoicePopup::new(&ui, [("pt", false), ("%", true)], move |pct| {
        pct_for_popup.set(pct);
        let next = num_for_popup.get().map(|v| wrap(pct, v)).filter(|v| v.is_valid());
        if next.is_none() {
            field_for_popup.set_inherited(placeholder(pct));
        }
        if num_for_popup.get().is_some() {
            resize_change(next);
        }
    }));
    unit_popup.accessibility_label(&format!("{resize_title} unit"));
    let match_status = Rc::new(Caption::new(&ui, "Used for matching in Advanced matching."));
    let resize_controls =
        Rc::new(HStack::new(&ui).push(resize_number.clone()).push(unit_popup.clone()));
    let match_status_sync = match_status.clone();
    f.sync_when(&resize_controls, get, move |_, value| {
        let matching = matches!(value, Some(RuleDimension::Match(_)));
        match_status_sync.set_hidden(!matching);
        resize_number.set_enabled(!matching);
        WeakView::new(unit_popup.as_ref()).set_enabled(!matching);
        match value.and_then(RuleDimension::resize_value) {
            Some(v) => {
                let (num, pct) = match v {
                    RuleSizeValue::Points(n) => (n, false),
                    RuleSizeValue::Percent(n) => (n, true),
                };
                current_num.set(Some(num));
                is_percent.set(pct);
                unit_popup.select_or_first(&pct);
                resize_number.set_value(num);
            }
            None if matching => {
                current_num.set(None);
                resize_number.set_inherited("Used for matching");
            }
            None => {
                current_num.set(None);
                let pct = is_percent.get();
                unit_popup.select_or_first(&pct);
                resize_number.set_inherited(placeholder(pct));
            }
        }
    });
    let condition = f.row(title, controls, message).suffix("pt").description_view(resize_status);
    let resize = f
        .row(resize_title, resize_controls, resize_message)
        .description_view(match_status);
    (condition, resize)
}

pub(super) fn strings(
    f: &mut FormBuilder,
    title: &str,
    get: impl Fn(&ConfigSource) -> Vec<String> + Copy + Send + 'static,
    set: impl Fn(&mut ConfigSource, Vec<String>) + Copy + Send + 'static,
) -> Section {
    use cgs::ui::settings::{StringListEdit, editable_strings};

    let ui = f.ui;
    let message = Rc::new(ValidationMessage::new(&ui));
    let error = Rc::downgrade(&message);
    let model = f.model.clone();
    let (input, list) = editable_strings(&ui, move |edit| {
        Model::submit(
            &model,
            Box::new(move |source| {
                let mut values = get(source);
                match edit {
                    StringListEdit::Add(value) => values.push(value),
                    StringListEdit::Remove(index, expected) => {
                        if values.get(index) != Some(&expected) {
                            return Err(
                                "The list changed elsewhere. Select the entry again.".into()
                            );
                        }
                        values.remove(index);
                    }
                }
                set(source, values);
                Ok(())
            }),
            error.clone(),
        );
    });
    f.sync_when(&list, get, |list, values| list.set_items(values.clone()));
    Section::new(&ui, title).content(input).content(list).footer(message)
}

/// A connected display’s name.
pub(super) fn display_name(displays: &[ScreenInfo], uuid: &str) -> Option<String> {
    let display = displays.iter().find(|display| display.display_uuid == uuid)?;
    Some(
        display
            .name
            .clone()
            .unwrap_or_else(|| format!("Display {}", display.id.as_u32())),
    )
}

/// Whether `uuid` has any saved spacing or Scrolling width overrides.
fn has_overrides(source: &ConfigSource, uuid: &str) -> bool {
    let layout = &source.settings.layout;
    layout.gaps.per_display.contains_key(uuid) || layout.scrolling.per_display.contains_key(uuid)
}

/// Inline display overrides: a display popup, then that display’s spacing and Scrolling
/// column widths. Connected displays come first; disconnected ones stay listed while
/// they have saved overrides, and Add Display… accepts any display’s UUID, so settings
/// can be prepared before it’s connected. Each display’s editor is built when chosen.
pub(super) fn display_inspector(ui: Ui, model: &Rc<Model>) -> Page {
    struct State {
        ui: Ui,
        model: Weak<Model>,
        popup: Rc<Popup>,
        host: Rc<PageHost>,
        status: Caption,
        adding: Rc<VStack>,
        uuid: Rc<TextField>,
        /// (uuid, connected) for each popup choice, before Add Display….
        choices: RefCell<Vec<(String, bool)>>,
        /// Displays added by UUID this session, listed until they have saved settings.
        added: RefCell<Vec<String>>,
        selected: RefCell<Option<String>>,
        pages: RefCell<std::collections::HashMap<String, Page>>,
    }
    impl State {
        fn refresh(&self, source: &ConfigSource) {
            let Some(model) = self.model.upgrade() else { return };
            let displays = model.env.displays.borrow();
            let layout = &source.settings.layout;
            let mut choices: Vec<_> =
                displays.iter().map(|d| (d.display_uuid.clone(), true)).collect();
            let mut saved: Vec<_> = layout
                .gaps
                .per_display
                .keys()
                .chain(layout.scrolling.per_display.keys())
                .chain(self.added.borrow().iter())
                .filter(|uuid| !displays.iter().any(|d| d.display_uuid == **uuid))
                .map(|uuid| (uuid.clone(), false))
                .collect();
            saved.sort();
            saved.dedup();
            let title = |(uuid, _): &(String, bool)| {
                display_name(&displays, uuid).unwrap_or_else(|| {
                    format!(
                        "Display {}",
                        uuid.get(..8).map_or(uuid.clone(), |id| format!("{id}…"))
                    )
                })
            };
            self.popup.set_sections([
                choices.iter().map(title).collect::<Vec<_>>(),
                saved.iter().map(title).collect(),
                vec!["Add Display…".into()],
            ]);
            drop(displays);
            choices.extend(saved);
            for (index, (uuid, _)) in choices.iter().enumerate() {
                self.popup
                    .set_item_badge(index, has_overrides(source, uuid).then_some("Customized"));
            }
            let current = self
                .selected
                .borrow()
                .clone()
                .filter(|uuid| choices.iter().any(|c| c.0 == *uuid));
            let current = current.or_else(|| choices.first().map(|c| c.0.clone()));
            *self.choices.borrow_mut() = choices;
            self.show(current);
        }

        fn show(&self, uuid: Option<String>) {
            let Some(model) = self.model.upgrade() else { return };
            if *self.selected.borrow() != uuid
                && !super::layouts::finish_editing(self.host.ns_view())
            {
                return self.select_current();
            }
            self.host.set_hidden(uuid.is_none());
            *self.selected.borrow_mut() = uuid.clone();
            self.select_current();
            let Some(uuid) = uuid else {
                self.status.set_text(
                    "No displays are connected. Add one by its UUID to prepare its settings.",
                );
                return self.status.set_hidden(false);
            };
            let connected =
                self.choices.borrow().iter().any(|(id, connected)| *id == uuid && *connected);
            self.status
                .set_text("Not connected. These settings apply when this display connects.");
            self.status.set_hidden(connected);
            let mut pages = self.pages.borrow_mut();
            let page = pages
                .entry(uuid.clone())
                .or_insert_with(|| display_options(self.ui, &model, uuid));
            page.synchronize(&model);
            self.host.set_cached_page(page.view.clone());
        }

        /// Point the popup back at the shown display, such as after Add Display….
        fn select_current(&self) {
            let selected = self.selected.borrow();
            if let Some(index) =
                self.choices.borrow().iter().position(|c| Some(&c.0) == selected.as_ref())
            {
                self.popup.set_selected(index);
            }
        }

        fn add(&self) {
            let uuid = self.uuid.get_value().trim().to_owned();
            let Some(model) = self.model.upgrade() else { return };
            if uuid.is_empty() {
                return;
            }
            if !self.added.borrow().contains(&uuid) {
                self.added.borrow_mut().push(uuid.clone());
            }
            self.uuid.set_value("");
            self.adding.set_hidden(true);
            *self.selected.borrow_mut() = Some(uuid);
            self.refresh(&model.source.borrow());
        }
    }
    let state = Rc::new_cyclic(|weak: &Weak<State>| {
        let owner = weak.clone();
        let popup = Rc::new(Popup::new(&ui).on_change(move |index| {
            let Some(state) = owner.upgrade() else { return };
            let uuid = state.choices.borrow().get(index).map(|choice| choice.0.clone());
            match uuid {
                Some(uuid) => state.show(Some(uuid)),
                // Add Display…: keep showing the current display while a UUID is entered.
                None => {
                    state.select_current();
                    state.adding.set_hidden(false);
                    state.uuid.focus();
                }
            }
        }));
        popup.accessibility_label("Display");
        let uuid = Rc::new(TextField::new(&ui).placeholder("Display UUID"));
        uuid.accessibility_label("Display UUID");
        let owner = weak.clone();
        let add = Button::new(&ui, "Add").push().key_equivalent("\r").on_click(move || {
            if let Some(state) = owner.upgrade() {
                state.add();
            }
        });
        let owner = weak.clone();
        let cancel =
            Button::new(&ui, "Cancel").push().key_equivalent("\u{1b}").on_click(move || {
                if let Some(state) = owner.upgrade() {
                    state.adding.set_hidden(true);
                }
            });
        let adding = Rc::new(
            VStack::new(&ui)
                .spacing(4.0)
                .push(uuid.clone())
                .push(HStack::new(&ui).push(Spacer::new(&ui)).push(cancel).push(add))
                .push({
                    let hint =
                        Caption::new(&ui, "Find a display’s UUID with rift-cli query displays.");
                    hint.ns_text_field().setAlignment(objc2_app_kit::NSTextAlignment::Right);
                    hint
                }),
        );
        adding.set_hidden(true);
        State {
            ui,
            model: Rc::downgrade(model),
            popup,
            host: Rc::new(PageHost::content_sized(&ui)),
            status: {
                let status = Caption::new(&ui, "");
                status.ns_text_field().setAlignment(objc2_app_kit::NSTextAlignment::Right);
                status
            },
            adding,
            uuid,
            choices: RefCell::default(),
            added: RefCell::default(),
            selected: RefCell::default(),
            pages: RefCell::default(),
        }
    });
    let mut f = FormBuilder::new(ui, model);
    let weak = Rc::downgrade(&state);
    f.sync.push(Box::new(move |source| {
        if let Some(state) = weak.upgrade() {
            state.refresh(source);
        }
    }));
    let control = VStack::new(&ui)
        .spacing(6.0)
        .push(HStack::new(&ui).push(Spacer::new(&ui)).push(state.popup.clone()))
        .push(state.adding.clone())
        .push(objc2::Message::retain(state.status.ns_view()));
    let row = SettingsRow::new(&ui, "Display", control).label_baseline(state.popup.ns_view());
    let alignment = cgs::ui::settings::FormAlignment::new(180.0);
    let page = VStack::new(&ui)
        .spacing(10.0)
        .push(Section::form(&ui, "").aligned(&alignment).row(row))
        .push(state.host.clone())
        .keep(state);
    alignment.apply();
    f.finish(page)
}

/// One display’s overrides. Empty fields show the inherited value in gray; entering a
/// value overrides it, and clearing it, or Use Shared, inherits again. Spacing groups
/// and each Scrolling width inherit independently, as the configuration stores them.
fn display_options(ui: Ui, model: &Rc<Model>, uuid: String) -> Page {
    use super::pages::{AXES, EDGES, set_spacing_gap, spacing_gap};
    let mut f = FormBuilder::new(ui, model);
    let alignment = cgs::ui::settings::FormAlignment::new(180.0);
    let mut section = Section::form(&ui, "").aligned(&alignment);
    for outer in [true, false] {
        let names: &[&str] = if outer { &EDGES } else { &AXES };
        let message = Rc::new(ValidationMessage::new(&ui));
        let id = uuid.clone();
        let overridden = move |s: &ConfigSource| {
            s.settings.layout.gaps.per_display.get(&id).is_some_and(|o| {
                if outer {
                    o.outer.is_some()
                } else {
                    o.inner.is_some()
                }
            })
        };
        let fields = names
            .iter()
            .enumerate()
            .map(|(axis, name)| {
                let (get_id, set_id) = (uuid.clone(), uuid.clone());
                let overridden = overridden.clone();
                (
                    *name,
                    inherited_field(
                        &mut f,
                        &format!(
                            "{}, {name}",
                            if outer {
                                "Screen edges"
                            } else {
                                "Between windows"
                            }
                        ),
                        "pt",
                        1.0,
                        Rc::downgrade(&message),
                        move |s| {
                            (
                                overridden(s)
                                    .then(|| spacing_gap(s, Some(&get_id), outer, Some(axis))),
                                spacing_gap(s, None, outer, Some(axis)),
                            )
                        },
                        move |s, value| match value {
                            Some(value) => {
                                set_spacing_gap(s, Some(&set_id), outer, Some(axis), value)
                            }
                            None => clear_gaps(s, &set_id, outer),
                        },
                    ),
                )
            })
            .collect();
        let id = uuid.clone();
        section = section.row(override_group(
            &mut f,
            (
                if outer {
                    "Screen edges"
                } else {
                    "Between windows"
                },
                "Shared settings",
                "Use Shared",
            ),
            "pt",
            fields,
            message,
            overridden,
            move |s| clear_gaps(s, &id, outer),
        ));
    }
    let orientation_get = uuid.clone();
    let orientation_set = uuid.clone();
    let orientation = f.inherited_popup(
        "Scrolling orientation",
        vec![
            ("Auto", ScrollingOrientation::Auto),
            ("Horizontal", ScrollingOrientation::Horizontal),
            ("Vertical", ScrollingOrientation::Vertical),
        ],
        move |s| {
            s.settings
                .layout
                .scrolling
                .per_display
                .get(&orientation_get)
                .and_then(|o| o.orientation)
        },
        |s| s.settings.layout.scrolling.orientation,
        move |s, value| {
            let scrolling = &mut s.settings.layout.scrolling;
            let inherited = scrolling.orientation;
            let override_ = scrolling.per_display.entry(orientation_set.clone()).or_default();
            override_.orientation = value.filter(|v| *v != inherited);
            if override_.orientation.is_none()
                && override_.column_width_ratio.is_none()
                && override_.min_column_width_ratio.is_none()
                && override_.max_column_width_ratio.is_none()
            {
                scrolling.per_display.remove(&orientation_set);
            }
        },
    )
    .tooltip("Auto follows this display's shape: portrait uses vertical, landscape or square horizontal.");
    section = section.row(orientation);
    const WIDTHS: [&str; 3] = ["Default", "Minimum", "Maximum"];
    fn width_mut(o: &mut ScrollingWidthOverride, field: usize) -> &mut Option<f64> {
        match field {
            0 => &mut o.column_width_ratio,
            1 => &mut o.min_column_width_ratio,
            _ => &mut o.max_column_width_ratio,
        }
    }
    fn inherited_width(s: &ScrollingLayoutSettings, field: usize) -> f64 {
        [
            s.column_width_ratio,
            s.min_column_width_ratio,
            s.max_column_width_ratio,
        ][field]
    }
    let message = Rc::new(ValidationMessage::new(&ui));
    let fields = (0..3)
        .map(|field| {
            let (get_id, set_id) = (uuid.clone(), uuid.clone());
            (
                WIDTHS[field],
                inherited_field(
                    &mut f,
                    &format!("{} column width", WIDTHS[field]),
                    "%",
                    100.0,
                    Rc::downgrade(&message),
                    move |s| {
                        let scrolling = &s.settings.layout.scrolling;
                        let own = scrolling.per_display.get(&get_id).and_then(|o| {
                            [
                                o.column_width_ratio,
                                o.min_column_width_ratio,
                                o.max_column_width_ratio,
                            ][field]
                        });
                        (own, inherited_width(scrolling, field))
                    },
                    move |s, value| {
                        let scrolling = &mut s.settings.layout.scrolling;
                        let inherited = inherited_width(scrolling, field);
                        let o = scrolling.per_display.entry(set_id.clone()).or_default();
                        *width_mut(o, field) = value.filter(|v| (*v - inherited).abs() > 1e-9);
                        if o.orientation.is_none()
                            && (0..3).all(|field| width_mut(o, field).is_none())
                        {
                            scrolling.per_display.remove(&set_id);
                        }
                    },
                ),
            )
        })
        .collect();
    let id = uuid.clone();
    let clear_id = uuid.clone();
    section = section.row(override_group(
        &mut f,
        (
            "Scrolling column widths",
            "the Scrolling layout",
            "Use Layout Widths",
        ),
        "%",
        fields,
        message,
        move |s| s.settings.layout.scrolling.per_display.contains_key(&id),
        move |s| {
            let scrolling = &mut s.settings.layout.scrolling;
            let empty = match scrolling.per_display.get_mut(&clear_id) {
                Some(override_) => {
                    override_.column_width_ratio = None;
                    override_.min_column_width_ratio = None;
                    override_.max_column_width_ratio = None;
                    override_.orientation.is_none()
                }
                None => false,
            };
            if empty {
                scrolling.per_display.remove(&clear_id);
            }
        },
    ));
    let preview = super::pages::gap_preview(ui, &mut f, Some(uuid.clone()), super::pages::PREVIEW);
    let page = VStack::new(&ui)
        .spacing(10.0)
        .push(super::pages::stage(&ui, preview, None))
        .push(section)
        .push(Caption::new(
            &ui,
            "Empty fields inherit. Enter a value to customize it for this display.",
        ));
    alignment.apply();
    f.finish(page)
}

fn clear_gaps(s: &mut ConfigSource, uuid: &str, outer: bool) {
    let gaps = &mut s.settings.layout.gaps;
    if let Some(o) = gaps.per_display.get_mut(uuid) {
        if outer {
            o.outer = None
        } else {
            o.inner = None
        }
        if o.outer.is_none() && o.inner.is_none() {
            gaps.per_display.remove(uuid);
        }
    }
}

/// Labelled fields in one row, captioned beneath like an inspector, with a Use Shared
/// button while the group is overridden.
fn override_group(
    f: &mut FormBuilder,
    (title, source, revert): (&str, &str, &str),
    unit: &str,
    fields: Vec<(&str, Rc<NumberField>)>,
    message: Rc<ValidationMessage>,
    overridden: impl Fn(&ConfigSource) -> bool + Clone + 'static,
    clear: impl Fn(&mut ConfigSource) + Send + Clone + 'static,
) -> SettingsRow {
    let ui = f.ui;
    let model = f.model.clone();
    let error = Rc::downgrade(&message);
    let reset = Rc::new(
        Button::new(&ui, "")
            .symbol("arrow.uturn.backward.circle.fill")
            .borderless()
            .on_click(move || {
                let clear = clear.clone();
                let edit = move |s: &mut ConfigSource| {
                    clear(s);
                    Ok(())
                };
                Model::submit(&model, Box::new(edit), error.clone());
            }),
    );
    reset
        .ns_button()
        .setContentTintColor(Some(&objc2_app_kit::NSColor::secondaryLabelColor()));
    reset.accessibility_label(&format!("{revert} for {}", title.to_lowercase()));
    reset.tooltip(&format!("{revert}: follow {source} again on this display"));
    // Under the label, whether this display follows the shared values or its own.
    let status = Rc::new(Caption::single_line(&ui, ""));
    let first = objc2::Message::retain(fields[0].1.ns_text_field());
    let weak_reset = Rc::downgrade(&reset);
    let source = source.to_owned();
    f.sync_when(&status, overridden, move |status, custom| {
        status.set_text(&if *custom {
            "Custom for this display".to_owned()
        } else {
            format!("From {source}")
        });
        if let Some(reset) = weak_reset.upgrade() {
            reset.set_hidden(!custom);
        }
    });
    let control = cgs::ui::controls::number_field_group(&ui, unit, fields).push(reset);
    f.row(title, control, message).description_view(status).label_baseline(&first)
}

/// A numeric field showing `get`’s inherited value (second) as a placeholder unless it’s
/// overridden (first). Values are shown multiplied by `scale`.
fn inherited_field(
    f: &mut FormBuilder,
    name: &str,
    unit: &str,
    scale: f64,
    error: Weak<ValidationMessage>,
    get: impl Fn(&ConfigSource) -> (Option<f64>, f64) + 'static,
    set: impl Fn(&mut ConfigSource, Option<f64>) + Send + Clone + 'static,
) -> Rc<NumberField> {
    let get = Rc::new(get);
    let current = get.clone();
    let change = f.assign(move |s| current(s).0, set, error);
    let input = Rc::new(
        NumberField::new(&f.ui).on_change_optional(move |value| change(value.map(|v| v / scale))),
    );
    // Assistive apps read an empty field’s placeholder: the inherited value.
    input.accessibility_label(name);
    input.tooltip(&format!("In {unit}. Leave empty to inherit."));
    f.sync_when(
        &input,
        move |s| get(s),
        move |input, values| match *values {
            (Some(value), _) => input.set_value(value * scale),
            // At most two decimals, without float noise.
            (None, inherited) => {
                input.set_inherited(&super::pages::percentage_text(inherited * scale / 100.0))
            }
        },
    );
    input
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::config::ConfigDocument;

    #[test]
    fn workspace_edits_preserve_named_rule_and_file_style() {
        let mut repeated = ConfigDocument::parse(
            r#"[settings]
[keys]
[virtual_workspaces]
workspace_names = ["Dev"]
workspace_rules = [
    # first
    {workspace="Dev", layout="stack", display="right"},
    # second
    { workspace = "Dev", display = "right" },
    {workspace="Dev", layout="stack"},
]
"#,
        )
        .unwrap();
        repeated.update(|s| set_workspace_layout(s, 0, None)).unwrap();
        assert!(repeated.to_string().contains("# first\n    {workspace="));
        assert!(repeated.to_string().contains("# second\n    { workspace ="));
        assert!(repeated.to_string().find("# first") < repeated.to_string().find("# second"));
        let mut document = ConfigDocument::parse(
            r#"[settings]
[keys]
[virtual_workspaces]
workspace_names = ["a", "b", "c", "d"]
workspace_rules = [
    # layout
    {workspace = "d", layout = "stack"},
    { workspace = 3, layout = "stack", display = "right" },
    # pinned
    { workspace = "d", display = "portrait" },
]
"#,
        )
        .unwrap();
        document.update(|s| set_workspace_layout(s, 3, Some(LayoutMode::Bsp))).unwrap();
        document.update(|s| set_workspace_display(s, 3, vec!["laptop".into()])).unwrap();
        let rules = document.source().unwrap().virtual_workspaces.workspace_rules;
        assert_eq!(rules.len(), 3);
        assert_eq!(rules[0].workspace, WorkspaceSelector::Name("d".into()));
        assert_eq!(rules[0].layout, Some(LayoutMode::Stack));
        assert_eq!(rules[1].workspace, WorkspaceSelector::Index(3));
        assert_eq!(rules[1].layout, Some(LayoutMode::Bsp));
        assert_eq!(rules[1].display, Some(vec!["right".into()]));
        assert_eq!(rules[2].display, Some(vec!["laptop".into()]));
        assert!(document.to_string().contains("\n    { workspace = \"d\""));
        assert_eq!(document.to_string().matches("# pinned").count(), 1);
        assert_eq!(document.to_string().matches("# layout").count(), 1);
        let unchanged = document.to_string();
        document.update(|s| set_workspace_display(s, 3, vec!["laptop".into()])).unwrap();
        assert_eq!(document.to_string(), unchanged);
        document.update(|s| set_workspace_layout(s, 3, None)).unwrap();
        assert_eq!(
            document.source().unwrap().virtual_workspaces.workspace_rules[0].display,
            Some(vec!["right".into()])
        );
        assert_eq!(workspace_layout(&document.source().unwrap(), 3), None);
        document.update(|s| set_workspace_display(s, 3, vec![])).unwrap();
        assert!(document.source().unwrap().virtual_workspaces.workspace_rules.is_empty());
    }
}
