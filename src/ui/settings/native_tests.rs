use cgs::ui::controls::SheetActions;
use cgs::ui::layout::VStack;
use cgs::ui::settings::Section;
use cgs::ui::text::SectionTitle;
use cgs::ui::view::NativeView;
use cgs::ui::{CGPoint, CGRect, CGSize, Insets, Ui};
use objc2::Message;
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::{
    NSAccessibility, NSApplication, NSButton, NSControl, NSImageView, NSPopUpButton, NSScrollView,
    NSScrollerStyle, NSSegmentedControl, NSSlider, NSSwitch, NSTableView, NSView,
};
use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::sys::updates::{Progress, Release};

fn find<T: objc2::DowncastTarget + 'static>(view: &NSView) -> Option<Retained<T>> {
    find_where(view, &|_| true)
}

fn find_where<T: objc2::DowncastTarget + 'static>(
    view: &NSView,
    matches: &impl Fn(&T) -> bool,
) -> Option<Retained<T>> {
    if let Some(value) = view.downcast_ref::<T>()
        && matches(value)
    {
        return Some(value.retain());
    }
    view.subviews().iter().find_map(|child| find_where(&child, matches))
}

fn action(view: &NSView, title: &str) -> Option<Retained<NSButton>> {
    find_where(view, &|button: &NSButton| {
        button.accessibilityLabel().is_some_and(|label| label.to_string() == title)
    })
}

fn in_rows<T>(table: &NSTableView, find: impl Fn(&NSView) -> Option<T>) -> Option<T> {
    (0..table.numberOfRows()).find_map(|row| {
        let cell = table.viewAtColumn_row_makeIfNecessary(0, row, true)?;
        find(&cell)
    })
}

/// Visible instances only: cached pages stay mounted but hidden.
fn count<T: objc2::DowncastTarget + 'static>(view: &NSView) -> usize {
    if view.isHidden() {
        return 0;
    }
    usize::from(view.downcast_ref::<T>().is_some())
        + view.subviews().iter().map(|child| count::<T>(&child)).sum::<usize>()
}

fn named<T: objc2::DowncastTarget + 'static>(view: &NSView, title: &str) -> Option<Retained<T>> {
    if view.isHidden() {
        return None;
    }
    if view.accessibilityLabel().is_some_and(|label| label.to_string() == title)
        && let Some(value) = view.downcast_ref::<T>()
    {
        return Some(value.retain());
    }
    if let Some(table) = view.downcast_ref::<NSTableView>()
        && let Some(value) = in_rows(table, |cell| named(cell, title))
    {
        return Some(value);
    }
    view.subviews().iter().find_map(|child| named(&child, title))
}
fn navigation_row(table: &NSTableView, title: &str) -> usize {
    (0..table.numberOfRows())
        .find(|&row| {
            table
                .viewAtColumn_row_makeIfNecessary(0, row, true)
                .and_then(|view| find::<objc2_app_kit::NSTextField>(&view))
                .is_some_and(|field| field.stringValue().to_string() == title)
        })
        .unwrap_or_else(|| panic!("missing settings destination: {title}")) as usize
}

/// A layout tile, whose accessible name is its title, plus “, default” on the default.
fn tile(view: &NSView, title: &str) -> Option<Retained<NSButton>> {
    named::<NSButton>(view, title).or_else(|| named::<NSButton>(view, &format!("{title}, default")))
}

/// Choose `index` in a native popup as a click would.
fn choose(popup: &NSPopUpButton, index: isize) {
    popup.selectItemAtIndex(index);
    click(popup);
}

/// Send a control’s action, as a click would. Never scrolls it into view.
fn click(control: &NSControl) {
    assert!(unsafe { control.sendAction_to(control.action(), control.target().as_deref()) });
}

/// Whether a visible label reads `text`.
fn shows(view: &NSView, text: &str) -> bool {
    find_where(view, &|field: &objc2_app_kit::NSTextField| {
        field.stringValue().to_string() == text && !field.isHiddenOrHasHiddenAncestor()
    })
    .is_some()
}

fn select_row(table: &NSTableView, row: usize) {
    let row = objc2_foundation::NSIndexSet::indexSetWithIndex(row);
    table.selectRowIndexes_byExtendingSelection(&row, false);
}

fn open_settings(ui: Ui, source: ConfigSource) -> (Settings, UnboundedReceiver<Request>) {
    let (requests, pending) = tokio::sync::mpsc::unbounded_channel();
    let path = "/tmp/native-settings-test.toml".into();
    let settings = Settings::new(ui, source, path, vec![], vec![], requests, || {});
    (settings, pending)
}

fn root_window(settings: &Settings) -> Retained<NSView> {
    settings.window.ns_window().contentView().unwrap()
}

/// The content of the sheet open over the Settings window.
fn sheet_view(settings: &Settings) -> Retained<NSView> {
    let sheet = settings.model().sheet.borrow();
    sheet.as_ref().unwrap().ns_window().contentView().unwrap()
}

fn editable(view: &NSView) -> Option<Retained<objc2_app_kit::NSTextField>> {
    find_where(view, &|field: &objc2_app_kit::NSTextField| field.isEditable())
}
fn change_text(field: &objc2_app_kit::NSTextField, text: &str) {
    field.setStringValue(&objc2_foundation::NSString::from_str(text));
    unsafe {
        let note = objc2_foundation::NSNotification::notificationWithName_object(
            &objc2_foundation::NSString::from_str("NSControlTextDidChangeNotification"),
            Some(field),
        );
        let _: () = objc2::msg_send![&*field.delegate().unwrap(), controlTextDidChange: &*note];
    }
}

fn hover_shortcut_action(button: &NSView, hovered: bool) {
    use objc2_app_kit::{NSEvent, NSEventModifierFlags, NSEventType};
    let kind = if hovered {
        NSEventType::MouseEntered
    } else {
        NSEventType::MouseExited
    };
    let event = unsafe {
        NSEvent::enterExitEventWithType_location_modifierFlags_timestamp_windowNumber_context_eventNumber_trackingNumber_userData(
            kind, CGPoint::ZERO, NSEventModifierFlags::empty(), 0., 0, None, 0, 0, std::ptr::null_mut(),
        )
    }.unwrap();
    if hovered {
        button.mouseEntered(&event);
    } else {
        button.mouseExited(&event);
    }
}

fn press(button: &NSControl, code: u16, key: &str, flags: objc2_app_kit::NSEventModifierFlags) {
    let key = objc2_foundation::NSString::from_str(key);
    button.keyDown(&objc2_app_kit::NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
            objc2_app_kit::NSEventType::KeyDown, CGPoint::ZERO, flags, 0.0, 0, None, &key, &key, false, code,
        ).unwrap());
}

fn apply_edit(request: Request, source: &mut ConfigSource) -> Finish {
    let Action::Edit(edit) = request.action else {
        panic!("expected a settings edit")
    };
    edit(source).unwrap();
    request.finish
}

pub fn run_overview(ui: Ui) {
    let none = objc2_app_kit::NSEventModifierFlags::empty();
    use crate::common::config::OverviewCommand;

    let mut source = source();
    source.settings.ui.mission_control.enabled = true;
    source.settings.ui.mission_control.fade_enabled = true;
    let (settings, mut pending) = open_settings(ui, source.clone());
    let capturing = Rc::new(Cell::new(false));
    let lease = capturing.clone();
    settings.set_shortcut_capture(move |recording| {
        assert_ne!(lease.replace(recording), recording);
        Ok(())
    });
    settings.router.navigate(Category::Overview);
    let root = root_window(&settings);
    let button = |label| named::<NSButton>(&root, label).expect(label);
    let apply = |source: &mut ConfigSource, pending: &mut UnboundedReceiver<Request>| {
        let finish = apply_edit(pending.try_recv().unwrap(), source);
        settings.synchronize(source.clone());
        finish(Ok(()));
    };

    let recorder = button("Change Zoom In shortcut");
    click(&recorder);
    press(&recorder, 3, "f", none);
    assert!(capturing.get(), "a conflict keeps recording active");
    assert!(pending.try_recv().is_err());
    press(&recorder, 53, "", none);
    assert!(!capturing.get());
    assert_eq!(recorder.title().to_string(), "⌘=");

    click(&button("Add a shortcut for Fit Current Workspace"));
    let add = button("Add Fit Current Workspace shortcut");
    assert!(capturing.get());
    press(&add, 118, "", none);
    assert!(!capturing.get());
    assert!(
        add.isHiddenOrHasHiddenAncestor(),
        "the add field closes after recording"
    );
    apply(&mut source, &mut pending);
    assert_eq!(
        source.settings.ui.mission_control.keymap().get("F4"),
        Some(&OverviewCommand::FitWorkspace)
    );

    assert!(named::<NSButton>(&root, "Clear shortcut").is_none());
    click(&button("Change Fit Current Workspace shortcut"));
    let remove = button("Clear shortcut");
    click(&remove);
    assert!(!capturing.get());
    assert!(named::<NSButton>(&root, "Clear shortcut").is_none());
    apply(&mut source, &mut pending);
    assert_eq!(source.settings.ui.mission_control.keymap().get("F"), None);
    assert_eq!(
        source.settings.ui.mission_control.keymap().get("F4"),
        Some(&OverviewCommand::FitWorkspace)
    );

    let toolbar = named::<NSSwitch>(&root, "Hide toolbar").unwrap();
    toolbar.setState(1);
    click(&toolbar);
    apply(&mut source, &mut pending);
    assert!(source.settings.ui.mission_control.hide_toolbar);

    use crate::common::config::OverviewInitialZoom::*;
    use crate::common::config::OverviewWindowLayout;
    let popup = |label| named::<NSPopUpButton>(&root, label).expect(label);
    let zoom = || named::<NSSlider>(&root, "Starting zoom");
    choose(&popup("Window layout"), 1);
    apply(&mut source, &mut pending);
    assert_eq!(
        source.settings.ui.mission_control.window_layout,
        OverviewWindowLayout::Spread
    );
    let slider = zoom().unwrap();
    slider.setDoubleValue(65.0);
    click(&slider);
    apply(&mut source, &mut pending);
    assert_eq!(source.settings.ui.mission_control.initial_zoom, Zoom(0.65));
    // Returning from a fit restores the fixed zoom.
    for (index, expected) in [(1, FitWorkspace), (2, FitAllWorkspaces), (0, Zoom(0.65))] {
        choose(&popup("Starting zoom"), index);
        apply(&mut source, &mut pending);
        assert_eq!(source.settings.ui.mission_control.initial_zoom, expected);
        assert_eq!(zoom().is_some(), index == 0);
    }

    let duration = source.settings.ui.mission_control.fade_duration_ms;
    let stepper = named::<objc2_app_kit::NSStepper>(&root, "Animation duration").unwrap();
    stepper.setDoubleValue(1.0);
    click(&stepper);
    apply(&mut source, &mut pending);
    assert_eq!(
        source.settings.ui.mission_control.fade_duration_ms,
        duration + 1.0
    );
}

