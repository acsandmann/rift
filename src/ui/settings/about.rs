//! About: Rift's identity, its updates, and where to learn more.
use cgs::ui::app::Application;
use cgs::ui::collection::SettingsList;
use cgs::ui::image::{ImageView, image_from_bytes};
use cgs::ui::layout::{HStack, VStack};
use cgs::ui::settings::{Section, SettingsPage};
use cgs::ui::style::{Color, Font};
use cgs::ui::text::Label;
use cgs::ui::updates::UpdateCard;
use cgs::ui::view::NativeView;
use objc2_app_kit::{NSAccessibility, NSColor, NSFont, NSFontWeightSemibold};
use objc2_foundation::NSString;

use super::pages::centered;
use super::*;
use crate::sys::updates::UPDATES;

const RELEASES: &str = "https://github.com/acsandmann/rift/releases";

fn identity(ui: &Ui) -> VStack {
    ensure_app_icon(ui);
    let icon = Application::shared(ui).icon().or_else(|| image_from_bytes(APP_ICON)).unwrap();
    let icon = ImageView::new(ui, &icon);
    icon.width(96.0);
    icon.height(96.0);
    icon.ns_view().setAccessibilityElement(false);
    let name = Label::new(ui, "rift").font(&NSFont::systemFontOfSize_weight(28.0, unsafe {
        NSFontWeightSemibold
    }));
    let version = env!("CARGO_PKG_VERSION");
    let source = if UPDATES.homebrew().is_some() {
        " · Homebrew"
    } else {
        ""
    };
    let version = Label::new(ui, &format!("Version {version}{source}"))
        .font(&Font::caption())
        .color(&Color::tertiary_label())
        .selectable();
    VStack::new(ui)
        .spacing(4.0)
        .push(centered(ui, icon))
        .push(centered(ui, name))
        .push(centered(ui, version))
}

fn update_card(ui: &Ui, env: &Rc<Env>) -> Rc<UpdateCard> {
    let env = Rc::downgrade(env);
    UpdateCard::new(ui, &UPDATES, move |operation, report| {
        if let Some(env) = env.upgrade() {
            env.send(Action::Update(operation, report), Box::new(|_| {}));
        }
    })
}

/// How updates arrive, linking to the switches in General.
fn automatic_updates(f: &mut FormBuilder, model: &Rc<Model>) -> Rc<SettingsList<String>> {
    let env = Rc::downgrade(&model.env);
    let list = Rc::new(
        SettingsList::new(&f.ui, |_: &String| "Automatic updates".into(), String::clone)
            .navigation()
            .trailing_summary()
            .full_length()
            .on_open(move |_| {
                if let Some(env) = env.upgrade() {
                    env.open(LinkTarget {
                        page: Category::General,
                        layout: None,
                        section: "Updates",
                        title: "Automatically download updates",
                        identifier: Some(&schema::setting_identifier::<
                            crate::common::config::Settings,
                        >("auto_download_updates")),
                    });
                }
            }),
    );
    list.ns_table_view()
        .setAccessibilityLabel(Some(&NSString::from_str("Automatic updates")));
    f.sync_when(
        &list,
        |s| {
            let s = &s.settings;
            match (
                s.auto_download_updates,
                s.auto_install_updates,
                s.auto_restart_after_updates,
            ) {
                (false, ..) => "Off",
                (true, false, _) => "Download",
                (true, true, false) => "Download and install",
                (true, true, true) => "Install and restart",
            }
        },
        |list, summary| list.set_rows_if_changed(vec![(*summary).to_owned()]),
    );
    list
}

fn resources(ui: &Ui) -> Section {
    const RESOURCES: [(&str, &str, &str); 5] = [
        ("Documentation", "book", "https://rift.software/"),
        ("Release Notes", "clock.arrow.circlepath", RELEASES),
        (
            "Matrix Room",
            "bubble.left.and.bubble.right",
            "https://matrix.to/#/#rift:matrix.org",
        ),
        (
            "Report an Issue",
            "exclamationmark.bubble",
            "https://github.com/acsandmann/rift/issues/new",
        ),
        ("Sponsor Rift", "heart", "https://github.com/sponsors/acsandmann"),
    ];
    let list = SettingsList::new(
        ui,
        |item: &(&str, &str, &str)| item.0.to_owned(),
        |_| String::new(),
    )
    .external_links()
    .full_length()
    .symbols(|item| item.1.to_owned())
    .on_open(|index| {
        if let Some((_, _, url)) = RESOURCES.get(index) {
            Application::open(url);
        }
    });
    list.set_rows(RESOURCES.to_vec());
    Section::new(ui, "Resources").content(list)
}

fn credit(ui: &Ui) -> HStack {
    let caption =
        |text: &str| Label::new(ui, text).font(&Font::caption()).color(&Color::secondary_label());
    let heart = ImageView::symbol(ui, "heart.fill").unwrap();
    heart.width(11.0);
    heart.height(11.0);
    heart.ns_image_view().setContentTintColor(Some(&NSColor::systemRedColor()));
    heart.accessibility_label("love");
    let credit = HStack::new(ui)
        .spacing(4.0)
        .push(caption("made with"))
        .push(heart)
        .push(caption("by acsandmann"));
    centered(ui, credit)
}

pub(super) fn page(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    let update = Section::new(&ui, "Software Update")
        .content(update_card(&ui, &model.env))
        .content(automatic_updates(&mut f, model));
    f.finish(
        SettingsPage::new(&ui, "")
            .section(identity(&ui))
            .section(update)
            .section(resources(&ui))
            .section(credit(&ui)),
    )
}
