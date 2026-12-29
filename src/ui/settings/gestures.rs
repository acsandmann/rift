//! Trackpad gestures: a preview, one editor per gesture, and the settings they share.
use std::time::{Duration, Instant};

use Target::*;
use cgs::ui::controls::TrackpadAxis::{Horizontal, Vertical};
use cgs::ui::controls::*;
use cgs::ui::layout::{Disclosure, HStack, VStack};
use cgs::ui::motion::*;
use cgs::ui::settings::{PreviewStage, SettingsPage};
use cgs::ui::tabs::TabSelector;
use cgs::ui::text::Caption;
use cgs::ui::view::NativeControl;
use cgs::ui::{CGPoint, CGRect};
use objc2_app_kit::NSColor;

use super::*;
use crate::common::config::{FieldValue, GestureSettings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Workspaces,
    Scrolling,
    Overview,
}

const DESKTOP: CGSize = CGSize::new(164.0, 102.0);
/// How far along the gesture is when it isn’t playing.
const STILL: f64 = 0.55;
/// How long, in seconds, the gesture takes to play.
const GLIDE: f64 = 0.85;
/// The example windows’ x, y, width and height.
const WINDOWS: [[f64; 4]; 3] = [[6.0, 6.0, 90.0, 90.0], [100.0, 6.0, 58.0, 43.0], [
    100.0, 53.0, 58.0, 43.0,
]];

/// The part of the configuration the preview shows.
#[derive(Clone, Copy, PartialEq)]
struct Gesture {
    target: Target,
    /// The gesture’s own switch. Its pose is also off while Overview itself is.
    enabled: bool,
    pose: TrackpadPose,
}

impl Gesture {
    fn new(source: &ConfigSource, target: Target) -> Self {
        let (s, overview) = (&source.settings, &source.settings.ui.mission_control);
        let (g, strip, up) = (&s.gestures, &s.layout.scrolling.gestures, &overview.gestures);
        let (enabled, fingers, invert, distance) = match target {
            Workspaces => (g.enabled, g.fingers, g.invert_horizontal_swipe, g.distance_pct),
            Scrolling => (strip.enabled, strip.fingers, strip.invert_horizontal, 1.0),
            Overview => (up.enabled, up.fingers, up.invert_vertical, up.distance_pct),
        };
        let vertical = target == Overview;
        let pose = TrackpadPose {
            axis: if vertical { Vertical } else { Horizontal },
            fingers,
            // Workspaces follow the fingers, so the next one comes from a swipe left.
            inverted: invert != (target == Workspaces),
            // Useful distances are a small part of the trackpad, so spread them out.
            travel: distance.cbrt(),
            progress: STILL,
            enabled: enabled && (overview.enabled || !vertical),
        };
        Self { target, enabled, pose }
    }

    /// What its direction does. As in `actor::gesture`, swiping left opens the next
    /// workspace, and swiping right moves the view right along the strip.
    fn action(&self) -> &'static str {
        match (self.target, self.pose.inverted) {
            (Workspaces, true) => "Swipe left for the next workspace",
            (Workspaces, false) => "Swipe right for the next workspace",
            (Scrolling, false) => "Swipe right to see columns on the right",
            (Scrolling, true) => "Swipe left to see columns on the right",
            (Overview, false) => "Swipe up to open Overview",
            (Overview, true) => "Swipe down to open Overview",
        }
    }

    fn summary(&self) -> String {
        match self.enabled {
            true => fingers_text(self.pose.fingers),
            false => "Off".into(),
        }
    }

    fn caption(&self) -> String {
        match (self.enabled, self.pose.enabled) {
            (false, _) => "Off · Click Replay to preview".into(),
            (_, false) => "Overview is off".into(),
            _ => format!("{} · {}", self.summary(), self.action()),
        }
    }

    /// The desktop with the gesture at `t`.
    fn windows(&self, t: f64) -> Vec<PreviewWindow> {
        let ahead = if self.pose.inverted { 172.0 } else { -172.0 };
        let frames = match self.target {
            Workspaces => {
                let here = WINDOWS.map(|[x, y, w, h]| [x - ahead * t, y, w, h]);
                let next = ahead * (1.0 - t) + DESKTOP.width;
                [here, WINDOWS.map(|[x, y, w, h]| [next - x - w, y, w, h])].concat()
            }
            // Whichever way the fingers go, columns on the right come into view.
            Scrolling => [0.0, 1.0, 2.0, 3.0]
                .map(|column| [6.0 + 78.0 * (column - 2.0 * t), 6.0, 74.0, 90.0])
                .to_vec(),
            Overview => {
                // Windows shrink more than the space between their centers.
                let (size, apart) = (1.0 - 0.4 * t, 1.0 - 0.2 * t);
                let shrink = |at: f64, length: f64, middle: f64| {
                    middle + (at + length / 2.0 - middle) * apart - length * size / 2.0
                };
                WINDOWS
                    .map(|[x, y, w, h]| {
                        [shrink(x, w, 82.0), shrink(y, h, 51.0), w * size, h * size]
                    })
                    .to_vec()
            }
        };
        let frame = |[x, y, w, h]: [f64; 4]| CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));
        (0..).zip(frames).map(|(id, f)| PreviewWindow::new(id, frame(f))).collect()
    }
}