pub fn run(ui: Ui) {
    let (model, host) = autoreleasepool(|_| {
        let mut source = source();
        source.settings.layout.base.window_insertion_point =
            Some(crate::common::config::WindowInsertionPoint::NextToSelection);
        let (settings, mut pending) = open_settings(ui, source);
        // An acknowledged source is stale while either of these edits is outstanding.
        // A quick return to the original value must still reach the session queue.
        let builder = FormBuilder::new(ui, settings.model());
        let change = builder.assign(
            |s| s.settings.animate,
            |s, value| s.settings.animate = value,
            Weak::new(),
        );
        let original = settings.model().source.borrow().settings.animate;
        change(!original);
        change(original);
        let first = pending.try_recv().expect("first assignment");
        let last = pending.try_recv().expect("return to original must not be discarded");
        assert!(Rc::ptr_eq(
            first.control.as_ref().unwrap(),
            last.control.as_ref().unwrap()
        ));
        let mut edited = settings.model().source.borrow().as_ref().clone();
        for request in [first, last] {
            let finish = apply_edit(request, &mut edited);
            finish(Ok(()));
        }
        assert_eq!(edited.settings.animate, original);

        let root = settings.window.ns_window().contentView().unwrap();
        assert!(
            settings.router.layouts.get().is_none(),
            "startup does not construct the Layouts workspace"
        );
        late_runtime_populates_picker(&settings, &mut pending);
        let search = find_where(&root, &|field: &objc2_app_kit::NSSearchField| {
            !field.isHiddenOrHasHiddenAncestor()
                && field.placeholderString().is_some_and(|text| text.to_string() == "Search")
        })
        .expect("visible sidebar search");
        change_text(&search, "focus follows pointer");
        assert!(
            named::<NSTableView>(&root, "Settings categories").is_none(),
            "search replaces the sidebar"
        );
        change_text(&search, "   ");
        assert!(
            named::<NSTableView>(&root, "Settings categories").is_some(),
            "clearing search restores navigation"
        );
        change_text(&search, "this setting does not exist");
        assert!(named::<NSTableView>(&root, "Settings categories").is_none());
        change_text(&search, "gaps");
        assert!(
            named::<NSTableView>(&root, "Settings categories").is_none(),
            "search works after an empty result"
        );
        change_text(&search, "");
        let sidebar = named::<NSTableView>(&root, "Settings categories").unwrap();
        select_row(&sidebar, navigation_row(&sidebar, "Layouts"));
        let toolbar = settings.window.toolbar().ns_toolbar();
        let items = toolbar.items();
        let arrows_index = items
            .iter()
            .position(|item| item.itemIdentifier().to_string() == "cgs.history")
            .unwrap();
        let title_index = items
            .iter()
            .position(|item| item.itemIdentifier().to_string() == "cgs.page-title")
            .unwrap();
        assert!(
            arrows_index < title_index,
            "history arrows precede the page title"
        );
        let arrows = items
            .objectAtIndex(arrows_index)
            .downcast::<objc2_app_kit::NSToolbarItemGroup>()
            .unwrap();
        let back = arrows.subitems().objectAtIndex(0);
        let forward = arrows.subitems().objectAtIndex(1);
        let press = |item: &objc2_app_kit::NSToolbarItem| {
            assert!(item.isEnabled());
            assert!(unsafe {
                NSApplication::sharedApplication(ui.mtm()).sendAction_to_from(
                    item.action().unwrap(),
                    item.target().as_deref(),
                    Some(item),
                )
            });
        };
        assert!(back.isEnabled());
        assert!(!forward.isEnabled());
        press(&back);
        assert_eq!(settings.router.current(), Category::General);
        assert!(forward.isEnabled());
        press(&forward);
        assert_eq!(settings.router.current(), Category::Layouts);
        // Re-selecting the current destination must not add a duplicate history entry.
        settings.router.navigate(Category::Layouts);
        press(&back);
        assert_eq!(settings.router.current(), Category::General);
        for _ in 0..16 {
            if !back.isEnabled() {
                break;
            }
            press(&back);
        }
        assert!(!back.isEnabled(), "back disables at the start of history");
        assert_eq!(
            settings.router.current(),
            Category::General,
            "history ends at the initial page"
        );
        select_row(&sidebar, navigation_row(&sidebar, "Keyboard"));
        assert_eq!(settings.router.current(), Category::Keyboard);
        assert!(
            !forward.isEnabled(),
            "a new destination replaces the forward branch"
        );
        press(&back);
        assert_eq!(settings.router.current(), Category::General);
        select_row(&sidebar, navigation_row(&sidebar, "General"));
        drop(sidebar);

        settings.router.navigate(Category::Keyboard);
        let keyboard = settings.router.pages.borrow()[Category::Keyboard.index()]
            .as_ref()
            .unwrap()
            .view
            .clone();
        settings.refresh_displays(vec![crate::sys::screen::ScreenInfo {
            id: crate::sys::screen::ScreenId::new(1),
            display_uuid: "test-display".into(),
            name: Some("Test display".into()),
            frame: Default::default(),
            is_builtin: false,
            backing_scale: 1.0,
            space: None,
        }]);
        let visible: Vec<_> = settings
            .router
            .host
            .ns_view()
            .subviews()
            .iter()
            .filter(|view| !view.isHidden())
            .collect();
        assert!(
            visible.len() == 1 && std::ptr::eq(&*visible[0], keyboard.ns_view()),
            "a display change off the layout pages keeps the current page"
        );
        settings.refresh_applications(vec![rift_protocol::ApplicationData {
            pid: 1,
            bundle_id: Some("dev.test.Editor".into()),
            name: "Editor".into(),
            is_frontmost: false,
            window_count: 1,
        }]);
        *settings.router.model.env.installed_applications.borrow_mut() = Some(vec![
            ("Editor".into(), "dev.test.Editor".into()),
            ("Utility".into(), "dev.test.Utility".into()),
        ]);
        settings.router.model.env.rebuild_applications();
        assert_eq!(settings.router.model.env.inventory.borrow().choices.len(), 2);
        assert!(
            settings
                .router
                .model
                .env
                .inventory
                .borrow()
                .choices
                .iter()
                .any(|app| app.search.contains("dev.test.editor"))
        );
        // An open editor holds a draft copy, which must receive later discovery results.
        let draft = settings.router.model.draft();
        *settings.router.model.sheet_model.borrow_mut() = Some(draft.clone());
        settings.set_installed_applications(vec![("Late".into(), "dev.test.Late".into())]);
        assert!(
            draft
                .env
                .inventory
                .borrow()
                .choices
                .iter()
                .any(|app| app.search.contains("dev.test.late")),
            "installed applications reach the open editor"
        );
        settings.refresh_applications(Vec::new());
        assert_eq!(
            draft.env.inventory.borrow().choices.len(),
            1,
            "runtime refresh reaches the open editor"
        );
        settings.router.model.sheet_model.borrow_mut().take();
        // Native visual choices select cached editors without changing persisted settings.
        autoreleasepool(|_| {
            settings.router.navigate(Category::Layouts);
            let before = settings.model().source.borrow().as_ref().clone();
            let root = settings.router.layouts().ns_view();
            assert!(
                named::<NSButton>(root, "Layouts help").is_some(),
                "help sits with the page content, not in the toolbar"
            );
            settings.window.ns_window().setContentSize(CGSize::new(880.0, 660.0));
            root.layoutSubtreeIfNeeded();
            fn instances(view: &NSView) -> usize {
                1 + view.subviews().iter().map(|view| instances(&view)).sum::<usize>()
            }
            let window = settings.window.ns_window();
            let content = window.contentView().unwrap();
            let scroll = find::<NSScrollView>(root).unwrap();
            let original_style = scroll.scrollerStyle();
            for style in [NSScrollerStyle::Legacy, NSScrollerStyle::Overlay] {
                scroll.setScrollerStyle(style);
                for size in [CGSize::new(700.0, 420.0), CGSize::new(760.0, 500.0)] {
                    window.setContentSize(size);
                    content.layoutSubtreeIfNeeded();
                    // Let AppKit clamp the narrow request to the window's minimum width.
                    window.displayIfNeeded();
                    let frame = window.frame();
                    assert_eq!(scroll.scrollerStyle(), style);
                    for (title, _) in pages::layouts().iter().chain(pages::layouts()) {
                        unsafe { tile(root, title).unwrap().performClick(None) };
                        content.layoutSubtreeIfNeeded();
                        window.displayIfNeeded();
                        assert_eq!(
                            window.frame(),
                            frame,
                            "{title} keeps the window frame with {style:?} scroll bars at {size:?}"
                        );
                    }
                }
            }
            scroll.setScrollerStyle(original_style);
            window.setContentSize(CGSize::new(880.0, 660.0));
            content.layoutSubtreeIfNeeded();
            let frame = settings.window.ns_window().frame();
            let mut cached_instances = None;
            for _ in 0..3 {
                for (title, _) in pages::layouts() {
                    let button = tile(root, title).unwrap();
                    unsafe {
                        button.performClick(None);
                    }
                    content.layoutSubtreeIfNeeded();
                    assert_eq!(button.state(), 1);
                    assert_eq!(
                        settings.window.ns_window().frame(),
                        frame,
                        "changing the inspected layout preserves the user’s window size"
                    );
                    assert!(**settings.model().source.borrow() == before);
                    assert!(pending.try_recv().is_err());
                }
                let count = instances(root);
                if let Some(expected) = cached_instances {
                    assert_eq!(count, expected, "switching reuses native views");
                }
                cached_instances = Some(count);
            }
            let spacing = named::<NSButton>(root, "Spacing").unwrap();
            let displays = named::<NSButton>(root, "Display overrides").unwrap();
            assert!(
                named::<NSControl>(root, "Screen edges").is_none(),
                "spacing starts collapsed and lazy"
            );
            root.layoutSubtreeIfNeeded();
            // Labels, the icon, and empty trailing space all hit the native disclosure button.
            let header = unsafe { spacing.superview() }.unwrap();
            for fraction in [0.05, 0.5, 0.95] {
                let rect = header.frame();
                let hit = header
                    .hitTest(cgs::CGPoint::new(
                        rect.origin.x + rect.size.width * fraction,
                        rect.origin.y
                            + spacing.frame().origin.y
                            + spacing.frame().size.height * 0.5,
                    ))
                    .expect("the whole disclosure header is clickable");
                let button = hit.downcast::<NSButton>().expect("native button hit target");
                unsafe {
                    button.performClick(None);
                }
                assert_eq!(spacing.state(), 1);
                unsafe {
                    button.performClick(None);
                }
                assert_eq!(spacing.state(), 0);
            }
            unsafe {
                spacing.performClick(None);
            }
            assert_eq!(
                settings.window.ns_window().frame(),
                frame,
                "expanding spacing preserves window size"
            );
            let gap = named::<NSControl>(root, "Screen edges").unwrap();
            unsafe {
                displays.performClick(None);
            }
            assert_eq!(
                spacing.state(),
                1,
                "disclosures open independently, without jumps"
            );
            assert_eq!(displays.state(), 1);
            assert_eq!(
                settings.window.ns_window().frame(),
                frame,
                "expanding displays preserves window size"
            );
            unsafe {
                spacing.performClick(None);
                displays.performClick(None);
            }
            assert!(
                named::<NSControl>(root, "Screen edges").is_none(),
                "collapsed editors hide"
            );
            unsafe {
                spacing.performClick(None);
            }
            assert!(
                std::ptr::eq(&*gap, &*named::<NSControl>(root, "Screen edges").unwrap()),
                "reopening reuses the editor"
            );
            assert_eq!(displays.state(), 0);
            assert!(**settings.model().source.borrow() == before);
            assert!(
                pending.try_recv().is_err(),
                "expansion never writes configuration"
            );
            for query in ["Master width", "Screen edges", "Display overrides"] {
                let entry =
                    search::results(query).into_iter().find(|entry| entry.title == query).unwrap();
                settings.router.open_search(entry);
                assert!(
                    named::<NSControl>(root, "Master width").is_some(),
                    "shared settings remain separate from the visible layout inspector"
                );
                if query == "Master width" || query == "Screen edges" {
                    let focused = settings.window.ns_window().firstResponder().unwrap();
                    assert_eq!(
                        focused
                            .downcast_ref::<NSControl>()
                            .and_then(|control| control.accessibilityLabel())
                            .map(|label| label.to_string())
                            .as_deref(),
                        Some(query),
                        "search focuses the revealed native control"
                    );
                }
                assert_eq!(settings.router.current(), Category::Layouts);
                let sidebar =
                    named::<NSTableView>(&root_window(&settings), "Settings categories").unwrap();
                assert_eq!(
                    sidebar.selectedRow(),
                    navigation_row(&sidebar, "Layouts") as isize
                );
            }
            settings.router.layouts().select_target(layouts::Target::Layout(
                crate::common::config::LayoutMode::Traditional,
            ));
            let position = named::<NSPopUpButton>(root, "New window position").unwrap();
            assert_eq!(
                position.titleOfSelectedItem().unwrap().to_string(),
                "Use shared setting",
                "following the shared setting is an explicit choice"
            );
            assert_eq!(
                position
                    .itemAtIndex(2)
                    .unwrap()
                    .badge()
                    .unwrap()
                    .stringValue()
                    .unwrap()
                    .to_string(),
                "Shared",
                "the menu marks the shared value"
            );
            assert!(
                named::<NSButton>(root, "Traditional, default").is_some()
                    && named::<NSButton>(root, "Traditional").is_none(),
                "the default tile says so to assistive apps"
            );
            let toggle = named::<NSSwitch>(root, "Keep windows equally sized").unwrap();
            let original_state = toggle.state();
            let pending_state = if original_state == 0 { 1 } else { 0 };
            toggle.setState(pending_state);
            click(&toggle);
            let request = pending.try_recv().expect("native assignment is queued");
            let mut unrelated = before.clone();
            unrelated.settings.animate = !unrelated.settings.animate;
            settings.synchronize(unrelated.clone());
            assert_eq!(
                toggle.state(),
                pending_state,
                "unrelated revisions preserve immediate native feedback"
            );
            let finish = apply_edit(request, &mut unrelated);
            finish(Ok(()));
            settings.synchronize(unrelated);
            assert_eq!(
                toggle.state(),
                pending_state,
                "acknowledgment keeps the final native value"
            );
            settings.synchronize(before.clone());
            assert_eq!(toggle.state(), original_state);
            assert!(
                pending.try_recv().is_err(),
                "synchronization never submits edits"
            );
            let mut reloaded = before.clone();
            reloaded.settings.layout.traditional.equalize_nodes = false;
            settings.synchronize(reloaded);
            assert_eq!(toggle.state(), 0, "external reload updates visible controls");
            settings.synchronize(before.clone());
            // BSP’s aspect ratio is Automatic or Custom, never a keyword typed into a field.
            settings
                .router
                .layouts()
                .select_target(layouts::Target::Layout(crate::common::config::LayoutMode::Bsp));
            let shape = named::<NSPopUpButton>(root, "Single window aspect ratio").unwrap();
            assert!(named::<objc2_app_kit::NSTextField>(root, "Width-to-height ratio").is_none());
            choose(&shape, 2);
            let request = pending.try_recv().expect("choosing Custom seeds a ratio");
            let mut custom = before.clone();
            let _ = apply_edit(request, &mut custom);
            assert_eq!(
                custom.settings.layout.bsp.single_window_aspect_ratio,
                Some(16.0 / 9.0)
            );
            settings.synchronize(custom.clone());
            // Switching must commit an actual AppKit field editor before hiding its client.
            let ratio = named::<objc2_app_kit::NSTextField>(root, "Width-to-height ratio").unwrap();
            assert!(settings.window.ns_window().makeFirstResponder(Some(&ratio)));
            ratio
                .currentEditor()
                .unwrap()
                .setString(&objc2_foundation::NSString::from_str("1.5"));
            unsafe {
                tile(root, "Traditional").unwrap().performClick(None);
            }
            let request = pending.try_recv().expect("switch commits the field’s source edit");
            let mut edited = custom.clone();
            let _ = apply_edit(request, &mut edited);
            assert_eq!(edited.settings.layout.bsp.single_window_aspect_ratio, Some(1.5));
            assert!(ratio.currentEditor().is_none());
            settings.synchronize(before.clone());
            unsafe {
                tile(root, "Scrolling").unwrap().performClick(None);
            }
            // The default is chosen in the toolbar, separately from the edited layout.
            let control = settings.router.layouts().default_control();
            let default = named::<NSPopUpButton>(control.ns_view(), "Default layout").unwrap();
            choose(
                &default,
                crate::common::config::LayoutMode::Scrolling.config_choice_index() as isize,
            );
            let request = pending.try_recv().unwrap();
            let mut external = before.clone();
            let _ = apply_edit(request, &mut external);
            assert_eq!(
                external.settings.layout.mode,
                crate::common::config::LayoutMode::Scrolling
            );
            settings.synchronize(external.clone());
            let scrolling = named::<NSButton>(root, "Scrolling, default").unwrap();
            assert_eq!(scrolling.state(), 1, "making a layout default keeps editing it");
            assert_eq!(tile(root, "Traditional").unwrap().state(), 0);
            external.settings.layout.mode = before.settings.layout.mode;
            assert!(
                external == before,
                "default changes preserve individual layout settings"
            );
            settings.synchronize(before.clone());
            assert_eq!(
                default.titleOfSelectedItem().unwrap().to_string(),
                "Traditional",
                "external changes update the default popup"
            );
            // Reset only the inspected algorithm, preserving defaults and display overrides.
            let mut customized = before.clone();
            customized.settings.layout.scrolling.column_width_ratio = 0.61;
            customized.settings.layout.scrolling.per_display.insert(
                "saved-display".into(),
                crate::common::config::ScrollingWidthOverride {
                    column_width_ratio: Some(0.7),
                    ..Default::default()
                },
            );
            settings.synchronize(customized.clone());
            assert!(
                named::<NSPopUpButton>(root, "Scrolling actions").is_some(),
                "restoring defaults lives in the edited layout’s actions menu"
            );
            layouts::restore(
                &Rc::downgrade(&settings.router.model),
                crate::common::config::LayoutMode::Scrolling,
                Weak::new(),
            );
            let request = pending.try_recv().unwrap();
            let mut expected = before.clone();
            expected.settings.layout.scrolling = Default::default();
            expected.settings.layout.scrolling.per_display =
                customized.settings.layout.scrolling.per_display.clone();
            let _ = apply_edit(request, &mut customized);
            assert!(
                customized == expected,
                "reset preserves all other settings and display overrides"
            );
            settings.synchronize(before.clone());
            // Width presets are one chip per percentage, plus an add button.
            for title in ["33.33%", "50%", "66.67%"] {
                assert!(
                    named::<NSButton>(root, &format!("Width preset {title}")).is_some(),
                    "each preset is its own control"
                );
                assert!(named::<NSButton>(root, &format!("Remove {title}")).is_some());
            }
            assert!(named::<NSButton>(root, "Add width preset").is_some());
            settings.synchronize(before);
        });
        // A normal collection row's first click opens its editor without changing configuration.
        autoreleasepool(|_| {
            let page = editors::workspaces(ui, &settings.router.model);
            page.synchronize(&settings.router.model);
            let table = find::<NSTableView>(page.view.ns_view()).unwrap();
            select_row(&table, 0);
            click(&table);
            assert!(
                settings.router.model.sheet.borrow().is_some(),
                "first click opens a workspace sheet"
            );
            let draft = settings.router.model.sheet_model.borrow().as_ref().unwrap().clone();
            let sheet = settings.router.model.sheet.borrow().as_ref().unwrap().ns_window().retain();
            change_text(&editable(&sheet.contentView().unwrap()).unwrap(), "Draft name");
            assert_eq!(
                draft.source.borrow().virtual_workspaces.workspace_names[0],
                "Draft name"
            );
            assert!(
                *draft.source.borrow() != *settings.router.model.source.borrow(),
                "draft changes remain transactional"
            );
            settings.router.model.close_sheet();
            assert!(settings.router.model.sheet.borrow().is_none());
            assert_ne!(
                settings
                    .router
                    .model
                    .source
                    .borrow()
                    .virtual_workspaces
                    .workspace_names
                    .first()
                    .map(String::as_str),
                Some("Draft name")
            );
            assert!(
                pending.try_recv().is_err(),
                "opening and cancelling an editor must not change config"
            );
        });
        // Numeric sliders edit through the same draft and retain exact text values.
        autoreleasepool(|_| {
            let draft = settings.router.model.draft();
            let mut form = FormBuilder::new(ui, &draft);
            let count = form.field(
                "master_count",
                |s| &s.settings.layout.master_stack,
                |s| &mut s.settings.layout.master_stack,
            );
            let page = Rc::new(form.finish(Section::new(&ui, "").row(count)));
            *draft.draft.as_ref().unwrap().page.borrow_mut() = Some(page.clone());
            page.synchronize(&draft);
            let slider = find::<NSSlider>(page.view.ns_view()).unwrap();
            assert!(slider.allowsTickMarkValuesOnly(), "counts use a stepped slider");
            slider.setDoubleValue(3.4);
            click(&slider);
            assert_eq!(
                draft.source.borrow().settings.layout.master_stack.master_count,
                3
            );
            assert_eq!(
                editable(page.view.ns_view()).unwrap().stringValue().to_string(),
                "3"
            );
            // The convenient count range must not become a config limit.
            change_text(&editable(page.view.ns_view()).unwrap(), "12");
            assert_eq!(
                draft.source.borrow().settings.layout.master_stack.master_count,
                12
            );
            page.synchronize(&draft);
            assert_eq!(
                editable(page.view.ns_view()).unwrap().stringValue().to_string(),
                "12"
            );

            let mut form = FormBuilder::new(ui, &draft);
            let offset = form.field(
                "stack_offset",
                |s| &s.settings.layout.stack,
                |s| &mut s.settings.layout.stack,
            );
            let page = Rc::new(form.finish(Section::new(&ui, "").row(offset)));
            *draft.draft.as_ref().unwrap().page.borrow_mut() = Some(page.clone());
            page.synchronize(&draft);
            change_text(&editable(page.view.ns_view()).unwrap(), "123.456");
            assert_eq!(draft.source.borrow().settings.layout.stack.stack_offset, 123.456);
            page.synchronize(&draft);
            assert_eq!(
                editable(page.view.ns_view()).unwrap().stringValue().to_string(),
                "123.456"
            );
            let mut form = FormBuilder::new(ui, &draft);
            let minimum = form.field(
                "min_column_width_ratio",
                |s| &s.settings.layout.scrolling,
                |s| &mut s.settings.layout.scrolling,
            );
            let page = Rc::new(form.finish(Section::new(&ui, "").row(minimum)));
            *draft.draft.as_ref().unwrap().page.borrow_mut() = Some(page.clone());
            let mut source = draft.source.borrow().as_ref().clone();
            source.settings.layout.scrolling.max_column_width_ratio = 0.373456;
            draft.replace_source(source);
            page.synchronize(&draft);
            let slider = find::<NSSlider>(page.view.ns_view()).unwrap();
            slider.setDoubleValue(100.0);
            click(&slider);
            assert!(
                (draft.source.borrow().settings.layout.scrolling.min_column_width_ratio - 0.373456)
                    .abs()
                    < 1e-9,
                "percentage scaling and rounding must respect the exact upper bound"
            );
            let mut source = draft.source.borrow().as_ref().clone();
            source.settings.layout.scrolling.max_column_width_ratio = 0.8;
            draft.replace_source(source);
            page.synchronize(&draft);
            slider.setDoubleValue(75.0);
            click(&slider);
            assert_eq!(
                draft.source.borrow().settings.layout.scrolling.min_column_width_ratio,
                0.75,
                "slider ranges must follow changes to the other width bound"
            );
            assert!(
                pending.try_recv().is_err(),
                "draft slider edits do not persist before Done"
            );
        });
        autoreleasepool(|_| keyboard_controls(ui, &settings, &mut pending));
        // The primary Spacing page edits global values and preserves individual display overrides.
        autoreleasepool(|_| {
            use crate::sys::screen::NSScreenExt;
            let screen = settings.window.ns_window().screen().unwrap();
            settings.refresh_displays(vec![crate::sys::screen::ScreenInfo {
                id: screen.get_number().unwrap(),
                display_uuid: "focused-display".into(),
                name: Some("Focused display".into()),
                frame: Default::default(),
                is_builtin: false,
                backing_scale: 1.0,
                space: None,
            }]);
            let mut source = settings.router.model.source.borrow().as_ref().clone();
            let global = source.settings.layout.gaps.outer.clone();
            source
                .settings
                .layout
                .gaps
                .per_display
                .entry("focused-display".into())
                .or_default()
                .outer = Some(crate::common::config::OuterGaps {
                top: 12.0,
                right: 12.0,
                bottom: 12.0,
                left: 12.0,
            });
            settings.router.model.replace_source(source);
            let page = pages::layout_spacing(ui, &settings.router.model);
            page.synchronize(&settings.router.model);
            let slider = find::<NSSlider>(page.view.ns_view()).unwrap();
            assert_eq!(
                slider.doubleValue(),
                global.top,
                "show global spacing even on a display with an override"
            );
            slider.setDoubleValue(24.0);
            click(&slider);
            let request = pending.try_recv().unwrap();
            let mut source = settings.router.model.source.borrow().as_ref().clone();
            let _ = apply_edit(request, &mut source);
            assert_eq!(
                [
                    source.settings.layout.gaps.outer.top,
                    source.settings.layout.gaps.outer.right,
                    source.settings.layout.gaps.outer.bottom,
                    source.settings.layout.gaps.outer.left
                ],
                [24.0; 4],
                "edit global spacing"
            );
            let effective =
                source.settings.layout.gaps.effective_for_display(Some("focused-display"));
            assert_eq!(
                [
                    effective.outer.top,
                    effective.outer.right,
                    effective.outer.bottom,
                    effective.outer.left
                ],
                [12.0; 4],
                "preserve this display’s explicit override"
            );
            settings.router.model.replace_source(source.clone());
            page.synchronize(&settings.router.model);
            let mode =
                named::<NSSegmentedControl>(page.view.ns_view(), "Spacing controls").unwrap();
            mode.setSelectedSegment(1);
            click(&mode);
            assert_eq!(
                count::<NSSlider>(page.view.ns_view()),
                0,
                "Custom uses numerical fields, not sliders"
            );
            let names = pages::EDGES.map(|edge| format!("Screen edges, {edge}"));
            let axes = pages::AXES.map(|axis| format!("Between windows, {axis}"));
            for name in names.iter().chain(&axes) {
                assert!(
                    named::<objc2_app_kit::NSTextField>(page.view.ns_view(), name)
                        .unwrap()
                        .isEditable()
                );
            }
            let top = named::<objc2_app_kit::NSTextField>(page.view.ns_view(), "Screen edges, Top")
                .unwrap();
            settings.router.host.set_cached_page(page.view.clone());
            assert!(settings.window.ns_window().makeFirstResponder(Some(&top)));
            top.currentEditor()
                .unwrap()
                .setString(&objc2_foundation::NSString::from_str("7"));
            assert!(settings.window.ns_window().makeFirstResponder(None));
            let request = pending.try_recv().unwrap();
            let _ = apply_edit(request, &mut source);
            assert_eq!(source.settings.layout.gaps.outer.top, 7.0);
            assert_eq!(source.settings.layout.gaps.outer.right, 24.0);
            assert_eq!(
                source
                    .settings
                    .layout
                    .gaps
                    .effective_for_display(Some("focused-display"))
                    .outer
                    .top,
                12.0
            );
            source.settings.layout.gaps.outer.top = 14.0;
            settings.router.model.replace_source(source);
            page.synchronize(&settings.router.model);
            assert_eq!(
                top.stringValue().to_string(),
                "14",
                "external changes update custom fields"
            );
            assert!(pending.try_recv().is_err());
        });
        // Display overrides edit inline: inherited values show as placeholders, spacing groups
        // and each Scrolling width override independently, and displays can be added by UUID.
        autoreleasepool(|_| {
            use objc2_app_kit::NSTextField;
            settings.refresh_displays(vec![crate::sys::screen::ScreenInfo {
                id: crate::sys::screen::ScreenId::new(7),
                display_uuid: "disp-a".into(),
                name: Some("Display A".into()),
                frame: Default::default(),
                is_builtin: false,
                backing_scale: 1.0,
                space: None,
            }]);
            let mut source = settings.router.model.source.borrow().as_ref().clone();
            let layout = &mut source.settings.layout;
            layout.gaps.outer = crate::common::config::OuterGaps {
                top: 5.0,
                right: 5.0,
                bottom: 5.0,
                left: 5.0,
            };
            layout.gaps.per_display.clear();
            layout.scrolling.per_display.clear();
            settings.router.model.replace_source(source.clone());
            let page = editors::display_inspector(ui, &settings.router.model);
            page.synchronize(&settings.router.model);
            settings.router.host.set_cached_page(page.view.clone());
            let view = page.view.ns_view();
            let window = settings.window.ns_window();
            let top = named::<NSTextField>(view, "Screen edges, Top").unwrap();
            assert_eq!(
                top.stringValue().to_string(),
                "",
                "inherited values leave the field empty"
            );
            assert_eq!(top.placeholderString().unwrap().to_string(), "5");
            assert!(named::<NSButton>(view, "Use Shared for screen edges").is_none());
            let type_into =
                |pending: &mut UnboundedReceiver<Request>, field: &NSTextField, text: &str| {
                    assert!(window.makeFirstResponder(Some(field)));
                    field
                        .currentEditor()
                        .unwrap()
                        .setString(&objc2_foundation::NSString::from_str(text));
                    assert!(window.makeFirstResponder(None));
                    let request = pending.try_recv().expect("a committed value is one source edit");
                    let mut source = settings.router.model.source.borrow().as_ref().clone();
                    let _ = apply_edit(request, &mut source);
                    settings.router.model.replace_source(source);
                    page.synchronize(&settings.router.model);
                };
            let current = || settings.router.model.source.borrow().as_ref().clone();
            type_into(&mut pending, &top, "9");
            let custom = current().settings.layout.gaps.per_display["disp-a"].clone();
            assert_eq!(custom.outer.as_ref().map(|o| (o.top, o.right)), Some((9.0, 5.0)));
            assert!(custom.inner.is_none(), "between-window spacing still inherits");
            assert_eq!(
                named::<NSTextField>(view, "Screen edges, Right")
                    .unwrap()
                    .stringValue()
                    .to_string(),
                "5"
            );
            let width = named::<NSTextField>(view, "Default column width").unwrap();
            type_into(&mut pending, &width, "50");
            let widths = current().settings.layout.scrolling.per_display["disp-a"].clone();
            assert_eq!(widths.column_width_ratio, Some(0.5));
            assert_eq!(
                widths.min_column_width_ratio, None,
                "each width inherits on its own"
            );
            type_into(&mut pending, &width, "");
            assert!(
                !current().settings.layout.scrolling.per_display.contains_key("disp-a"),
                "clearing the only override removes the display’s entry"
            );
            unsafe {
                named::<NSButton>(view, "Use Shared for screen edges")
                    .unwrap()
                    .performClick(None);
            }
            let request = pending.try_recv().unwrap();
            let mut source = current();
            let _ = apply_edit(request, &mut source);
            assert!(
                source.settings.layout.gaps.per_display.is_empty(),
                "Use Shared inherits again"
            );
            settings.router.model.replace_source(source.clone());
            page.synchronize(&settings.router.model);
            // Add Display… prepares a display that isn’t connected, without writing anything.
            let popup = named::<NSPopUpButton>(view, "Display").unwrap();
            choose(&popup, popup.numberOfItems() - 1);
            assert_eq!(popup.titleOfSelectedItem().unwrap().to_string(), "Display A");
            named::<NSTextField>(view, "Display UUID")
                .unwrap()
                .setStringValue(&objc2_foundation::NSString::from_str("manual-display"));
            unsafe {
                named::<NSButton>(view, "Add").unwrap().performClick(None);
            }
            assert_eq!(
                popup.titleOfSelectedItem().unwrap().to_string(),
                "Display manual-d…"
            );
            assert!(
                pending.try_recv().is_err(),
                "adding a display writes nothing until edited"
            );
            type_into(
                &mut pending,
                &named::<NSTextField>(view, "Screen edges, Left").unwrap(),
                "3",
            );
            assert!(current().settings.layout.gaps.per_display.contains_key("manual-display"));
            // Return to a real page; clearing the host would strand the cached ones.
            settings.router.navigate(Category::Layouts);
        });
        let model = Rc::downgrade(&settings.router.model);
        let host = objc2::rc::Weak::new(settings.router.host.ns_view());
        let mut form = FormBuilder::new(ui, &settings.router.model);
        let row = form.inherited_popup(
            "Position",
            vec![
                (
                    "Next to selection",
                    crate::common::config::WindowInsertionPoint::NextToSelection,
                ),
                (
                    "End of layout",
                    crate::common::config::WindowInsertionPoint::EndOfTree,
                ),
            ],
            |s| s.settings.layout.base.window_insertion_point,
            |s| {
                s.settings
                    .layout
                    .stack
                    .base
                    .window_insertion_point
                    .unwrap_or(crate::common::config::WindowInsertionPoint::NextToSelection)
            },
            |s, value| s.settings.layout.base.window_insertion_point = value,
        );
        let popup = find::<NSPopUpButton>(row.control_view()).unwrap();
        let page = form.finish(row);
        page.synchronize(&settings.router.model);
        assert_eq!(
            popup.titleOfSelectedItem().unwrap().to_string(),
            "Next to selection"
        );
        assert_eq!(popup.numberOfItems(), 2);
        assert_eq!(
            popup
                .itemAtIndex(0)
                .unwrap()
                .badge()
                .unwrap()
                .stringValue()
                .unwrap()
                .to_string(),
            "Default"
        );
        assert!(popup.itemAtIndex(1).unwrap().badge().is_none());
        for (index, expected) in [
            (0, None),
            (1, Some(crate::common::config::WindowInsertionPoint::EndOfTree)),
            (0, None),
        ] {
            choose(&popup, index);
            let request = pending.try_recv().unwrap();
            let mut source = settings.router.model.source.borrow().as_ref().clone();
            let _ = apply_edit(request, &mut source);
            assert_eq!(source.settings.layout.base.window_insertion_point, expected);
            settings.router.model.replace_source(source);
            page.synchronize(&settings.router.model);
        }
        let mut source = settings.router.model.source.borrow().as_ref().clone();
        source.settings.layout.stack.base.window_insertion_point =
            Some(crate::common::config::WindowInsertionPoint::EndOfTree);
        settings.router.model.replace_source(source);
        page.synchronize(&settings.router.model);
        assert_eq!(popup.titleOfSelectedItem().unwrap().to_string(), "End of layout");
        assert!(popup.itemAtIndex(0).unwrap().badge().is_none());
        assert_eq!(
            popup
                .itemAtIndex(1)
                .unwrap()
                .badge()
                .unwrap()
                .stringValue()
                .unwrap()
                .to_string(),
            "Default"
        );
        assert!(
            pending.try_recv().is_err(),
            "synchronization must not write config"
        );
        interface_controls(&settings, &mut pending);
        animations_page(&settings, &mut pending);
        drop(page);
        drop(popup);
        drop(keyboard);
        drop(settings);
        (model, host)
    });
    assert!(
        model.upgrade().is_none(),
        "closing must release the Settings model"
    );
    autoreleasepool(|_| {
        objc2_foundation::NSRunLoop::currentRunLoop()
            .runUntilDate(&objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.05))
    });
    assert!(host.load().is_none(), "closing must release the page host");
}

