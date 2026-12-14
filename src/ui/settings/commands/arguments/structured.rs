//! The multi-field command forms bind native controls to typed argument values.
use std::num::NonZeroU32;
use std::path::PathBuf;

use cgs::ui::settings::{CommandForm, FormEdit, FormField, FormValue};
use rift_protocol::{RestoreScope, RestoreSource, WindowId};

use super::*;

type Edit<T> = Box<dyn Fn(&mut T, FormEdit) -> Option<()>>;

struct Form<T> {
    state: T,
    fields: Vec<FormField>,
    edits: Vec<Edit<T>>,
}

impl<T: 'static> Form<T> {
    fn new(state: T) -> Self {
        Self {
            state,
            fields: Vec::new(),
            edits: Vec::new(),
        }
    }

    fn field(
        &mut self,
        label: &str,
        value: FormValue,
        edit: impl Fn(&mut T, FormEdit) -> Option<()> + 'static,
    ) {
        self.fields.push(FormField { label: label.into(), value });
        self.edits.push(Box::new(edit));
    }

    fn text(
        &mut self,
        label: &str,
        control: FormValue,
        edit: impl Fn(&mut T, String) -> Option<()> + 'static,
    ) {
        self.field(label, control, move |state, event| {
            let FormEdit::Text(value) = event else { return None };
            edit(state, value)
        });
    }

    fn path(&mut self, get: fn(&mut T) -> &mut PathBuf) -> Option<()> {
        let path = get(&mut self.state).to_str()?.to_owned();
        self.text("File", FormValue::Path(path), move |state, value| {
            *get(state) = value.into();
            Some(())
        });
        Some(())
    }

    fn system_window(&mut self, get: fn(&mut T) -> &mut Option<u32>) {
        let value = get(&mut self.state).map(|id| id.to_string()).unwrap_or_default();
        self.text(
            "System window ID",
            FormValue::Text {
                value,
                placeholder: "Automatic".into(),
            },
            move |state, value| {
                let value = value.trim();
                *get(state) = if value.is_empty() {
                    None
                } else {
                    Some(value.parse().ok()?)
                };
                Some(())
            },
        );
    }

    fn window(&mut self, labels: [&str; 2], get: fn(&mut T) -> &mut WindowId) {
        let id = *get(&mut self.state);
        let field = |value| FormValue::Text {
            value,
            placeholder: String::new(),
        };
        self.text(labels[0], field(id.pid.to_string()), move |state, value| {
            get(state).pid = value.trim().parse().ok()?;
            Some(())
        });
        self.text(labels[1], field(id.idx.to_string()), move |state, value| {
            get(state).idx = value.trim().parse::<NonZeroU32>().ok()?.get();
            Some(())
        });
    }

    fn boolean(&mut self, label: &str, get: fn(&mut T) -> &mut bool) {
        let value = *get(&mut self.state);
        self.field(label, FormValue::Boolean(value), move |state, edit| {
            let FormEdit::Boolean(value) = edit else { return None };
            *get(state) = value;
            Some(())
        });
    }

    fn choice<V: Clone + PartialEq + 'static>(
        &mut self,
        label: &str,
        get: fn(&mut T) -> &mut V,
        mut items: Vec<(String, V)>,
        fallback: impl FnOnce(&V) -> String,
    ) {
        let current = get(&mut self.state);
        let selected = items.iter().position(|(_, value)| value == current).unwrap_or_else(|| {
            items.push((fallback(current), current.clone()));
            items.len() - 1
        });
        let (labels, values): (Vec<_>, Vec<_>) = items.into_iter().unzip();
        self.field(
            label,
            FormValue::Choice { labels, selected },
            move |state, edit| {
                let FormEdit::Choice(index) = edit else { return None };
                *get(state) = values.get(index)?.clone();
                Some(())
            },
        );
    }

    fn display(&mut self, model: &Model, get: fn(&mut T) -> &mut DisplaySelector) {
        let displays = model.env.displays.borrow();
        let mut items = directions(true);
        items.extend(displays.iter().map(|display| {
            let target = DisplaySelector::Uuid(display.display_uuid.clone());
            (display_name(&target, std::slice::from_ref(display)), target)
        }));
        self.choice("Display", get, items, |target| display_name(target, &displays));
    }

    fn finish(
        self,
        ui: Ui,
        draft: bool,
        set: Setter,
        error: Weak<ValidationMessage>,
        command: impl Fn(&T) -> WmCommand + 'static,
    ) -> Box<dyn NativeView> {
        let state = RefCell::new(self.state);
        let labels: Vec<_> = self.fields.iter().map(|field| field.label.clone()).collect();
        let invalid = RefCell::new(vec![false; labels.len()]);
        Box::new(CommandForm::new(&ui, self.fields, draft, move |index, edit| {
            let mut state = state.borrow_mut();
            let mut invalid = invalid.borrow_mut();
            invalid[index] = (self.edits[index])(&mut state, edit).is_none();
            if let Some(label) =
                invalid.iter().zip(&labels).find_map(|(bad, label)| bad.then_some(label))
            {
                report(&error, &Err(format!("Enter a valid value for {label}.")));
            } else {
                let updated = command(&state);
                drop(invalid);
                drop(state);
                report(&error, &Ok(()));
                set(updated);
            }
        }))
    }
}

