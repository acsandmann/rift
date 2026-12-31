use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use cgs::ui::controls::{
    CurveOption, CurvePicker, LayoutPreview, Popup, PreviewAnimation, PreviewWindow,
};
use cgs::ui::layout::HStack;
use cgs::ui::motion::{
    AccessibilityObserver, FrameTimer, display_refresh_rate, reduce_motion, view_visible,
};
use cgs::ui::settings::{PreviewStage, Section, SettingsPage, ValidationMessage};
use cgs::ui::text::Caption;
use cgs::ui::view::NativeView;
use cgs::ui::{CGPoint, CGRect, CGSize, Ui};
use objc2_app_kit::{NSAccessibility, NSLayoutAttribute};

use super::{
    Category, ConfigSource, FormBuilder, LinkTarget, Model, Page, defaults, layouts, schema,
};
use crate::actor::reactor::{SpringStep, ease_animation, interpolate_frame, spring_progress};
use crate::common::config::{
    AnimationEasing, ConfigSchema, LayoutMode, MissionControlSettings, Settings,
};

#[derive(Clone, Copy, PartialEq)]
struct AnimationConfig {
    animate: bool,
    duration: f64,
    fps: f64,
    easing: AnimationEasing,
    respect_reduce_motion: bool,
}

impl AnimationConfig {
    fn from_source(source: &ConfigSource) -> Self {
        let s = &source.settings;
        Self {
            animate: s.animate,
            duration: s.animation_duration,
            fps: s.animation_fps,
            easing: s.animation_easing,
            respect_reduce_motion: s.respect_reduce_motion,
        }
    }

    fn reduce_motion_blocked(&self) -> bool { self.respect_reduce_motion && reduce_motion() }

    fn effective_animated(&self) -> bool {
        self.animate && self.duration > 0.0 && !self.reduce_motion_blocked()
    }

    fn summary(&self) -> String {
        if !self.animate {
            return "Animations are off. Windows snap immediately.".into();
        }
        if self.reduce_motion_blocked() {
            return "Paused by macOS Reduce Motion.".into();
        }
        if self.duration <= 0.0 {
            return "Instant (0 ms) · Click preview or Replay to test".into();
        }
        let title = AnimationEasing::CONFIG_CHOICES[self.easing.config_choice_index()].0;
        let ms = (self.duration * 1000.0).round() as u64;
        let rate = if self.fps <= 0.0 {
            "Display refresh".into()
        } else {
            format!("Up to {} fps", self.fps)
        };
        format!("{title} · {ms} ms · {rate}")
    }
}

fn curve_options() -> Vec<CurveOption> {
    AnimationEasing::CONFIG_CHOICES
        .iter()
        .enumerate()
        .map(|(i, &(title, _))| {
            let easing = AnimationEasing::from_config_choice(i).unwrap();
            CurveOption::new(title, move |u| match easing {
                AnimationEasing::Spring => spring_progress(u),
                _ => ease_animation(easing, u),
            })
        })
        .collect()
}

const PREVIEW_SIZE: CGSize = CGSize::new(268.0, 164.0);

fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}

fn layout_frames(index: usize) -> [CGRect; 3] {
    match index {
        0 => [
            rect(0.0, 0.0, 156.0, 164.0),
            rect(164.0, 0.0, 104.0, 78.0),
            rect(164.0, 86.0, 104.0, 78.0),
        ],
        1 => [
            rect(0.0, 0.0, 104.0, 78.0),
            rect(0.0, 86.0, 104.0, 78.0),
            rect(112.0, 0.0, 156.0, 164.0),
        ],
        _ => [
            rect(0.0, 0.0, 130.0, 78.0),
            rect(138.0, 0.0, 130.0, 78.0),
            rect(0.0, 86.0, 268.0, 78.0),
        ],
    }
}

struct MotionState {
    config: AnimationConfig,
    initialized: bool,
    layout_index: usize,
    from: [CGRect; 3],
    current: [CGRect; 3],
    velocity: [[f64; 4]; 3],
    elapsed: Duration,
    last_tick: Instant,
    interval: Duration,
}