/// Exercises the real edit boundary for the keyboard manager, with no running daemon.
fn keyboard_controls(ui: Ui, settings: &Settings, pending: &mut UnboundedReceiver<Request>) {
    use rift_protocol::{Direction, DisplaySelector, LayoutCommand as L, ReactorCommand as R};

    use crate::actor::reactor::Command;
    use crate::actor::wm_controller::{WmCmd, WmCommand};
    let focus = |direction| WmCommand::ReactorCommand(Command::Layout(L::MoveFocus(direction)));
    let balance = WmCommand::ReactorCommand(Command::Layout(L::Balance));
    let mut source = settings.model().source.borrow().as_ref().clone();
    source.keys.clear();
    source.keys.insert("Alt + H".into(), focus(Direction::Left));
    source.keys.insert("Alt + L".into(), focus(Direction::Right));
    source.keys.insert(
        "Alt + F".into(),
        WmCommand::ReactorCommand(Command::Layout(L::ToggleFullscreen)),
    );
    source.binding_modes.insert("move".into(), Default::default());
    settings.router.model.replace_source(source);
    let capturing = Rc::new(Cell::new(false));
    let available = Rc::new(Cell::new(true));
    let (active, ready) = (capturing.clone(), available.clone());
    settings.set_shortcut_capture(move |recording| {
        if recording && !ready.get() {
            return Err("Recording is unavailable".into());
        }
        active.set(recording);
        Ok(())
    });
    let page = commands::keyboard(ui, &settings.router.model);
    page.synchronize(settings.model());
    let root = page.view.ns_view();
    let shown = |name: &str| named::<NSButton>(root, &format!("Shortcut for {name}"));
    let click = |button: &NSButton| {
        let table = find::<NSTableView>(root).unwrap();
        for row in 0..table.numberOfRows() {
            if table
                .viewAtColumn_row_makeIfNecessary(0, row, true)
                .is_some_and(|cell| button.isDescendantOf(&cell))
            {
                table.scrollRowToVisible(row);
                root.layoutSubtreeIfNeeded();
                break;
            }
        }
        self::click(button)
    };
    let apply = |pending: &mut UnboundedReceiver<Request>| {
        let request = pending.try_recv().expect("a shortcut edit");
        let mut source = settings.model().source.borrow().as_ref().clone();
        let finish = apply_edit(request, &mut source);
        settings.router.model.replace_source(source.clone());
        finish(Ok(()));
        page.synchronize(settings.model());
        source
    };
    let option = objc2_app_kit::NSEventModifierFlags::Option;
    let none = objc2_app_kit::NSEventModifierFlags::empty();
    assert!(
        action(root, "Shortcut for Focus window Left").is_none(),
        "the page must defer row controls until AppKit requests their cells"
    );
    // Grouping is visual only: both independent recorders remain available.
    fn action_label(button: &NSButton) -> String {
        let mut view = unsafe { button.superview() };
        while let Some(parent) = view {
            if parent.downcast_ref::<objc2_app_kit::NSTableCellView>().is_some() {
                return find::<objc2_app_kit::NSTextField>(&parent)
                    .unwrap()
                    .stringValue()
                    .to_string();
            }
            view = unsafe { parent.superview() };
        }
        panic!("shortcut must belong to a native list cell")
    }
    assert_eq!(
        action_label(&shown("Focus window Left").unwrap()),
        "Focus window"
    );
    assert_eq!(action_label(&shown("Focus window Right").unwrap()), "");
    assert!(shown("Balance").is_none(), "Assigned is the quiet default");
    assert!(
        action(root, "Shortcut for Balance").is_none(),
        "opening Assigned must not allocate hidden catalog rows"
    );
    assert!(
        action(root, "Clear shortcut").is_none(),
        "idle rows must not allocate recording-only buttons"
    );
    let _host = cgs::ui::window::Window::new(&ui).content(page.view.clone());
    _host.ns_window().setContentSize(CGSize::new(700.0, 600.0));
    _host.show();
    root.layoutSubtreeIfNeeded();
    fn options<T: objc2::DowncastTarget + 'static>(ui: Ui, label: &str) -> Retained<T> {
        NSApplication::sharedApplication(ui.mtm())
            .windows()
            .iter()
            .filter_map(|window| window.contentView())
            .find_map(|view| named::<T>(&view, label))
            .unwrap_or_else(|| panic!("missing contextual option {label}"))
    }
    settings.window.toolbar().set_page_controls(&ui, page.header.as_deref());
    let header = settings
        .window
        .toolbar()
        .ns_toolbar()
        .items()
        .iter()
        .find(|item| item.itemIdentifier().to_string() == "cgs.page-filter")
        .unwrap()
        .view()
        .unwrap();
    let visibility = named::<NSSegmentedControl>(root, "Shortcut visibility").unwrap();
    visibility.setSelectedSegment(1);
    self::click(&visibility);
    assert!(shown("Balance").is_some());
    let search = named::<objc2_app_kit::NSSearchField>(root, "Filter shortcuts").unwrap();
    let table = find::<NSTableView>(root).unwrap();
    let scroll = table.enclosingScrollView().unwrap();
    let search_rect = search.convertRect_toView(search.bounds(), Some(root));
    let scroll_rect = scroll.convertRect_toView(scroll.bounds(), Some(root));
    assert_eq!(
        scroll_rect.origin.x, 0.0,
        "the native scroll edge must reach the pane's left edge"
    );
    assert_eq!(
        scroll_rect.size.width,
        root.bounds().size.width,
        "the native scroll edge must span the full pane, with padding inside the rows"
    );
    assert!(
        scroll_rect.origin.y < search_rect.origin.y + search_rect.size.height
            && scroll_rect.origin.y + scroll_rect.size.height > search_rect.origin.y,
        "the list must extend behind search for the native scroll-edge blur"
    );
    let first = table.convertRect_toView(table.rectOfRow(0), Some(root));
    let clear = if root.isFlipped() {
        first.origin.y >= search_rect.origin.y + search_rect.size.height
    } else {
        first.origin.y + first.size.height <= search_rect.origin.y
    };
    assert!(
        clear,
        "the first section must start below search at the scroll origin"
    );
    let position = scroll.contentView().bounds().origin;
    scroll.contentView().scrollToPoint(CGPoint::new(0.0, 240.0));
    scroll.reflectScrolledClipView(&scroll.contentView());
    root.layoutSubtreeIfNeeded();
    assert!(scroll.contentView().bounds().origin.y > 100.0);
    assert_eq!(
        search.convertRect_toView(search.bounds(), Some(root)),
        search_rect,
        "search must stay fixed while bindings scroll beneath it"
    );
    scroll.contentView().scrollToPoint(position);
    scroll.reflectScrolledClipView(&scroll.contentView());
    for query in ["alt+h", "option + h", "⌥H"] {
        change_text(&search, query);
        assert!(shown("Focus window Left").is_some(), "{query}");
        assert!(shown("Focus window Right").is_none(), "{query}");
    }
    change_text(&search, "right");
    assert!(shown("Focus window Left").is_none());
    assert_eq!(
        action_label(&shown("Focus window Right").unwrap()),
        "Focus window"
    );
    change_text(&search, "");
    assert_eq!(action_label(&shown("Focus window Right").unwrap()), "");
    available.set(false);
    let left = shown("Focus window Left").unwrap();
    click(&left);
    assert_eq!(left.title().to_string(), "⌥H");
    assert!(!capturing.get());
    assert!(named::<objc2_app_kit::NSTextField>(root, "Recording is unavailable").is_some());
    available.set(true);
    let mut ancestor = unsafe { left.superview() };
    let menu = loop {
        let view = ancestor.expect("binding context menu");
        if let Some(menu) = view.menu() {
            break menu;
        }
        ancestor = unsafe { view.superview() };
    };
    assert_eq!(
        menu.itemAtIndex(0).unwrap().title().to_string(),
        "Change Shortcut…"
    );
    menu.performActionForItemAtIndex(0);
    assert!(capturing.get());
    press(&left, 53, "\u{1b}", none);
    assert!(!capturing.get());
    assert!(pending.try_recv().is_err());
    let free = shown("Balance").unwrap();
    click(&free);
    assert!(capturing.get());
    press(&free, 4, "h", option);
    assert!(pending.try_recv().is_err());
    let explanation = "⌥H is used by Focus window Left. Your existing shortcuts have not changed.";
    assert!(named::<objc2_app_kit::NSTextField>(root, explanation).is_some());
    // Escape abandons the pending replacement as well as the recorded keys.
    press(&free, 53, "\u{1b}", none);
    assert!(named::<NSButton>(root, "Replace Existing").is_none());
    assert!(pending.try_recv().is_err());
    click(&free);
    press(&free, 4, "h", option);
    click(&named::<NSButton>(root, "Choose Different").unwrap());
    let stable_right = shown("Focus window Right").unwrap();
    press(&free, 11, "b", option);
    assert!(!capturing.get());
    let edited = apply(pending);
    assert_eq!(edited.keys["Alt + B"], balance);
    assert_eq!(edited.keys["Alt + H"], focus(Direction::Left));
    assert!(
        std::ptr::eq(&*stable_right, &*shown("Focus window Right").unwrap()),
        "unrelated rows survive a committed edit"
    );
    // Replacement is a single edit and does not discard unrelated bindings.
    let existing_balance = shown("Balance").unwrap();
    click(&existing_balance);
    press(&existing_balance, 4, "h", option);
    click(&named::<NSButton>(root, "Replace Existing").unwrap());
    let edited = apply(pending);
    assert_eq!(edited.keys["Alt + H"], balance);
    assert!(!edited.keys.contains_key("Alt + B"));
    assert_eq!(edited.keys["Alt + L"], focus(Direction::Right));
    // Modified Backspace records a combination rather than clearing the binding.
    let right = shown("Focus window Right").unwrap();
    click(&right);
    press(&right, 51, "\u{7f}", option);
    let edited = apply(pending);
    assert_eq!(edited.keys["Alt + Backspace"], focus(Direction::Right));
    assert!(!edited.keys.contains_key("Alt + L"));
    click(&shown("Focus window Right").unwrap());
    click(&named::<NSButton>(root, "Cancel recording and restore previous shortcut").unwrap());
    assert!(!capturing.get());
    assert!(pending.try_recv().is_err());
    assert_eq!(shown("Focus window Right").unwrap().title().to_string(), "⌥⌫");
    // A failed clear restores the displayed shortcut and leaves the source untouched.
    let right = shown("Focus window Right").unwrap();
    click(&right);
    press(&right, 51, "\u{7f}", none);
    let failed = pending.try_recv().unwrap();
    (failed.finish)(Err("Disk is full".into()));
    assert_eq!(right.title().to_string(), "⌥⌫");
    assert!(settings.model().source.borrow().keys.contains_key("Alt + Backspace"));
    click(&right);
    press(&right, 53, "\u{1b}", none);
    assert!(!capturing.get());
    assert!(pending.try_recv().is_err());
    click(&right);
    click(&named::<NSButton>(root, "Clear shortcut").unwrap());
    let edited = apply(pending);
    assert!(!edited.keys.contains_key("Alt + Backspace"));
    // Mutually exclusive modes can reuse the same combination.
    visibility.setSelectedSegment(0);
    self::click(&visibility);
    let keymaps = named::<NSPopUpButton>(&header, "Shortcut Set Actions")
        .unwrap()
        .menu()
        .unwrap()
        .itemArray()
        .iter()
        .find_map(|item| item.submenu())
        .unwrap();
    assert_eq!(keymaps.itemAtIndex(0).unwrap().state(), 1);
    keymaps.performActionForItemAtIndex(1);
    assert_eq!(keymaps.itemAtIndex(0).unwrap().state(), 0);
    assert_eq!(keymaps.itemAtIndex(1).unwrap().state(), 1);
    assert!(named::<NSButton>(root, "Browse Actions").is_some());
    assert!(named::<NSButton>(root, "Use Default Shortcuts…").is_none());
    click(&named::<NSButton>(root, "Browse Actions").unwrap());
    assert_eq!(visibility.selectedSegment(), 1);
    assert!(
        pending.try_recv().is_err(),
        "browsing must not install any bindings"
    );
    let free = shown("Balance").unwrap();
    click(&free);
    press(&free, 4, "h", option);
    let edited = apply(pending);
    assert_eq!(edited.binding_modes["move"]["Alt + H"], balance);
    assert_eq!(edited.keys["Alt + H"], balance);
    keymaps.performActionForItemAtIndex(0);
    assert_eq!(keymaps.itemAtIndex(0).unwrap().state(), 1);
    // Existing extended command arguments are exposed inline and round-trip losslessly.
    let advanced = WmCommand::ReactorCommand(Command::Reactor(R::MoveWindowToDisplay {
        selector: DisplaySelector::Direction(Direction::Left),
        window_id: Some(123),
    }));
    let mut source = settings.model().source.borrow().as_ref().clone();
    source.keys.insert("Alt + D".into(), advanced.clone());
    settings.router.model.replace_source(source);
    page.synchronize(settings.model());
    click(&named::<NSButton>(root, "Edit Move window to display options").unwrap());
    assert!(
        settings.model().sheet.borrow().is_none(),
        "existing command options edit contextually without a sheet"
    );
    let field = options::<objc2_app_kit::NSTextField>(ui, "System window ID");
    assert_eq!(field.stringValue().to_string(), "123");
    // The Settings window also has a Display selector; use this command's popover.
    let content = field.window().unwrap().contentView().unwrap();
    let display = named::<NSPopUpButton>(&content, "Display").unwrap();
    let right = objc2_foundation::NSString::from_str("Right of current display");
    choose(&display, display.indexOfItemWithTitle(&right));
    let edited = apply(pending);
    assert_eq!(
        edited.keys["Alt + D"],
        WmCommand::ReactorCommand(Command::Reactor(R::MoveWindowToDisplay {
            selector: DisplaySelector::Direction(Direction::Right),
            window_id: Some(123)
        }))
    );
    // Multi-parameter drafts preserve both choices when recorded directly from All Actions.
    click(&named::<NSButton>(root, "Edit Toggle floating options").unwrap());
    choose(&options::<NSPopUpButton>(ui, "Floating placement"), 1);
    choose(&options::<NSPopUpButton>(ui, "Floating size"), 1);
    let floating = shown("Toggle floating").unwrap();
    click(&floating);
    press(&floating, 5, "g", option);
    let edited = apply(pending);
    assert_eq!(
        edited.keys["Alt + G"],
        WmCommand::ConfiguredLayout(
            crate::actor::wm_controller::ConfiguredLayoutCommand::ToggleWindowFloating(
                rift_protocol::ToggleWindowFloatingOptions {
                    center: true,
                    size: Some(rift_protocol::FloatingWindowSize::Preset(
                        rift_protocol::FloatingWindowSizePreset::Smart
                    ))
                }
            )
        )
    );
    // A single numeric argument edits directly in the row and is included when recorded.
    let amount = named::<objc2_app_kit::NSTextField>(root, "Resize window by 10").unwrap();
    change_text(&amount, "25");
    let resize = shown("Resize window by 10").unwrap();
    click(&resize);
    press(&resize, 28, "8", option);
    let edited = apply(pending);
    assert_eq!(
        edited.keys["Alt + 8"],
        WmCommand::ReactorCommand(Command::Layout(L::ResizeWindowBy { amount: 25.0 }))
    );
    // Catalog search never changes a selection to a different action at the same index.
    click(&named::<NSButton>(&header, "Add Shortcut…").unwrap());
    let catalog = sheet_view(settings);
    let action_search = named::<objc2_app_kit::NSSearchField>(&catalog, "Search actions").unwrap();
    let table = named::<NSTableView>(&catalog, "Available shortcut actions").unwrap();
    change_text(&action_search, "workspace");
    select_row(&table, navigation_row(&table, "Switch to workspace"));
    change_text(&action_search, "no such action");
    assert_eq!(table.selectedRow(), -1);
    assert!(!named::<NSButton>(&catalog, "Continue").unwrap().isEnabled());
    change_text(&action_search, "workspace");
    select_row(&table, navigation_row(&table, "Switch to workspace"));
    click(&named::<NSButton>(&catalog, "Continue").unwrap());
    let editor = sheet_view(settings);
    assert_eq!(
        named::<NSPopUpButton>(&editor, "Action")
            .unwrap()
            .titleOfSelectedItem()
            .unwrap()
            .to_string(),
        "Switch to workspace"
    );
    assert!(named::<NSButton>(&editor, "Add").is_none());
    choose(&named::<NSPopUpButton>(&editor, "Options").unwrap(), 2);
    let recorder = named::<NSButton>(&editor, "Record shortcut").unwrap();
    click(&recorder);
    press(&recorder, 25, "9", option);
    let edited = apply(pending);
    assert_eq!(
        edited.keys["Alt + 9"],
        WmCommand::Wm(WmCmd::SwitchToWorkspace(
            crate::common::config::WorkspaceSelector::Index(2)
        ))
    );
    assert!(
        settings.model().sheet.borrow().is_none(),
        "recording completes the add without Save"
    );
    // Structured commands edit identifiers directly; raw configuration is not the default UI.
    click(&named::<NSButton>(&header, "Add Shortcut…").unwrap());
    let catalog = sheet_view(settings);
    change_text(
        &named::<objc2_app_kit::NSSearchField>(&catalog, "Search actions").unwrap(),
        "Focus specific window",
    );
    click(&named::<NSButton>(&catalog, "Continue").unwrap());
    let editor = sheet_view(settings);
    let pid = named::<objc2_app_kit::NSTextField>(&editor, "Process ID")
        .expect("Focus specific window must expose a Process ID field");
    change_text(&pid, "invalid");
    change_text(
        &named::<objc2_app_kit::NSTextField>(&editor, "Window index").unwrap(),
        "7",
    );
    assert!(
        named::<objc2_app_kit::NSTextField>(&editor, "Enter a valid value for Process ID.")
            .is_some(),
        "editing another field must not clear an unresolved identifier error"
    );
    change_text(&pid, "345");
    let system_id = named::<objc2_app_kit::NSTextField>(&editor, "System window ID").unwrap();
    change_text(&system_id, "42");
    assert!(
        pending.try_recv().is_err(),
        "editing a new command only updates its draft"
    );
    let recorder = named::<NSButton>(&editor, "Record shortcut").unwrap();
    click(&recorder);
    press(
        &recorder,
        25,
        "9",
        option | objc2_app_kit::NSEventModifierFlags::Control,
    );
    let edited = apply(pending);
    assert!(
        edited.keys.values().any(|command| *command
            == WmCommand::ReactorCommand(Command::Reactor(R::FocusWindow {
                window_id: rift_protocol::WindowId { pid: 345, idx: 7 },
                window_server_id: Some(42)
            }))),
        "recording must retain every field of the structured command"
    );
    // Hover-only duplication preserves the originating command, while labels don't reveal it.
    let title = "Add another Balance shortcut";
    let extra = action(root, title)
        .or_else(|| in_rows(&*find::<NSTableView>(root)?, |cell| action(cell, title)))
        .unwrap();
    assert!(extra.isHidden());
    let slot = unsafe { extra.superview() }.unwrap();
    let controls = unsafe { slot.superview() }.unwrap();
    let hover = unsafe { controls.superview() }.unwrap();
    let line = unsafe { hover.superview() }.unwrap();
    let content = unsafe { line.superview() }.unwrap();
    let card = unsafe { content.superview() }.unwrap();
    let fill = card.subviews().firstObject().unwrap();
    assert_eq!(fill.frame(), card.bounds());
    hover_shortcut_action(&fill, true);
    assert!(fill.layer().unwrap().opacity() > 0.0);
    assert!(
        extra.isHidden(),
        "row hover must leave the recorder action hidden"
    );
    hover_shortcut_action(&fill, false);
    assert_eq!(fill.layer().unwrap().opacity(), 0.0);
    hover_shortcut_action(&hover, true);
    assert!(!extra.isHidden());
    click(&extra);
    let editor = sheet_view(settings);
    assert_eq!(
        named::<NSPopUpButton>(&editor, "Action")
            .unwrap()
            .titleOfSelectedItem()
            .unwrap()
            .to_string(),
        "Balance"
    );
    click(&named::<NSButton>(&editor, "Cancel").unwrap());
    hover_shortcut_action(&hover, false);
    assert!(extra.isHidden());
    root.setFrameSize(CGSize::new(cgs::ui::view::Metrics::DETAIL_MIN_WIDTH, 600.0));
    root.layoutSubtreeIfNeeded();
    assert!(
        find::<objc2_app_kit::NSScrollView>(root)
            .unwrap()
            .documentView()
            .unwrap()
            .frame()
            .size
            .width
            <= cgs::ui::view::Metrics::DETAIL_MIN_WIDTH
    );
    assert!(pending.try_recv().is_err());
    let mut empty = settings.model().source.borrow().as_ref().clone();
    empty.keys.clear();
    settings.router.model.replace_source(empty);
    page.synchronize(settings.model());
    visibility.setSelectedSegment(0);
    self::click(&visibility);
    assert!(named::<NSButton>(root, "Browse Actions").is_some());
    assert!(named::<NSButton>(root, "Use Default Shortcuts…").is_some());
    assert!(settings.model().source.borrow().keys.is_empty());
    assert!(pending.try_recv().is_err());
    // Two bindings with identical parameters remain independently editable/removable.
    let mut duplicates = settings.model().source.borrow().as_ref().clone();
    duplicates.keys.insert("Alt + H".into(), focus(Direction::Left));
    duplicates.keys.insert("Alt + J".into(), focus(Direction::Left));
    duplicates.keys.insert("Alt + L".into(), focus(Direction::Right));
    settings.router.model.replace_source(duplicates);
    page.synchronize(settings.model());
    let table = find::<NSTableView>(root).unwrap();
    let left_fields: Vec<_> = (0..table.numberOfRows())
        .filter_map(|row| table.viewAtColumn_row_makeIfNecessary(0, row, true))
        .filter_map(|cell| named::<NSButton>(&cell, "Shortcut for Focus window Left"))
        .collect();
    assert_eq!(left_fields.len(), 2);
    assert_eq!(action_label(&left_fields[0]), "Focus window");
    assert_eq!(action_label(&left_fields[1]), "");
    choose(&named::<NSPopUpButton>(root, "Focus window Left").unwrap(), 1);
    let edited = apply(pending);
    assert_eq!(edited.keys["Alt + H"], focus(Direction::Right));
    assert_eq!(edited.keys["Alt + J"], focus(Direction::Left));
    click(&left_fields[1]);
    press(&left_fields[1], 51, "\u{7f}", none);
    let edited = apply(pending);
    assert!(!edited.keys.contains_key("Alt + J"));
    assert_eq!(edited.keys["Alt + H"], focus(Direction::Right));
    assert_eq!(edited.keys["Alt + L"], focus(Direction::Right));
    settings.window.toolbar().set_page_controls(&ui, None);
    settings.router.model.env.shortcut_capture.borrow_mut().take();
}