fn fingers_text(count: usize) -> String {
    format!("{count} finger{}", if count == 1 { "" } else { "s" })
}

/// The preview, the tabs that choose a gesture, its own settings, and the shared ones.
pub(super) struct Inspector {
    ui: Ui,
    model: Weak<Model>,
    root: RefCell<Option<Page>>,
    trackpad: TrackpadView,
    desktop: LayoutPreview,
    caption: Rc<Caption>,
    timer: FrameTimer,
    _accessibility: AccessibilityObserver,
    shown: Cell<Option<Gesture>>,
    started: Cell<Instant>,
    tabs: Rc<TabSelector>,
    host: Rc<PageHost>,
    selected: Cell<Target>,
    pages: RefCell<[Option<Page>; 3]>,
}

impl Inspector {
    pub fn new(ui: Ui, model: &Rc<Model>) -> Rc<Self> {
        Rc::new_cyclic(|weak: &Weak<Self>| {
            let with = |f: fn(&Rc<Self>)| {
                let weak = weak.clone();
                move || weak.upgrade().iter().for_each(f)
            };
            let trackpad = TrackpadView::new(&ui, CGSize::new(156.0, 98.0));
            let desktop = LayoutPreview::new(&ui, DESKTOP);
            // Windows slide in from beyond the desktop’s edges.
            desktop.ns_view().setClipsToBounds(true);
            let tooltip = "Click to replay gesture preview";
            let stage = PreviewStage::new(&ui, DESKTOP.height, tooltip, "Replay gesture preview")
                .card("Trackpad preview", &trackpad)
                .card("Desktop preview", &desktop)
                .on_replay(with(Self::replay));
            let select = with(|this| {
                let index = this.tabs.selected().unwrap_or(0);
                this.select_target([Workspaces, Scrolling, Overview][index]);
            });
            let tabs = TabSelector::new(&ui, &["Workspaces", "Scrolling", "Overview"]);
            let tabs = Rc::new(tabs.on_change(move |_| select()));
            tabs.accessibility_label("Gesture to configure");
            let host = Rc::new(PageHost::content_sized(&ui));
            let mut form = FormBuilder::new(ui, model);
            form.tooltips = true;
            let caption = stage.caption();
            let page = SettingsPage::new(&ui, "")
                .section(stage.into_section())
                .section(pages::centered(&ui, tabs.clone()))
                .section(host.clone())
                .section(feedback(&mut form));
            let refresh = with(Self::refresh);
            form.sync.push(Box::new(move |_| refresh()));
            Self {
                ui,
                model: Rc::downgrade(model),
                root: RefCell::new(Some(form.finish(page))),
                trackpad,
                desktop,
                caption,
                timer: FrameTimer::new(&ui),
                _accessibility: AccessibilityObserver::on_change(&ui, with(Self::tick)),
                shown: Cell::new(None),
                started: Cell::new(Instant::now()),
                tabs,
                host,
                selected: Cell::new(Workspaces),
                pages: RefCell::default(),
            }
        })
    }

    /// The page, which the router keeps.
    pub fn page(&self) -> Page { self.root.take().unwrap() }

    #[cfg(test)]
    pub fn selected(&self) -> Target { self.selected.get() }

    /// Show a gesture’s preview and settings. Never changes the configuration.
    pub fn select_target(self: &Rc<Self>, target: Target) {
        // Commit the field being edited, or keep showing it while its value is invalid.
        if layouts::finish_editing(self.host.ns_view()) {
            self.selected.set(target);
        }
        self.refresh();
    }