struct AnimationPreview {
    windows: Rc<LayoutPreview>,
    curve: Rc<CurvePicker>,
    caption: Rc<Caption>,
    timer: FrameTimer,
    _accessibility: AccessibilityObserver,
    state: RefCell<MotionState>,
}

impl AnimationPreview {
    fn refresh_status(&self) { self.caption.set_text(&self.state.borrow().config.summary()); }

    fn apply_frames(&self, frames: &[CGRect; 3]) {
        let windows: [_; 3] = std::array::from_fn(|i| PreviewWindow::new(i as u64, frames[i]));
        self.windows.set_windows(&windows, PreviewAnimation::Immediate);
    }

    fn can_animate_live(&self) -> bool { view_visible(self.windows.ns_view()) }

    fn sample_interval(&self, fps: f64) -> Duration {
        let display = display_refresh_rate(self.windows.ns_view());
        let rate = if fps > 0.0 { fps.min(display) } else { display };
        Duration::from_secs_f64(1.0 / rate)
    }

    fn stop(&self) {
        self.timer.cancel();
        self.curve.set_progress(None);
    }

    fn snap(&self) {
        self.stop();
        let mut s = self.state.borrow_mut();
        let frames = layout_frames(s.layout_index);
        s.current = frames;
        s.velocity = [[0.0; 4]; 3];
        drop(s);
        self.apply_frames(&frames);
        self.refresh_status();
    }

    fn schedule_next(self: &Rc<Self>, delay: Duration) {
        let weak = Rc::downgrade(self);
        self.timer.schedule(delay, move || weak.upgrade().iter().for_each(Self::tick));
    }

    fn trigger(self: &Rc<Self>) {
        let mut s = self.state.borrow_mut();
        s.layout_index = (s.layout_index + 1) % 3;
        if !s.config.effective_animated() || !self.can_animate_live() {
            drop(s);
            return self.snap();
        }
        s.elapsed = Duration::ZERO;
        s.last_tick = Instant::now();
        // A spring retargets in flight with its existing velocity.
        if s.config.easing != AnimationEasing::Spring {
            s.from = s.current;
            s.velocity = [[0.0; 4]; 3];
        }
        let interval = self.sample_interval(s.config.fps);
        let duration = Duration::from_secs_f64(s.config.duration);
        s.interval = interval;
        drop(s);
        self.curve.set_progress(Some(0.0));
        self.schedule_next(interval.min(duration));
        self.refresh_status();
    }

    fn tick(self: &Rc<Self>) {
        const MAX_STEP: Duration = Duration::from_nanos(33_333_333);
        let config = self.state.borrow().config;
        if !self.can_animate_live() || !config.effective_animated() {
            return self.snap();
        }
        let mut s = self.state.borrow_mut();
        let now = Instant::now();
        let dt = now
            .saturating_duration_since(s.last_tick)
            .min(MAX_STEP.max(s.interval.saturating_mul(2)));
        s.last_tick = now;
        s.elapsed += dt;
        let duration = Duration::from_secs_f64(s.config.duration);
        if duration.is_zero() {
            drop(s);
            return self.snap();
        }
        let u = (s.elapsed.as_secs_f64() / duration.as_secs_f64()).clamp(0.0, 1.0);
        let target = layout_frames(s.layout_index);
        let deadline = if config.easing == AnimationEasing::Spring {
            let step = SpringStep::new(dt, duration);
            for (i, &goal) in target.iter().enumerate() {
                let current = s.current[i];
                s.current[i] = step.advance(current, goal, &mut s.velocity[i], [0.25; 2]);
            }
            if s.current == target && s.velocity == [[0.0; 4]; 3] {
                drop(s);
                return self.snap();
            }
            duration.saturating_mul(4).max(Duration::from_secs(1))
        } else {
            let t = ease_animation(config.easing, u);
            s.current = std::array::from_fn(|i| interpolate_frame(s.from[i], target[i], t));
            duration
        };
        let frames = s.current;
        let next_delay = s.interval.min(deadline.saturating_sub(s.elapsed));
        drop(s);
        if next_delay.is_zero() {
            self.snap();
        } else {
            self.apply_frames(&frames);
            self.curve.set_progress(Some(u));
            self.schedule_next(next_delay);
        }
    }