pub(super) fn editor(
    ui: Ui,
    model: &Model,
    command: &WmCommand,
    draft: bool,
    set: Setter,
    error: Weak<ValidationMessage>,
) -> Option<Box<dyn NativeView>> {
    let form = match command {
        WmCommand::ReactorCommand(Command::Layout(command)) => match command {
            L::NextWorkspace(skip) | L::PrevWorkspace(skip) => {
                let next = matches!(command, L::NextWorkspace(_));
                let mut form = Form::new(*skip);
                form.choice(
                    "0",
                    |skip| skip,
                    vec![
                        ("Default".into(), None),
                        ("Enabled".into(), Some(true)),
                        ("Disabled".into(), Some(false)),
                    ],
                    |_| unreachable!(),
                );
                form.finish(ui, draft, set, error, move |skip| {
                    layout(if next {
                        L::NextWorkspace(*skip)
                    } else {
                        L::PrevWorkspace(*skip)
                    })
                })
            }
            L::SetWorkspaceLayout { workspace, mode } => {
                let mut form = Form::new((*workspace, *mode));
                let mut items = vec![("Current workspace".into(), None)];
                let source = model.source.borrow();
                items.extend(
                    workspace_choices(&source)
                        .enumerate()
                        .map(|(index, (label, _))| (label, Some(index))),
                );
                form.choice(
                    "Workspace",
                    |(workspace, _)| workspace,
                    items,
                    |index| index.unwrap().to_string(),
                );
                form.choice(
                    "Mode",
                    |(_, mode)| mode,
                    super::super::super::pages::layouts()
                        .iter()
                        .map(|(label, mode)| (label.to_string(), *mode))
                        .collect(),
                    |_| unreachable!(),
                );
                form.finish(ui, draft, set, error, |&(workspace, mode)| {
                    layout(L::SetWorkspaceLayout { workspace, mode })
                })
            }
            L::MoveWindowToWorkspace { workspace, follow, window_id } => {
                let mut form = Form::new((workspace.clone(), *follow, *window_id));
                let source = model.source.borrow();
                let named = matches!(workspace, WorkspaceSelector::Name(_));
                let items = workspace_choices(&source)
                    .enumerate()
                    .map(|(index, (label, name))| {
                        (
                            label,
                            if named {
                                WorkspaceSelector::Name(name)
                            } else {
                                WorkspaceSelector::Index(index)
                            },
                        )
                    })
                    .collect();
                form.choice(
                    "Workspace",
                    |(workspace, _, _)| workspace,
                    items,
                    |workspace| match workspace {
                        WorkspaceSelector::Index(index) => index.to_string(),
                        WorkspaceSelector::Name(name) => name.clone(),
                    },
                );
                form.boolean("Follow", |(_, follow, _)| follow);
                form.system_window(|(_, _, id)| id);
                form.finish(ui, draft, set, error, |(workspace, follow, window_id)| {
                    layout(L::MoveWindowToWorkspace {
                        workspace: workspace.clone(),
                        follow: *follow,
                        window_id: *window_id,
                    })
                })
            }
            L::SwapWindows(first, second) | L::MoveStackTab { window: first, target: second } => {
                let swap = matches!(command, L::SwapWindows(..));
                let mut form = Form::new((*first, *second));
                let (first_labels, second_labels) = if swap {
                    (["Window 1 process ID", "Window 1 index"], [
                        "Window 2 process ID",
                        "Window 2 index",
                    ])
                } else {
                    (["Process ID", "Window index"], [
                        "Target process ID",
                        "Target index",
                    ])
                };
                form.window(first_labels, |(first, _)| first);
                form.window(second_labels, |(_, second)| second);
                form.finish(ui, draft, set, error, move |&(first, second)| {
                    layout(if swap {
                        L::SwapWindows(first, second)
                    } else {
                        L::MoveStackTab { window: first, target: second }
                    })
                })
            }
            _ => return None,
        },
        WmCommand::ReactorCommand(Command::Reactor(command)) => match command {
            R::SaveLayout { path } => {
                let mut form = Form::new(path.clone());
                form.path(|path| path)?;
                form.finish(ui, draft, set, error, |path| {
                    reactor(R::SaveLayout { path: path.clone() })
                })
            }
            R::RestoreLayout { path, scope, source } => {
                let mut form = Form::new((path.clone(), *scope, *source));
                form.path(|(path, _, _)| path)?;
                form.choice(
                    "Apply to",
                    |(_, scope, _)| scope,
                    choices(RestoreScope::CONFIG_CHOICES, RestoreScope::from_config_choice),
                    |_| unreachable!(),
                );
                form.choice(
                    "Restore from",
                    |(_, _, source)| source,
                    choices(RestoreSource::CONFIG_CHOICES, RestoreSource::from_config_choice),
                    |_| unreachable!(),
                );
                form.finish(ui, draft, set, error, |(path, scope, source)| {
                    reactor(R::RestoreLayout {
                        path: path.clone(),
                        scope: *scope,
                        source: *source,
                    })
                })
            }
            R::FocusWindow { window_id, window_server_id } => {
                let mut form = Form::new((*window_id, *window_server_id));
                form.window(["Process ID", "Window index"], |(id, _)| id);
                form.system_window(|(_, server)| server);
                form.finish(ui, draft, set, error, |&(window_id, window_server_id)| {
                    reactor(R::FocusWindow { window_id, window_server_id })
                })
            }
            R::CloseWindow { window_server_id } => {
                let mut form = Form::new(*window_server_id);
                form.system_window(|server| server);
                form.finish(ui, draft, set, error, |&window_server_id| {
                    reactor(R::CloseWindow { window_server_id })
                })
            }
            R::MoveWindowToDisplay { selector, window_id } => {
                let mut form = Form::new((selector.clone(), *window_id));
                form.display(model, |(selector, _)| selector);
                form.system_window(|(_, id)| id);
                form.finish(ui, draft, set, error, |(selector, window_id)| {
                    reactor(R::MoveWindowToDisplay {
                        selector: selector.clone(),
                        window_id: *window_id,
                    })
                })
            }
            R::MoveWorkspaceToDisplay { selector, wrap_around } => {
                let mut form = Form::new((selector.clone(), *wrap_around));
                form.display(model, |(selector, _)| selector);
                form.boolean("Wrap around", |(_, wrap)| wrap);
                form.finish(ui, draft, set, error, |(selector, wrap_around)| {
                    reactor(R::MoveWorkspaceToDisplay {
                        selector: selector.clone(),
                        wrap_around: *wrap_around,
                    })
                })
            }
            _ => return None,
        },
        _ => return None,
    };
    Some(form)
}

fn workspace_choices(source: &ConfigSource) -> impl Iterator<Item = (String, String)> + '_ {
    (0..source.virtual_workspaces.default_workspace_count).map(|index| {
        let name = source.virtual_workspaces.workspace_name(index);
        (format!("{} · {name}", index + 1), name)
    })
}

fn choices<T>(metadata: &[(&str, &str)], value: impl Fn(usize) -> Option<T>) -> Vec<(String, T)> {
    metadata
        .iter()
        .enumerate()
        .filter_map(|(index, (label, _))| Some((label.to_string(), value(index)?)))
        .collect()
}