    fn refresh(self: &Rc<Self>) {
        let Some(model) = self.model.upgrade() else { return };
        let target = self.selected.get();
        let mut pages = self.pages.borrow_mut();
        let page = pages[target as usize].get_or_insert_with(|| editor(self.ui, &model, target));
        page.synchronize(&model);
        self.host.set_cached_page(page.view.clone());
        self.tabs.set_selected(target as usize);
        let gesture = Gesture::new(&model.source.borrow(), target);
        if self.shown.replace(Some(gesture)) != Some(gesture) {
            self.caption.set_text(&gesture.caption());
            self.timer.cancel();
            self.show(STILL);
            if gesture.pose.enabled {
                self.replay();
            }
        }
    }

    /// Links to a gesture arrive at its preview, wherever the page was left.
    pub fn scroll_to_top(&self) {
        // Far enough around the preview to include what is above it.
        let around = CGRect::new(CGPoint::new(0.0, -100.0), CGSize::new(1.0, 300.0));
        self.desktop.ns_view().scrollRectToVisible(around);
    }

    /// Show a moment of the gesture.
    fn show(&self, progress: f64) {
        let Some(gesture) = self.shown.get() else { return };
        self.trackpad.set_pose(TrackpadPose { progress, ..gesture.pose });
        self.desktop
            .set_windows(&gesture.windows(progress), PreviewAnimation::Immediate);
    }

    fn replay(self: &Rc<Self>) {
        self.started.set(Instant::now());
        self.tick();
    }

    /// Ease to the end of the gesture, which then stays on screen with no timer left running.
    fn tick(self: &Rc<Self>) {
        let view = self.desktop.ns_view();
        if reduce_motion() || !view_visible(view) {
            self.timer.cancel();
            return self.show(STILL);
        }
        let t = (self.started.get().elapsed().as_secs_f64() / GLIDE).min(1.0);
        self.show(t * t * (3.0 - 2.0 * t));
        if t < 1.0 {
            let weak = Rc::downgrade(self);
            let frame = Duration::from_secs_f64(1.0 / display_refresh_rate(view));
            self.timer.schedule(frame, move || weak.upgrade().iter().for_each(Self::tick));
        }
    }
}

fn editor(ui: Ui, model: &Rc<Model>, target: Target) -> Page {
    let mut f = FormBuilder::new(ui, model);
    f.tooltips = true;
    let section = match target {
        Workspaces => swipe(
            &mut f,
            target,
            |s| &s.settings.gestures,
            |s| &mut s.settings.gestures,
            &["invert_horizontal_swipe", "skip_empty"],
            &["distance_pct", "swipe_vertical_tolerance"],
        ),
        Scrolling => swipe(
            &mut f,
            target,
            |s| &s.settings.layout.scrolling.gestures,
            |s| &mut s.settings.layout.scrolling.gestures,
            &["invert_horizontal", "propagate_to_workspace_swipe"],
            &["workspace_switch_threshold", "vertical_tolerance"],
        ),
        Overview => swipe(
            &mut f,
            target,
            |s| &s.settings.ui.mission_control.gestures,
            |s| &mut s.settings.ui.mission_control.gestures,
            &["invert_vertical"],
            &["distance_pct", "commit_threshold", "horizontal_tolerance"],
        ),
    };
    f.finish(section)
}