    fn sync(self: &Rc<Self>, config: AnimationConfig) {
        let mut s = self.state.borrow_mut();
        s.config = config;
        let play = s.initialized && config.effective_animated();
        s.initialized = true;
        drop(s);
        if play {
            self.trigger();
        } else {
            self.snap();
        }
    }
}

fn related_settings(f: &mut FormBuilder) -> Section {
    const TITLE: &str = "Other animation settings";
    let links = |s: &ConfigSource| {
        let overview = &s.settings.ui.mission_control;
        let scrolling = match s.settings.layout.scrolling.animate {
            Some(false) => "Off",
            _ => "On",
        };
        let transitions = match (overview.enabled, overview.fade_enabled) {
            (false, _) => "Overview off".into(),
            (_, false) => "Off".into(),
            _ => format!("Fade · {} ms", overview.fade_duration_ms.round() as u64),
        };
        [
            (
                "Scrolling layout navigation",
                "rectangle.split.2x2",
                scrolling.into(),
            ),
            ("Overview transitions", "rectangle.3.group", transitions),
        ]
    };
    let list = f.links(TITLE, links, |index| match index {
        0 => LinkTarget {
            page: Category::Layouts,
            layout: Some(layouts::Target::Layout(LayoutMode::Scrolling)),
            section: "Navigation",
            title: "Animate navigation",
            ..Default::default()
        },
        _ => LinkTarget {
            page: Category::Overview,
            section: "Transitions",
            title: "Fade transitions",
            identifier: Some(schema::setting_identifier::<MissionControlSettings>(
                "fade_enabled",
            )),
            ..Default::default()
        },
    });
    Section::new(&f.ui, TITLE).content(list)
}