pub fn run_keyboard(ui: Ui) {
    let (settings, mut pending) = open_settings(ui, source());
    keyboard_controls(ui, &settings, &mut pending);
}

pub fn run_gestures(ui: Ui) {
    use gestures::Target::*;
    use objc2_app_kit::NSUserInterfaceItemIdentification;
    use schema::setting_identifier as id;

    use crate::common::config::{GestureSettings, LayoutMode, MissionControlGestureSettings};
    let model = autoreleasepool(|_| {
        let mut source = source();
        let (settings, mut pending) = open_settings(ui, source.clone());
        let (root, router) = (root_window(&settings), &settings.router);
        router.navigate(Category::Gestures);
        let inspector = router.gestures().clone();
        let button = |title: &str| named::<NSButton>(&root, title).unwrap();
        let shows = |text: &str| shows(&root, text);
        let setting = |id: String| {
            find_where(&root, &|view: &NSView| {
                view.identifier().is_some_and(|other| other.to_string() == id)
                    && !view.isHiddenOrHasHiddenAncestor()
            })
            .unwrap()
        };
        let popup = |id: String| setting(id).downcast::<NSPopUpButton>().unwrap();

        // Tabs and replays only change what is shown.
        let tabs = named::<NSSegmentedControl>(&root, "Gesture to configure").unwrap();
        for (index, target) in [(1, Scrolling), (2, Overview), (0, Workspaces)] {
            tabs.setSelectedSegment(index);
            click(&tabs);
            assert_eq!(inspector.selected(), target);
            assert!(shows("Off · Click Replay to preview"));
            click(&button("Replay gesture preview"));
        }
        let fingers = popup(id::<GestureSettings>("fingers"));
        assert!(!fingers.isEnabled() && pending.try_recv().is_err());

        source.settings.gestures.enabled = true;
        source.settings.gestures.fingers = 7;
        source.settings.layout.scrolling.gestures.enabled = true;
        settings.synchronize(source.clone());
        assert!(fingers.isEnabled() && shows("7 fingers · Swipe left for the next workspace"));
        assert_eq!(fingers.titleOfSelectedItem().unwrap().to_string(), "7 fingers");
        let haptics = popup(id::<GestureSettings>("haptic_pattern"));
        assert!(haptics.toolTip().is_some() && button("Test haptic pattern").isEnabled());
        choose(&haptics, 0);
        (pending.try_recv().unwrap().finish)(Err("Not saved".into()));
        assert!(shows("Not saved"));
        let shared =
            "Scrolls columns in Scrolling workspaces, and switches workspaces everywhere else.";
        assert!(!shows(shared));
        choose(&fingers, 1);
        apply_edit(pending.try_recv().unwrap(), &mut source)(Ok(()));
        settings.synchronize(source);
        assert!(shows(shared) && fingers.numberOfItems() == 4);

        for (page, target) in [
            (Category::Workspaces, Workspaces),
            (Category::Layouts, Scrolling),
            (Category::Overview, Overview),
        ] {
            router.navigate(page);
            if page == Category::Layouts {
                let layout = layouts::Target::Layout(LayoutMode::Scrolling);
                router.layouts().select_target(layout);
            }
            let links = named::<NSTableView>(&root, "Trackpad gestures").unwrap();
            select_row(&links, 0);
            click(&links);
            assert_eq!(router.current(), Category::Gestures);
            assert_eq!(inspector.selected(), target);
        }
        assert!(shows(
            "Overview is turned off. Enable Overview and restart Rift to use vertical swipes."
        ));
        click(&button("Open Overview…"));
        assert_eq!(router.current(), Category::Overview);
        inspector.select_target(Workspaces);
        router.open_search(search::results("commit threshold")[0]);
        setting(id::<MissionControlGestureSettings>("commit_threshold"));
        assert_eq!(inspector.selected(), Overview);
        assert!(pending.try_recv().is_err());
        Rc::downgrade(settings.model())
    });
    assert!(
        model.upgrade().is_none(),
        "closing must release the Settings model"
    );
}