/// One gesture’s card, whose first row in `keys` is its direction.
fn swipe<T: ConfigSchema>(
    f: &mut FormBuilder,
    target: Target,
    get: fn(&ConfigSource) -> &T,
    set: fn(&mut ConfigSource) -> &mut T,
    keys: &[&'static str],
    tuning: &[&'static str],
) -> Section {
    let ui = f.ui;
    let gesture = move |s: &ConfigSource| Gesture::new(s, target);
    let action = Rc::new(Caption::new(&ui, ""));
    let direction = move |s: &ConfigSource| gesture(s).action();
    f.sync_when(&action, direction, |view, text| view.set_text(text));

    let field = T::field("fingers").unwrap();
    let write = field.write.unwrap();
    let count = move |s: &ConfigSource| gesture(s).pose.fingers;
    let message = Rc::new(ValidationMessage::new(&ui));
    let set_count = move |s: &mut _, count| write(set(s), FieldValue::Number(count as f64));
    let change = f.change(count, set_count, Rc::downgrade(&message));
    let popup = Rc::new(ChoicePopup::new(&ui, [("", 0)], change));
    f.sync_when(&popup, count, |popup, count| {
        // A count set by hand is offered too, rather than shown as something it isn’t.
        let counts = std::collections::BTreeSet::from([2, 3, 4, 5, *count]);
        popup.set_sections([counts.into_iter().map(|count| (fingers_text(count), count))]);
        popup.set_selected(Some(count));
    });
    let fingers = f.schema_metadata(f.row(field.title, popup, message), field, get);
    f.enabled(&fingers, move |s| gesture(s).enabled);

    let row = |f: &mut FormBuilder, key: &'static str| {
        let row = f.field(key, get, set);
        f.enabled(&row, move |s| {
            let propagates = s.settings.layout.scrolling.gestures.propagate_to_workspace_swipe;
            gesture(s).enabled && (propagates || key != "workspace_switch_threshold")
        });
        if key == "propagate_to_workspace_swipe" {
            return row.description("Swipe past the last column to switch.");
        }
        row
    };
    let mut enabled_row = f.field("enabled", get, set);
    if target == Overview {
        let off =
            "Overview is turned off. Enable Overview and restart Rift to use vertical swipes.";
        let warning = Caption::new(&ui, off);
        warning.ns_text_field().setTextColor(Some(&NSColor::systemOrangeColor()));
        let model = f.model.clone();
        let button = Button::new(&ui, "Open Overview…").push().on_click(move || {
            let Some(model) = model.upgrade() else { return };
            let page = Category::Overview;
            model.env.open(LinkTarget { page, ..Default::default() });
        });
        button.control_size(NSControlSize::Small);
        let link = HStack::new(&ui).push(button).spacer(&ui);
        let notice = Rc::new(VStack::new(&ui).spacing(6.0).push(warning).push(link));
        let hide = |s: &ConfigSource| s.settings.ui.mission_control.enabled;
        f.sync_when(&notice, hide, |view, hidden| view.set_hidden(*hidden));
        enabled_row = enabled_row.description_view(notice);
    }
    let section = Section::new(&ui, "")
        .row(enabled_row)
        .row(fingers)
        .row(row(f, keys[0]).description_view(action));
    let section = keys[1..].iter().fold(section, |s, key| s.row(row(f, key)));
    let tuning = tuning.iter().fold(Section::new(&ui, ""), |s, key| s.row(row(f, key)));
    let section = section.content(Disclosure::new(&ui, "Sensitivity", tuning));
    if target == Overview {
        return section;
    }
    let shared =
        "Scrolls columns in Scrolling workspaces, and switches workspaces everywhere else.";
    let shared = Rc::new(Caption::new(&ui, shared));
    let hide = |s: &ConfigSource| {
        let (a, b) = (Gesture::new(s, Workspaces), Gesture::new(s, Scrolling));
        !a.enabled || !b.enabled || a.pose.fingers != b.pose.fingers
    };
    f.sync_when(&shared, hide, |view, hidden| view.set_hidden(*hidden));
    section.footer(shared)
}

/// Settings that apply to every gesture, whichever one is selected.
fn feedback(f: &mut FormBuilder) -> Section {
    let get: fn(&ConfigSource) -> &GestureSettings = |s| &s.settings.gestures;
    let set: fn(&mut ConfigSource) -> &mut GestureSettings = |s| &mut s.settings.gestures;
    let model = f.model.clone();
    let test = Button::new(&f.ui, "Test").push().on_click(move || {
        let Some(model) = model.upgrade() else { return };
        let pattern = model.source.borrow().settings.gestures.haptic_pattern;
        let _ = crate::sys::haptics::perform_haptic(pattern);
    });
    test.control_size(NSControlSize::Small);
    test.accessibility_label("Test haptic pattern");
    test.tooltip("Keep a finger on the trackpad to feel it");

    let section = Section::new(&f.ui, "Trackpad & Feedback");
    let section = f.fields(section, &["consume_dock_swipe", "haptics_enabled"], get, set);
    let pattern = f.field("haptic_pattern", get, set).leading_accessory(test);
    f.enabled(&pattern, |s| s.settings.gestures.haptics_enabled);
    section.row(pattern)
}

/// A link from a related page to one gesture, or to the page as a whole.
pub(super) fn link(f: &mut FormBuilder, target: Option<Target>) -> Rc<SettingsLinkList> {
    let title = match target {
        Some(Workspaces) => "Workspace swipes",
        Some(Scrolling) => "Scrolling layout gestures",
        Some(Overview) => "Overview swipe",
        None => "Gestures",
    };
    let summary = move |s: &_| target.map_or(String::new(), |t| Gesture::new(s, t).summary());
    f.links(
        "Trackpad gestures",
        move |s| [(title, "hand.draw", summary(s))],
        move |_| LinkTarget {
            page: Category::Gestures,
            gesture: target,
            ..Default::default()
        },
    )
}

pub(super) fn link_section(f: &mut FormBuilder, target: Option<Target>) -> Section {
    let list = link(f, target);
    Section::new(&f.ui, "Trackpad gestures").content(list)
}
