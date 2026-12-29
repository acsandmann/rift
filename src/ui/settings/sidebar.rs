//! Settings destinations and navigation behavior.
use cgs::ui::Ui;
use cgs::ui::settings::{SettingsBadge, SettingsDestination, SettingsNavigation};
use cgs::ui::view::NativeView;

use super::{CATEGORIES, Category};

pub(super) type SettingsSidebar = SettingsNavigation<Category>;

pub(super) fn new(ui: &Ui, select: impl FnMut(Category) + 'static) -> SettingsSidebar {
    let destinations = CATEGORIES
        .into_iter()
        .map(|(id, title, symbol)| SettingsDestination {
            id,
            title,
            symbol,
            badge: match id {
                Category::General | Category::Advanced | Category::About => SettingsBadge::Gray,
                Category::Layouts => SettingsBadge::Blue,
                Category::Workspaces => SettingsBadge::Violet,
                Category::Rules => SettingsBadge::Brown,
                Category::Keyboard | Category::Mouse | Category::Gestures => SettingsBadge::Slate,
                Category::Animations
                | Category::MenuBar
                | Category::Overview
                | Category::StackTabs => SettingsBadge::Teal,
            },
            starts_group: matches!(
                id,
                Category::Keyboard | Category::MenuBar | Category::Advanced | Category::About
            ),
        })
        .collect();
    let navigation = SettingsNavigation::new(ui, destinations, select);
    navigation.identifier("rift.settings.navigation");
    navigation.accessibility_label("Settings categories");
    navigation
}