pub fn run_animations(ui: Ui) {
    let (model, host) = autoreleasepool(|_| {
        let (settings, mut pending) = open_settings(ui, source());
        animations_page(&settings, &mut pending);
        let weak = (
            Rc::downgrade(settings.model()),
            objc2::rc::Weak::new(settings.router.host.ns_view()),
        );
        settings.window.ns_window().close();
        drop(settings);
        weak
    });
    assert!(
        model.upgrade().is_none(),
        "closing must release the Settings model"
    );
    autoreleasepool(|_| {
        objc2_foundation::NSRunLoop::currentRunLoop()
            .runUntilDate(&objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.05))
    });
    assert!(host.load().is_none(), "closing must release the page host");
}

fn animations_page(settings: &Settings, pending: &mut UnboundedReceiver<Request>) {
    use cgs::ui::app::Application;

    use crate::common::config::AnimationEasing;

    let ui = settings.router.ui;
    let app = Application::shared(&ui);
    assert!(cgs::ui::image::image_from_bytes(super::APP_ICON).is_some());
    let prior = app.icon();
    assert!(app.set_fallback_icon(super::APP_ICON));
    let installed = app.icon().expect("fallback icon installed");
    assert!(installed.size().width > 0.0);
    assert!(!app.set_fallback_icon(b"not-an-image"));
    assert!(app.icon().is_some_and(|current| current.size() == installed.size()));
    app.set_icon(prior.as_deref());

    let root = root_window(settings);
    settings.router.navigate(Category::General);
    {
        let pages = settings.router.pages.borrow();
        let general = pages[Category::General.index()].as_ref().unwrap().view.ns_view();
        assert!(shows(general, "Startup"));
        assert!(!shows(general, "Window behavior"));
    }
    assert!(named::<NSSwitch>(&root, "Start with tiling disabled").is_some());
    assert!(named::<NSSwitch>(&root, "Persist state between restarts").is_some());
    assert!(named::<NSSwitch>(&root, "Animate window changes").is_none());

    let sidebar = named::<NSTableView>(&root, "Settings categories").unwrap();
    let animations = navigation_row(&sidebar, "Animations");
    assert_eq!(animations, navigation_row(&sidebar, "Rules") + 1);
    assert!(animations < navigation_row(&sidebar, "Keyboard"));

    let original = settings.model().source.borrow().as_ref().clone();
    let mut source = original.clone();
    source.settings.animate = false;
    source.settings.animation_easing = AnimationEasing::Spring;
    settings.synchronize(source.clone());
    settings.router.navigate(Category::Animations);
    let related = named::<NSTableView>(&root, "Other animation settings").unwrap();
    assert_eq!(related.numberOfRows(), 2);
    let table_has =
        |text: &str| in_rows(&related, |cell| shows(cell, text).then_some(())).is_some();
    assert!(table_has("On") && table_has("Overview off"));
    let mut synced = source.clone();
    synced.settings.layout.scrolling.animate = Some(false);
    synced.settings.ui.mission_control.enabled = true;
    synced.settings.ui.mission_control.fade_enabled = true;
    synced.settings.ui.mission_control.fade_duration_ms = 250.0;
    settings.synchronize(synced);
    assert!(table_has("Off") && table_has("Fade · 250 ms"));
    settings.synchronize(source.clone());
    assert!(table_has("On") && table_has("Overview off"));
    for (index, page, control) in [
        (0, Category::Layouts, "Animate navigation"),
        (1, Category::Overview, "Fade transitions"),
    ] {
        select_row(&related, index);
        click(&related);
        assert_eq!(settings.router.selected.get(), page);
        assert!(named::<NSSwitch>(&root, control).is_some());
        settings.router.navigate(Category::Animations);
        assert!(
            pending.try_recv().is_err(),
            "related links must not edit settings"
        );
    }
    let animate = named::<NSSwitch>(&root, "Animate window changes").unwrap();
    let curve = named::<NSControl>(&root, "Animation easing curve").unwrap();
    let easing = named::<NSPopUpButton>(&root, "Animation easing").unwrap();
    let duration = named::<NSSlider>(&root, "Animation duration").unwrap();
    let fps = named::<objc2_app_kit::NSTextField>(&root, "Frame rate limit").unwrap();
    let reduce = named::<NSSwitch>(&root, "Respect system Reduce Motion").unwrap();
    let replay = named::<NSButton>(&root, "Replay animation preview").unwrap();
    let preview = named::<NSButton>(&root, "Preview animation").unwrap();
    assert!(!curve.isEnabled());
    assert!(!easing.isEnabled() && !duration.isEnabled() && !fps.isEnabled());
    assert!(reduce.isEnabled());

    let mut commit = |source: &mut ConfigSource| {
        let finish = apply_edit(pending.try_recv().unwrap(), source);
        finish(Ok(()));
        settings.synchronize(source.clone());
    };
    animate.setState(1);
    click(&animate);
    commit(&mut source);
    assert!(source.settings.animate);
    assert!(easing.isEnabled() && duration.isEnabled() && fps.isEnabled());
    assert!(curve.isEnabled());
    press(
        &curve,
        124,
        "\u{f703}",
        objc2_app_kit::NSEventModifierFlags::empty(),
    );
    commit(&mut source);
    assert_eq!(source.settings.animation_easing, AnimationEasing::EaseInOut);
    assert_eq!(
        easing.indexOfSelectedItem(),
        AnimationEasing::EaseInOut.config_choice_index() as isize
    );
    choose(&easing, AnimationEasing::Spring.config_choice_index() as isize);
    commit(&mut source);
    assert_eq!(source.settings.animation_easing, AnimationEasing::Spring);
    root.layoutSubtreeIfNeeded();
    let x_before = curve.convertRect_toView(curve.bounds(), Some(&root)).origin.x;
    choose(
        &easing,
        AnimationEasing::EaseOutCubic.config_choice_index() as isize,
    );
    commit(&mut source);
    assert_eq!(source.settings.animation_easing, AnimationEasing::EaseOutCubic);
    root.layoutSubtreeIfNeeded();
    let x_after = curve.convertRect_toView(curve.bounds(), Some(&root)).origin.x;
    assert!((x_after - x_before).abs() < 0.5);
    let frames = || -> Vec<CGRect> {
        let container = preview
            .subviews()
            .iter()
            .find(|view| view.subviews().len() == 3)
            .expect("preview window container");
        container
            .subviews()
            .iter()
            .map(|view| {
                let layer = view.layer().unwrap();
                // Illustration windows contain only the body, separator and three dots.
                let parts = unsafe { layer.sublayers() }.unwrap();
                assert_eq!(parts.len(), 5);
                let bounds = view.bounds().size;
                let body = parts.objectAtIndex(0).frame();
                assert!(body.origin.x > 0.0 && body.origin.y > 0.0);
                assert!(body.size.width > 0.0 && body.size.height > 0.0);
                assert!(body.origin.x + body.size.width < bounds.width);
                assert!(body.origin.y + body.size.height < bounds.height);
                for i in 2..5 {
                    let dot = parts.objectAtIndex(i).frame();
                    assert_eq!(dot.size, CGSize::new(4.0, 4.0));
                    assert!(dot.origin.x >= 0.0 && dot.origin.y >= 0.0);
                    assert!(dot.origin.x + dot.size.width <= bounds.width);
                    assert!(dot.origin.y + dot.size.height <= bounds.height);
                }
                view.frame()
            })
            .collect()
    };
    let mut before = frames();
    for button in [&replay, &preview, &replay, &preview] {
        unsafe { button.performClick(None) };
        let after = frames();
        for (old, new) in before.iter().zip(&after) {
            assert_ne!(old, new, "each miniature window must move or resize");
        }
        before = after;
    }
    assert!(
        pending.try_recv().is_err(),
        "preview actions must not edit settings"
    );
    settings.router.navigate(Category::General);
    settings.synchronize(original);
}