pub(super) fn page(ui: Ui, model: &Rc<Model>) -> Page {
    let mut f = FormBuilder::new(ui, model);
    f.tooltips = true;
    let message = Rc::new(ValidationMessage::new(&ui));
    let assign = f.assign(
        |s| s.settings.animation_easing,
        |s, v| s.settings.animation_easing = v,
        Rc::downgrade(&message),
    );
    let commit = move |index| assign(AnimationEasing::from_config_choice(index).unwrap());
    let popup = Rc::new(
        Popup::new(&ui)
            .items(AnimationEasing::CONFIG_CHOICES.iter().map(|c| c.0))
            .on_change(commit.clone()),
    );
    popup.set_item_badge(
        defaults().settings.animation_easing.config_choice_index(),
        Some("Default"),
    );
    popup.accessibility_label("Animation easing");
    let weak = Rc::downgrade(&popup);
    let curve = Rc::new(
        CurvePicker::new(&ui, CGSize::new(72.0, 44.0), curve_options())
            .on_preview(move |index| {
                if let Some(popup) = weak.upgrade() {
                    popup.set_selected(index);
                }
            })
            .on_change(commit),
    );
    curve.accessibility_label("Animation easing curve");
    curve.tooltip("Drag to snap between easing curves");
    let control = HStack::new(&ui)
        .spacing(10.0)
        .alignment(NSLayoutAttribute::CenterY)
        .push(popup.clone())
        .push(curve.clone());
    let weak = Rc::downgrade(&curve);
    f.sync_when(
        &popup,
        |s| s.settings.animation_easing.config_choice_index(),
        move |popup, index| {
            popup.set_selected(*index);
            if let Some(curve) = weak.upgrade() {
                curve.set_selected(*index);
            }
        },
    );
    let row = f.row("Animation easing", control, message);
    let easing = f
        .schema_metadata(row, Settings::field("animation_easing").unwrap(), |s| {
            &s.settings
        })
        .description("Drag the curve or choose a preset.");

    let initial = layout_frames(0);
    let state = RefCell::new(MotionState {
        config: AnimationConfig::from_source(&model.source.borrow()),
        initialized: false,
        layout_index: 0,
        from: initial,
        current: initial,
        velocity: [[0.0; 4]; 3],
        elapsed: Duration::ZERO,
        last_tick: Instant::now(),
        interval: Duration::ZERO,
    });
    let windows = Rc::new(LayoutPreview::illustration(&ui, PREVIEW_SIZE));
    windows.ns_view().setAccessibilityElement(false);
    let (tooltip, replay) = ("Click to rearrange windows", "Replay animation preview");
    let stage = PreviewStage::new(&ui, 172.0, tooltip, replay).card("Preview animation", &windows);
    let preview = Rc::new_cyclic(|weak: &Weak<AnimationPreview>| {
        let observer_weak = weak.clone();
        let observer = AccessibilityObserver::on_change(&ui, move || {
            if let Some(preview) = observer_weak.upgrade() {
                if preview.state.borrow().config.effective_animated() {
                    preview.refresh_status();
                } else {
                    preview.snap();
                }
            }
        });
        AnimationPreview {
            windows: windows.clone(),
            curve,
            caption: stage.caption(),
            state,
            timer: FrameTimer::new(&ui),
            _accessibility: observer,
        }
    });
    let weak = Rc::downgrade(&preview);
    f.sync_when(&windows, AnimationConfig::from_source, move |_, config| {
        if let Some(preview) = weak.upgrade() {
            preview.sync(*config);
        }
    });
    let mut field = |key: &str| f.field(key, |s| &s.settings, |s| &mut s.settings);
    let transitions = Section::new(&ui, "Transitions")
        .row(field("animate"))
        .row(easing)
        .row(field("animation_duration"))
        .row(
            field("animate_window_open")
                .description("When off, new windows appear in place. Later changes still animate."),
        )
        .row(field("animation_fps").description("Zero follows the display refresh rate."));
    let accessibility = Section::new(&ui, "Accessibility").row(
        field("respect_reduce_motion")
            .description("Keep layout animations off while macOS Reduce Motion is enabled."),
    );
    let related = related_settings(&mut f);
    f.finish(
        SettingsPage::new(&ui, "")
            .section(stage.on_replay(move || preview.trigger()).into_section())
            .section(transitions)
            .section(accessibility)
            .section(related),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_is_monotonic() {
        assert_eq!(spring_progress(0.0), 0.0);
        assert!(spring_progress(1.0) > 0.998);
        for i in 1..=100 {
            let u = i as f64 / 100.0;
            assert!((spring_progress(u - 0.01)..=1.0).contains(&spring_progress(u)));
        }
    }

    #[test]
    fn curve_matches_motion() {
        let options = curve_options();
        assert_eq!(options.len(), 24);
        let spring = &options[AnimationEasing::Spring.config_choice_index()];
        let target = rect(100.0, 0.0, 0.0, 0.0);
        for u in [0.1, 0.25, 0.5, 0.75] {
            let mut velocity = [0.0; 4];
            let frame =
                SpringStep::new(Duration::from_secs_f64(u * 0.2), Duration::from_secs_f64(0.2))
                    .advance(rect(0.0, 0.0, 0.0, 0.0), target, &mut velocity, [0.0; 2]);
            assert!((spring_progress(u) - frame.origin.x / 100.0).abs() < 1e-9);
            assert!((spring.sample(u) - frame.origin.x / 100.0).abs() < 1e-3);
        }
        assert_eq!(
            options[AnimationEasing::EaseOutCubic.config_choice_index()].sample(0.5),
            0.875
        );
    }

    #[test]
    fn summary_labels_fps_limit() {
        let mut c = AnimationConfig {
            animate: true,
            duration: 0.35,
            fps: 30.0,
            easing: AnimationEasing::EaseOutCubic,
            respect_reduce_motion: false,
        };
        assert_eq!(c.summary(), "Ease Out Cubic · 350 ms · Up to 30 fps");
        c.fps = 0.0;
        assert_eq!(c.summary(), "Ease Out Cubic · 350 ms · Display refresh");
    }

    #[test]
    fn layouts_fit_preview() {
        for i in 0..3 {
            assert_ne!(layout_frames(i), layout_frames((i + 1) % 3));
            for r in layout_frames(i) {
                assert!(r.size.width >= 72.0 && r.size.height >= 72.0);
                assert!(r.origin.x >= 0.0 && r.origin.x + r.size.width <= PREVIEW_SIZE.width);
                assert!(r.origin.y >= 0.0 && r.origin.y + r.size.height <= PREVIEW_SIZE.height);
            }
        }
    }
}