/// Exercises the native controls at the edit boundary: each destination must still
/// submit its existing config key, and acknowledged changes drive dependent controls.
fn interface_controls(settings: &Settings, pending: &mut UnboundedReceiver<Request>) {
    use crate::common::config::{
        ConfigDocument, HorizontalPlacement, MenuBarDisplayMode, TextIndicatorStyle,
    };
    let original = settings.model().source.borrow().as_ref().clone();
    let mut source = original.clone();
    let root = root_window(settings);
    let commit = |source: &mut ConfigSource, pending: &mut UnboundedReceiver<Request>| {
        let request = pending.try_recv().expect("a native control submits its edit");
        let finish = apply_edit(request, source);
        finish(Ok(()));
        settings.synchronize(source.clone());
        assert!(
            pending.try_recv().is_err(),
            "acknowledgement never submits another edit"
        );
    };
    let toggle = |title: &str, value: bool| {
        let control = named::<NSSwitch>(&root, title).unwrap();
        control.setState(if value { 1 } else { 0 });
        click(&control);
    };
    settings.router.navigate(Category::MenuBar);
    toggle("Show menu bar indicator", true);
    commit(&mut source, pending);
    let mode = named::<NSPopUpButton>(&root, "Workspaces to show").unwrap();
    let text_indicator_style = named::<NSPopUpButton>(&root, "Text indicator appearance").unwrap();
    assert!(mode.isEnabled());
    assert!(!text_indicator_style.isEnabled());
    choose(&mode, 1);
    commit(&mut source, pending);
    assert_eq!(source.settings.ui.menu_bar.mode, MenuBarDisplayMode::Active);
    source.virtual_workspaces.workspace_names = vec!["Code.Review".into(), "Reading Room".into()];
    settings.synchronize(source.clone());
    let code = named::<NSButton>(&root, "Code.Review").unwrap();
    let reading = named::<NSButton>(&root, "Reading Room").unwrap();
    assert!(!code.isEnabled() && !reading.isEnabled());
    source.settings.ui.menu_bar.display_style = crate::common::config::WorkspaceDisplayStyle::Text;
    settings.synchronize(source.clone());
    assert!(code.isEnabled() && reading.isEnabled());
    assert!(text_indicator_style.isEnabled());
    choose(&text_indicator_style, 1);
    commit(&mut source, pending);
    assert_eq!(
        source.settings.ui.menu_bar.text_indicator_style,
        TextIndicatorStyle::Badge
    );
    let preview = named::<NSImageView>(&root, "Code.Review").expect("named label badge preview");
    assert!(preview.isAccessibilityElement());
    assert!(preview.image().unwrap().isTemplate());
    let window = settings.window.ns_window();
    window.orderFront(None);
    let pick = |button: &NSButton, query: &str, name: &str| {
        root.layoutSubtreeIfNeeded();
        button.scrollRectToVisible(button.bounds());
        unsafe { button.performClick(None) };
        let field = NSApplication::sharedApplication(settings.router.ui.mtm())
            .windows()
            .iter()
            .filter(|w| w.isVisible())
            .filter_map(|w| w.contentView())
            .find_map(|v| named::<objc2_app_kit::NSSearchField>(&v, "Search symbols"))
            .expect("symbol popover");
        let content = field.window().unwrap().contentView().unwrap();
        if !query.is_empty() {
            change_text(&field, query);
        }
        content.layoutSubtreeIfNeeded();
        unsafe { action(&content, name).expect(name).performClick(None) };
    };
    pick(&code, "HAMMER fill", "hammer.fill");
    commit(&mut source, pending);
    assert!(code.image().is_some());
    pick(&reading, "", "book");
    commit(&mut source, pending);
    let preview = named::<NSImageView>(&root, "Reading Room").expect("named symbol badge preview");
    assert!(preview.isAccessibilityElement());
    assert_eq!(code.title().to_string(), "hammer.fill");
    pick(&code, "", "Use Name");
    commit(&mut source, pending);
    assert!(code.image().is_none());
    window.orderOut(None);
    assert_eq!(
        source.settings.ui.menu_bar.workspace_symbols,
        [("Reading Room".into(), "book".into())].into()
    );
    toggle("Show menu bar indicator", false);
    commit(&mut source, pending);
    assert!(!mode.isEnabled());
    assert!(!text_indicator_style.isEnabled());

    settings.router.navigate(Category::Overview);
    assert!(named::<NSButton>(&root, "Check Screen Recording Access…").is_some());
    toggle("Enabled", true);
    commit(&mut source, pending);
    toggle("Window previews", false);
    commit(&mut source, pending);
    assert!(!source.settings.ui.mission_control.window_previews);
    toggle("Fade transitions", true);
    commit(&mut source, pending);
    let duration = named::<objc2_app_kit::NSStepper>(&root, "Animation duration").unwrap();
    assert!(duration.isEnabled());
    toggle("Fade transitions", false);
    commit(&mut source, pending);
    assert!(!duration.isEnabled());

    let windows = NSApplication::sharedApplication(settings.router.ui.mtm()).windows().len();
    settings.router.navigate(Category::StackTabs);
    assert_eq!(
        NSApplication::sharedApplication(settings.router.ui.mtm()).windows().len(),
        windows,
        "the actual tab component embeds without allocating any preview windows"
    );
    toggle("Enabled", true);
    commit(&mut source, pending);
    let placement = named::<NSSegmentedControl>(&root, "Horizontal placement").unwrap();
    placement.setSelectedSegment(1);
    click(&placement);
    commit(&mut source, pending);
    assert_eq!(
        source.settings.ui.stack_line.horiz_placement,
        HorizontalPlacement::Bottom
    );
    let vertical = named::<NSSegmentedControl>(&root, "Vertical placement").unwrap();
    vertical.setSelectedSegment(1);
    click(&vertical);
    commit(&mut source, pending);
    assert_eq!(
        source.settings.ui.stack_line.vert_placement,
        crate::common::config::VerticalPlacement::Right
    );
    for (title, value) in [("Thickness", 44.0), ("Spacing", 12.0)] {
        let slider = named::<NSSlider>(&root, title).unwrap();
        slider.setDoubleValue(value);
        click(&slider);
        commit(&mut source, pending);
    }
    assert_eq!(source.settings.ui.stack_line.thickness, 44.0);
    assert_eq!(source.settings.ui.stack_line.spacing, 12.0);
    root.layoutSubtreeIfNeeded();
    let tab = named::<NSButton>(&root, "Terminal").unwrap();
    unsafe {
        tab.performClick(None);
    }
    assert_eq!(
        tab.state(),
        1,
        "selecting a preview tab updates its active state"
    );
    assert!(
        pending.try_recv().is_err(),
        "example tabs never edit real settings or select real windows"
    );
    // A failed save must discard the transient slider preview, even with no new
    // source revision arriving from ConfigActor.
    let bar = named::<NSView>(&root, "Horizontal stack example").unwrap();
    let thickness = named::<NSSlider>(&root, "Thickness").unwrap();
    thickness.setDoubleValue(48.0);
    click(&thickness);
    root.layoutSubtreeIfNeeded();
    assert_eq!(bar.frame().size.height, 48.0);
    let rejected = pending.try_recv().unwrap();
    (rejected.finish)(Err("The configuration could not be saved.".into()));
    root.layoutSubtreeIfNeeded();
    assert_eq!(bar.frame().size.height, source.settings.ui.stack_line.thickness);
    let reset = named::<NSButton>(&root, "Reset preview").unwrap();
    unsafe {
        reset.performClick(None);
    }
    assert_eq!(tab.state(), 0, "reset restores the first example window");
    toggle("Enabled", false);
    commit(&mut source, pending);
    assert!(!placement.isEnabled());
    assert!(named::<NSButton>(&root, "Terminal").is_none());
    // Use the real configuration document serializer/parser, not a preview state.
    let mut document = ConfigDocument::default();
    document
        .update(|current| current.settings.ui = source.settings.ui.clone())
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("rift.toml");
    document.save(&path).unwrap();
    let loaded = ConfigDocument::read(&path).unwrap().source().unwrap();
    assert_eq!(loaded.settings.ui, source.settings.ui);
    settings.synchronize(original);
    settings.router.navigate(Category::General);
}

/// Unattended restarts recommend saving the layout, once, and only when it isn't saved.
pub fn run_update_settings(ui: Ui) {
    let (requests, mut pending) = tokio::sync::mpsc::unbounded_channel();
    let mut source = source();
    source.settings.persist_state_between_restarts = false;
    let path = "/tmp/native-updates-test.toml".into();
    let settings = Settings::new(ui, source.clone(), path, vec![], vec![], requests, || {});
    let window = settings.window.ns_window();
    let restart = {
        let id = schema::setting_identifier::<crate::common::config::Settings>(
            "auto_restart_after_updates",
        );
        find_where(&window.contentView().unwrap(), &|input: &NSSwitch| {
            use objc2_app_kit::NSUserInterfaceItemIdentification;
            input.identifier().is_some_and(|value| value.to_string() == id)
        })
        .unwrap()
    };
    assert!(!restart.isEnabled(), "a local build cannot update itself");
    for reason in ["installed with Homebrew", "rift service start"] {
        let shown =
            |label: &objc2_app_kit::NSTextField| label.stringValue().to_string().contains(reason);
        assert!(
            find_where(&window.contentView().unwrap(), &shown).is_some(),
            "{reason}"
        );
    }
    let toggle = |on: bool| {
        restart.setState(isize::from(on));
        click(&restart);
    };
    let mut apply = |source: &mut ConfigSource| {
        let Action::Edit(edit) = pending.try_recv().expect("an edit").action else {
            panic!("edit action")
        };
        edit(source).unwrap();
        settings.synchronize(source.clone());
    };

    toggle(true);
    apply(&mut source);
    assert!(source.settings.auto_restart_after_updates);
    let sheet = window.attachedSheet().expect("a recommendation to persist state");
    let accept = find_where(&sheet.contentView().unwrap(), &|button: &NSButton| {
        button.title().to_string() == "Turn On"
    });
    unsafe { accept.unwrap().performClick(None) };
    for _ in 0..100 {
        if window.attachedSheet().is_none() {
            break;
        }
        objc2_foundation::NSRunLoop::currentRunLoop()
            .runUntilDate(&objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.02));
    }
    apply(&mut source);
    assert!(source.settings.persist_state_between_restarts);

    toggle(false);
    apply(&mut source);
    toggle(true);
    apply(&mut source);
    assert!(window.attachedSheet().is_none(), "already persisted");
    window.orderOut(None);
}

/// Exercise the real About controls without network access, including a report
/// delivered after teardown. This catches lost/strong callbacks and stuck checking UI.
pub fn run_about(ui: Ui) {
    use objc2_app_kit::NSTextField;
    let (model, env, page, button, status, pending_update) = autoreleasepool(|_| {
        let (settings, mut pending) = open_settings(ui, source());
        let window = settings.window.ns_window();
        let content = window.contentView().unwrap();
        window.setContentSize(CGSize::new(1120.0, 720.0));
        content.layoutSubtreeIfNeeded();
        let frame = window.frame();
        settings.router.navigate(Category::About);
        content.layoutSubtreeIfNeeded();
        window.displayIfNeeded();
        assert_eq!(window.frame(), frame, "opening About preserves the window frame");
        assert!(
            pending.try_recv().is_err(),
            "opening About never checks the network"
        );
        let pending = RefCell::new(pending);
        let page = settings.router.pages.borrow()[Category::About.index()]
            .as_ref()
            .unwrap()
            .view
            .clone();
        let updates = named::<NSTableView>(page.ns_view(), "Automatic updates").unwrap();
        assert!(
            updates.frame().size.width > 648.0,
            "About fills the wider detail pane"
        );
        let button = named::<NSButton>(page.ns_view(), "Check for Updates…").unwrap();
        let status = named::<NSTextField>(page.ns_view(), "Update status").unwrap();
        let click = || {
            self::click(&button);
            let request = pending.borrow_mut().try_recv().expect("one update request per click");
            let Action::Update(operation, report) = request.action else {
                panic!("update action")
            };
            (request.finish)(Ok(()));
            assert!(!button.isEnabled(), "one operation at a time");
            (operation, report)
        };
        let shows = |title: &str, action: &str, enabled: bool| {
            assert_eq!(status.stringValue().to_string(), title);
            assert_eq!(button.title().to_string(), action);
            assert_eq!(button.isEnabled(), enabled);
        };
        let release = Release {
            version: "9.9.9".into(),
            size: None,
        };

        let (operation, report) = click();
        assert!(matches!(operation, Operation::Check));
        report(Status::Checking);
        shows("Checking for updates…", "Check for Updates…", false);
        report(Status::Failed("Offline".into()));
        shows("Couldn’t check for updates", "Try Again", true);

        let (operation, report) = click();
        assert!(matches!(operation, Operation::Check), "retry what failed");
        report(Status::Current);
        shows("Rift is up to date", "Check for Updates…", true);

        click().1(Status::Available {
            release: release.clone(),
            installable: true,
        });
        shows("Rift 9.9.9 is available", "Update", true);
        let (operation, report) = click();
        assert!(matches!(operation, Operation::Install(release) if release.version == "9.9.9"));
        report(Status::Updating("9.9.9".into(), Progress::Preparing));
        let bar = named::<objc2_app_kit::NSProgressIndicator>(page.ns_view(), "Update progress");
        let bar = bar.unwrap();
        assert!(!bar.isHidden() && bar.isIndeterminate());
        report(Status::Updating("9.9.9".into(), Progress::Downloading(0.4)));
        assert!(!bar.isIndeterminate() && bar.doubleValue() == 0.4);
        assert_eq!(status.stringValue().to_string(), "Updating to Rift 9.9.9");
        assert!(button.isHidden() && !button.isEnabled());
        report(Status::Failed("Homebrew is busy".into()));
        assert!(bar.isHidden());
        shows("Couldn’t update Rift", "Try Again", true);

        let (operation, report) = click();
        assert!(matches!(operation, Operation::Install(_)), "retry what failed");
        report(Status::Ready {
            version: "9.9.9".into(),
            can_restart: true,
        });
        shows("Rift 9.9.9 is ready", "Restart Rift", true);
        let (operation, report) = click();
        assert!(matches!(operation, Operation::Restart));
        // Without the service, Rift cannot relaunch itself; offer only another check.
        report(Status::Ready {
            version: "9.9.9".into(),
            can_restart: false,
        });
        shows("Rift 9.9.9 is ready", "Check for Updates…", true);
        let mut pending = pending.into_inner();
        assert!(
            pending.try_recv().is_err(),
            "reports never start another operation"
        );
        // A second request stays pending while its entire Settings hierarchy closes.
        self::click(&button);
        let request = pending.try_recv().unwrap();
        let weak = (
            Rc::downgrade(settings.model()),
            Rc::downgrade(&settings.model().env),
            objc2::rc::Weak::new(page.ns_view()),
            objc2::rc::Weak::new(&*button),
            objc2::rc::Weak::new(&*status),
        );
        settings.window.ns_window().close();
        drop(settings);
        (weak.0, weak.1, weak.2, weak.3, weak.4, request)
    });
    assert!(model.upgrade().is_none());
    assert!(
        env.upgrade().is_none(),
        "pending update work must not retain the environment"
    );
    autoreleasepool(|_| {
        objc2_foundation::NSRunLoop::currentRunLoop()
            .runUntilDate(&objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.05));
    });
    assert!(
        page.load().is_none(),
        "pending update work must not retain the page"
    );
    assert!(button.load().is_none());
    assert!(status.load().is_none());
    let Action::Update(_, report) = pending_update.action else {
        panic!("update action")
    };
    report(Status::Failed("A late result after Settings closed".into()));
    (pending_update.finish)(Ok(()));
}

fn source() -> ConfigSource {
    ConfigSource {
        settings: crate::common::config::Config::default().settings,
        keys: Default::default(),
        binding_modes: Default::default(),
        virtual_workspaces: Default::default(),
        modifier_combinations: Default::default(),
    }
}

// Open the real Add Rule sheet before runtime discovery completes: late inventory must
// redraw its native list without changing the draft or requiring another search keystroke.
fn late_runtime_populates_picker(settings: &Settings, pending: &mut UnboundedReceiver<Request>) {
    settings.router.navigate(Category::Rules);
    let add = settings
        .window
        .toolbar()
        .ns_toolbar()
        .items()
        .iter()
        .filter_map(|item| item.view())
        .find_map(|view| {
            find_where(&view, &|button: &NSButton| button.title().to_string() == "Add")
        })
        .expect("Add App Rule toolbar button");
    click(&add);
    let window = settings.model().sheet.borrow().as_ref().unwrap().ns_window().retain();
    let change =
        named::<objc2_app_kit::NSButton>(&window.contentView().unwrap(), "Change…").unwrap();
    click(&change);
    let picker = NSApplication::sharedApplication(settings.router.ui.mtm())
        .windows()
        .iter()
        .filter(|candidate| {
            candidate.windowNumber() != window.windowNumber()
                && candidate.windowNumber() != settings.window.ns_window().windowNumber()
        })
        .filter_map(|candidate| candidate.contentView())
        .find(|content| find::<NSTableView>(content).is_some())
        .expect("application picker popover");
    let list = find::<NSTableView>(&picker).unwrap();
    let search = find::<objc2_app_kit::NSSearchField>(&picker).unwrap();
    picker.layoutSubtreeIfNeeded();
    let field = search.frame();
    let size = picker.bounds().size;
    assert!(
        field.origin.x >= 8.0 && size.width - field.origin.x - field.size.width >= 8.0,
        "leave room for the search field focus ring"
    );
    let results = list.enclosingScrollView().unwrap();
    assert!(results.bounds().size.height >= 5.0 * list.rowHeight() - 1.0);
    assert_eq!(list.numberOfRows(), 0);
    settings.refresh_applications(vec![rift_protocol::ApplicationData {
        pid: 1,
        bundle_id: Some("dev.test.Late".into()),
        name: "Late".into(),
        is_frontmost: false,
        window_count: 1,
    }]);
    assert_eq!(list.numberOfRows(), 1, "late runtime populates an open picker");
    picker.layoutSubtreeIfNeeded();
    assert_eq!(picker.bounds().size, size);
    change_text(&search, "no matches");
    assert_eq!(list.numberOfRows(), 0);
    change_text(&search, "dev.test");
    assert_eq!(list.numberOfRows(), 1);
    select_row(&list, 0);
    let draft = settings.model().sheet_model.borrow().as_ref().unwrap().clone();
    assert_eq!(
        draft
            .source
            .borrow()
            .virtual_workspaces
            .app_rules
            .last()
            .unwrap()
            .app_id
            .as_deref(),
        Some("dev.test.Late")
    );
    settings.refresh_applications(vec![]);
    assert_eq!(list.numberOfRows(), 0, "removed apps leave the picker");
    assert_eq!(
        draft
            .source
            .borrow()
            .virtual_workspaces
            .app_rules
            .last()
            .unwrap()
            .app_id
            .as_deref(),
        Some("dev.test.Late"),
        "inventory refresh preserves the chosen matcher"
    );
    // Verify resizable (primary), optional floating, percentage size, and FFM controls in the open rule sheet.
    let content = sheet_view(&settings);
    let rule = || draft.source.borrow().virtual_workspaces.app_rules.last().unwrap().clone();
    let resizable = named::<NSPopUpButton>(&content, "Resizable").unwrap();
    assert!(
        named::<objc2_app_kit::NSTextField>(&content, "Title regex").is_none(),
        "Advanced matching starts collapsed when unused"
    );
    choose(&resizable, 2);
    assert_eq!(rule().is_resizable, Some(false));
    unsafe {
        named::<NSButton>(&content, "Set initial size and position")
            .unwrap()
            .performClick(None)
    };

    let floating = named::<NSPopUpButton>(&content, "Floating").unwrap();
    let pos_x = named::<objc2_app_kit::NSTextField>(&content, "Horizontal position").unwrap();
    assert!(!pos_x.isEnabled());
    choose(&floating, 1);
    assert_eq!(rule().floating, Some(true));
    assert!(pos_x.isEnabled());

    let width_unit = named::<NSPopUpButton>(&content, "Width unit").unwrap();
    let width_field = editable(&named::<NSView>(&content, "Width").unwrap()).unwrap();
    choose(&width_unit, 1);
    width_field.setStringValue(&objc2_foundation::NSString::from_str("50"));
    unsafe {
        let note = objc2_foundation::NSNotification::notificationWithName_object(
            &objc2_foundation::NSString::from_str("NSControlTextDidEndEditingNotification"),
            Some(&*width_field),
        );
        let _: () =
            objc2::msg_send![&*width_field.delegate().unwrap(), controlTextDidEndEditing: &*note];
    }
    assert_eq!(
        rule().size.and_then(|s| s.resize()).and_then(|s| s.w),
        Some(crate::common::config::RuleSizeValue::Percent(50.0))
    );
    choose(&width_unit, 0);
    assert_eq!(
        rule().size.and_then(|s| s.resize()).and_then(|s| s.w),
        Some(crate::common::config::RuleSizeValue::Points(50.0))
    );

    choose(&floating, 2);
    assert_eq!(rule().floating, Some(false));
    assert!(!pos_x.isEnabled());

    let ffm = named::<NSPopUpButton>(&content, "Focus follows mouse").unwrap();
    choose(&ffm, 1);
    assert_eq!(rule().disable_focus_follows_mouse, Some(true));
    choose(&ffm, 2);
    assert_eq!(rule().disable_focus_follows_mouse, Some(false));

    settings.model().close_sheet();
    settings.router.navigate(Category::General);
    while let Ok(request) = pending.try_recv() {
        assert!(
            matches!(request.action, Action::RefreshRuntime),
            "discovery must not edit config"
        );
    }
}

/// Hidden-window visual fixture: captures actual AppKit content without activation or presentation.
pub fn render(
    ui: Ui,
    dark: bool,
    small: bool,
    scope: Option<usize>,
    page: Option<usize>,
    viewport: Option<CGSize>,
    path: &str,
) {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
        NSBitmapImageFileType,
    };
    use objc2_foundation::{NSDictionary, NSString};
    let capture = |view: &NSView, rect: CGRect, path: &str| {
        let bitmap = view.bitmapImageRepForCachingDisplayInRect(rect).unwrap();
        view.cacheDisplayInRect_toBitmapImageRep(rect, &bitmap);
        let png = unsafe {
            bitmap.representationUsingType_properties(
                NSBitmapImageFileType::PNG,
                &NSDictionary::new(),
            )
        }
        .unwrap();
        assert!(png.writeToFile_atomically(&NSString::from_str(path), true));
    };
    let (requests, mut pending) = tokio::sync::mpsc::unbounded_channel();
    let mut snapshot = source();
    if page == Some(Category::Keyboard.index()) && scope == Some(35) {
        snapshot.keys.clear();
        snapshot.binding_modes.clear();
        snapshot.modifier_combinations.clear();
    }
    if page == Some(Category::MenuBar.index()) {
        snapshot.settings.ui.menu_bar.enabled = true;
        snapshot.settings.ui.menu_bar.show_empty = true;
        if scope == Some(9) {
            snapshot.settings.ui.menu_bar.display_style =
                crate::common::config::WorkspaceDisplayStyle::Label;
            snapshot.settings.ui.menu_bar.active_label =
                crate::common::config::ActiveWorkspaceLabel::Name;
        }
    }
    if page == Some(Category::Animations.index()) {
        snapshot.settings.animate = scope != Some(10);
        if scope == Some(11) {
            snapshot.settings.animation_easing =
                crate::common::config::AnimationEasing::EaseOutCubic;
            snapshot.settings.animation_duration = 0.35;
            snapshot.settings.animation_fps = 30.0;
        }
    }
    if page == Some(Category::Gestures.index()) {
        // 50: Scrolling, 51: Overview while it is off, 52: Overview with its sensitivity.
        snapshot.settings.gestures.enabled = true;
        snapshot.settings.layout.scrolling.gestures.enabled = scope == Some(50);
        let overview = &mut snapshot.settings.ui.mission_control;
        overview.enabled = scope != Some(51);
        overview.gestures.enabled = true;
    }
    if page == Some(Category::StackTabs.index()) {
        if scope == Some(10) {
            snapshot.settings.ui.stack_line.enabled = false;
        }
        if scope == Some(11) {
            let tabs = &mut snapshot.settings.ui.stack_line;
            tabs.horiz_placement = crate::common::config::HorizontalPlacement::Bottom;
            tabs.vert_placement = crate::common::config::VerticalPlacement::Right;
            tabs.thickness = 40.0;
            tabs.spacing = 12.0;
        }
    }
    if page == Some(Category::MenuBar.index()) && scope == Some(12) {
        snapshot.settings.ui.menu_bar.enabled = false;
    }
    if page == Some(Category::Keyboard.index()) && scope != Some(35) {
        snapshot.keys = defaults().keys.clone();
        snapshot.modifier_combinations = defaults().modifier_combinations.clone();
    }
    if page == Some(Category::Overview.index()) && matches!(scope, Some(13..=16)) {
        snapshot.settings.ui.mission_control.enabled = true;
        snapshot.settings.ui.mission_control.fade_enabled = true;
    }
    if scope == Some(7) {
        snapshot.settings.layout.gaps.outer.top = 5.0;
    }
    let mut displays = vec![];
    // 20..=23: a workspace sheet's Display row, per-display, global, pinned to a
    // disconnected display, and entering a display by hand.
    let workspace_sheet = matches!(scope, Some(20..=23));
    if matches!(scope, Some(21..=23)) {
        snapshot.virtual_workspaces.mode = crate::common::config::WorkspaceMode::Global;
    }
    if scope == Some(22) {
        snapshot.virtual_workspaces.workspace_rules.push(
            crate::common::config::WorkspaceLayoutRule {
                workspace: crate::common::config::WorkspaceSelector::Index(1),
                layout: None,
                display: Some(vec![
                    "builtin".into(),
                    "right".into(),
                    "37D8832A-2D66-02CA-B9F7-8F30A301B230".into(),
                ]),
            },
        );
    }
    if scope == Some(8) || workspace_sheet {
        snapshot.settings.layout.gaps.outer.top = 5.0;
        for (id, uuid, name) in [
            (1, "studio", "Studio Display"),
            (2, "builtin", "Built-in Retina Display"),
        ] {
            displays.push(ScreenInfo {
                id: crate::sys::screen::ScreenId::new(id),
                frame: CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1512.0, 982.0)),
                is_builtin: false,
                backing_scale: 2.0,
                display_uuid: uuid.into(),
                name: Some(name.into()),
                space: None,
            });
        }
        let gaps = &mut snapshot.settings.layout.gaps;
        let mut inner = gaps.inner.clone();
        inner.horizontal = 12.0;
        inner.vertical = 12.0;
        gaps.per_display.entry("studio".into()).or_default().inner = Some(inner);
        let widths = snapshot
            .settings
            .layout
            .scrolling
            .per_display
            .entry("studio".into())
            .or_default();
        widths.column_width_ratio = Some(0.5);
        snapshot
            .settings
            .layout
            .scrolling
            .per_display
            .entry("5A0C3D2E-OLD".into())
            .or_default()
            .max_column_width_ratio = Some(0.9);
    }
    snapshot.settings.ui.menu_bar.layout_folder = "/Users/atticus/.config/rift/layouts".into();
    snapshot.settings.run_on_start = vec!["sketchybar --reload".into()];
    snapshot
        .virtual_workspaces
        .app_rules
        .push(crate::common::config::AppWorkspaceRule {
            app_id: Some("com.example.Tool".into()),
            floating: Some(true),
            ..Default::default()
        });
    snapshot
        .virtual_workspaces
        .app_rules
        .push(crate::common::config::AppWorkspaceRule {
            app_id: Some("org.mozilla.firefox".into()),
            workspace: Some(crate::common::config::WorkspaceSelector::Name(
                "Communication".into(),
            )),
            focus: true,
            ..Default::default()
        });
    let settings = Settings::new(
        ui,
        snapshot,
        "/tmp/native-settings-preview.toml".into(),
        displays,
        vec![],
        requests,
        || {},
    );
    settings
        .router
        .navigate(page.map_or(Category::Layouts, |page| CATEGORIES[page].0));
    if let Some(scope) = scope {
        match scope {
            7 => settings.router.layouts().select_target(layouts::Target::Spacing),
            8 => settings.router.layouts().select_target(layouts::Target::Displays),
            1..=6 => settings.router.layouts().select_target(layouts::Target::Layout(
                crate::common::config::LayoutMode::from_config_choice(scope - 1).unwrap(),
            )),
            50 => settings.router.gestures().select_target(gestures::Target::Scrolling),
            51 | 52 => settings.router.gestures().select_target(gestures::Target::Overview),
            _ => {}
        }
    }
    let window = settings.window.ns_window();
    window.setAppearance(
        NSAppearance::appearanceNamed(unsafe {
            if dark {
                NSAppearanceNameDarkAqua
            } else {
                NSAppearanceNameAqua
            }
        })
        .as_deref(),
    );
    if workspace_sheet {
        // Mirror record_editor's sheet chrome in an unpresented window.
        let page = super::editors::workspace_detail(ui, settings.model(), 1);
        page.synchronize(settings.model());
        let content = VStack::new(&ui)
            .insets(Insets {
                top: 24.0,
                left: 24.0,
                bottom: 20.0,
                right: 24.0,
            })
            .spacing(16.0)
            .push(SectionTitle::new(&ui, "Workspace 2"))
            .push(page.view.clone())
            .push(SheetActions::new(&ui));
        let sheet = cgs::ui::window::Window::new(&ui).title("Workspace 2").content(content);
        let sheet_window = sheet.ns_window();
        sheet_window.setAppearance(window.appearance().as_deref());
        let view = sheet_window.contentView().unwrap();
        if scope == Some(23) {
            let add = named::<NSButton>(&view, "Add Display Preference").unwrap();
            let menu = add.menu().unwrap();
            menu.performActionForItemAtIndex(menu.numberOfItems() - 1);
        }
        view.layoutSubtreeIfNeeded();
        sheet_window.setContentSize(CGSize::new(
            viewport.map_or(480.0, |size| size.width),
            view.fittingSize().height,
        ));
        // Capture the frame view so the window background is drawn, as below.
        let view = unsafe { view.superview() }.unwrap_or(view);
        view.layoutSubtreeIfNeeded();
        capture(&view, view.bounds(), path);
        return;
    }
    // Hidden AppKit windows can adjust their fitting size as controls are inserted.
    // Capture the requested viewport after the selected editor has been mounted.
    window.setContentSize(viewport.unwrap_or(if small {
        CGSize::new(700.0, 420.0)
    } else {
        CGSize::new(880.0, 660.0)
    }));
    let content = window.contentView().unwrap();
    if page == Some(Category::Overview.index()) && matches!(scope, Some(14..=16)) {
        let recorder = named::<NSButton>(&content, "Change Zoom In shortcut").unwrap();
        click(&recorder);
        objc2_foundation::NSRunLoop::currentRunLoop()
            .runUntilDate(&objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.18));
        let hover = match scope {
            Some(15) => Some("Cancel recording and restore previous shortcut"),
            Some(16) => Some("Clear shortcut"),
            _ => None,
        };
        if let Some(hover) = hover {
            hover_shortcut_action(&named::<NSButton>(&content, hover).unwrap(), true);
        }
    }
    if scope == Some(52) {
        let sensitivity = named::<NSButton>(&content, "Sensitivity").unwrap();
        unsafe { sensitivity.performClick(None) };
    }
    fn invalidate_layout(view: &NSView) {
        view.setNeedsUpdateConstraints(true);
        view.setNeedsLayout(true);
        for child in view.subviews() {
            invalidate_layout(&child);
        }
    }
    for _ in 0..3 {
        invalidate_layout(&content);
        content.updateConstraintsForSubtreeIfNeeded();
        content.layoutSubtreeIfNeeded();
    }
    assert!(
        content.bounds().size.width
            <= window.contentRectForFrameRect(window.frame()).size.width + 1.0,
        "the native content must fit the requested viewport width"
    );
    if small {
        let sidebar = named::<NSTableView>(&content, "Settings categories").unwrap();
        let current = settings.router.current().title();
        sidebar.scrollRowToVisible(navigation_row(&sidebar, current) as isize);
    }
    // Each stage of an update, from available to failed.
    if page == Some(Category::About.index())
        && let Some(scope @ 40..=46) = scope
    {
        let button = named::<NSButton>(&content, "Check for Updates…").unwrap();
        click(&button);
        let Ok(Request {
            action: Action::Update(_, report),
            ..
        }) = pending.try_recv()
        else {
            panic!("update action")
        };
        let version = || "0.9.6".to_owned();
        report(match scope {
            40 => Status::Checking,
            41 => Status::Current,
            42 | 46 => Status::Available {
                release: Release { version: version(), size: None },
                installable: scope == 42,
            },
            43 => Status::Updating(version(), Progress::Downloading(0.64)),
            44 => Status::Ready {
                version: version(),
                can_restart: true,
            },
            _ => Status::Failed(
                "Couldn’t connect. Check your internet connection and try again.".into(),
            ),
        });
        content.layoutSubtreeIfNeeded();
    }
    if scope == Some(36) {
        let pages = settings.router.pages.borrow();
        let root = pages[settings.router.current().index()].as_ref().unwrap().view.ns_view();
        let scroll = find::<objc2_app_kit::NSScrollView>(root).unwrap();
        let clip = scroll.contentView();
        let mut bounds = clip.bounds();
        bounds.origin.y += 240.0;
        clip.scrollToPoint(clip.constrainBoundsRect(bounds).origin);
        scroll.reflectScrolledClipView(&clip);
        content.layoutSubtreeIfNeeded();
    }
    // Keyboard recording, catalog, key search, add editor and inline options.
    if page == Some(Category::Keyboard.index()) && matches!(scope, Some(30..=34 | 37 | 38)) {
        let header = settings
            .window
            .toolbar()
            .ns_toolbar()
            .items()
            .iter()
            .find(|item| item.itemIdentifier().to_string() == "cgs.page-filter")
            .unwrap()
            .view()
            .unwrap();
        let click = |title: &str| {
            self::click(&named::<NSButton>(&content, title).unwrap());
        };
        match scope {
            Some(30) => click("Shortcut for Move window Left"),
            Some(31) | Some(33) => {
                named::<NSPopUpButton>(&header, "Shortcut Set Actions")
                    .unwrap()
                    .menu()
                    .unwrap()
                    .performActionForItemAtIndex(1);
                if scope == Some(33) {
                    let catalog = sheet_view(&settings);
                    let table = find::<NSTableView>(&catalog).unwrap();
                    select_row(&table, navigation_row(&table, "Toggle floating"));
                    self::click(&named::<NSButton>(&catalog, "Continue").unwrap());
                }
            }
            Some(34 | 37 | 38) => {
                window.orderFront(None);
                if scope == Some(38) {
                    let search =
                        named::<objc2_app_kit::NSSearchField>(&content, "Filter shortcuts")
                            .unwrap();
                    change_text(&search, "Run command");
                    content.layoutSubtreeIfNeeded();
                }
                click(if scope == Some(38) {
                    "Edit Run command options"
                } else {
                    "Edit Toggle floating options"
                });
                if scope == Some(37) {
                    let size = NSApplication::sharedApplication(ui.mtm())
                        .windows()
                        .iter()
                        .filter_map(|window| window.contentView())
                        .find_map(|view| named::<NSPopUpButton>(&view, "Floating size"))
                        .unwrap();
                    choose(&size, 2);
                }
            }
            _ => {
                let search =
                    named::<objc2_app_kit::NSSearchField>(&content, "Filter shortcuts").unwrap();
                change_text(&search, "alt+h");
            }
        }
        for _ in 0..3 {
            invalidate_layout(&content);
            content.layoutSubtreeIfNeeded();
        }
    }
    let card = match scope {
        Some(7) => Some("Spacing"),
        Some(8) => Some("Display overrides"),
        _ => None,
    };
    let spacing_card = if let Some(card) = card {
        let view = unsafe { named::<NSButton>(&content, card).unwrap().superview() }.unwrap();
        view.scrollRectToVisible(view.bounds());
        Some(view)
    } else {
        None
    };
    // Include native window chrome without ordering the window on screen.
    let frame = if page == Some(Category::Keyboard.index()) && matches!(scope, Some(34 | 37 | 38)) {
        let popup = NSApplication::sharedApplication(ui.mtm())
            .windows()
            .iter()
            .filter_map(|window| window.contentView())
            .find(|view| {
                if scope == Some(38) {
                    named::<objc2_app_kit::NSTextField>(view, "Parameter").is_some()
                } else {
                    named::<NSPopUpButton>(view, "Floating placement").is_some()
                }
            })
            .expect("native options popover");
        unsafe { popup.superview() }.unwrap_or(popup)
    } else if page == Some(Category::Keyboard.index()) && matches!(scope, Some(31 | 33)) {
        let view = sheet_view(&settings);
        view.layoutSubtreeIfNeeded();
        unsafe { view.superview() }.unwrap_or(view)
    } else {
        unsafe { content.superview() }.unwrap_or(content)
    };
    frame.layoutSubtreeIfNeeded();
    capture(&frame, frame.bounds(), path);
    if let Some(card) = spacing_card {
        capture(
            &frame,
            card.convertRect_toView(card.bounds(), Some(&frame)),
            &format!("{path}.spacing.png"),
        );
    }
    // Sheets and popovers require an ordered parent; dismiss it after capture.
    if page == Some(Category::Keyboard.index()) && matches!(scope, Some(31 | 33 | 34 | 37 | 38)) {
        settings.model().close_sheet();
        window.orderOut(None);
    }
    assert!(!window.isVisible(), "rendering leaves no test window visible");
}
