//! Persistent window geometry; only the camera projects it into the overview.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cgs::compositor::{CgsWindow, LayerTransaction, WindowSurface, release_layer_tree};
use cgs::screencapture::preview::{DesktopSurfaceFrame, PreviewLayer, WarmPreviewSize};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DeclaredClass, define_class};
use objc2_app_kit::{
    NSApplication, NSColor, NSCursor, NSFont, NSImage, NSRunningApplication, NSScreen, NSWorkspace,
};
use objc2_core_foundation::{
    CFRetained, CFString, CFType, CGAffineTransform, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGColor, CGDisplayBounds, CGImage, CGPath, CGPreflightScreenCaptureAccess, CGWindowLevelForKey,
    CGWindowLevelKey,
};
use objc2_foundation::{MainThreadMarker, NSNumber, NSObject, NSObjectProtocol, NSString, NSValue};
use objc2_quartz_core::{
    CAAnimation, CAAnimationDelegate, CABasicAnimation, CALayer, CAMediaTiming, CATextLayer,
    CATransform3D, NSValueCATransform3DAdditions,
};

use crate::actor::app::WindowId;
use crate::actor::gesture::{Control, OverviewMotion};
use crate::actor::mission_control::{Event, Input, Sender};
use crate::actor::reactor::{OverviewDrop, OverviewTarget, ReactorHandle};
use crate::common::config::MissionControlSettings;
use crate::model::server::{RuntimeDisplayData, RuntimeWindowData, RuntimeWorkspaceData};
use crate::sys::geometry::IsWithin;
use crate::sys::screen::{NSScreenExt, ScreenInfo};

const MIN_ZOOM: f64 = 0.08;
const MAX_ZOOM: f64 = 2.0;
const OVERVIEW_ZOOM: f64 = 0.34;
const OFFSCREEN_PREVIEW_ZOOM: f64 = 0.20;
const EXIT_MOTION: f64 = 0.28;
const HANDOFF_RECOVERY: f64 = 1.5;
// Just a few refresh intervals: soften texture/chrome differences without a
// prolonged double image. This starts only after native handoff verification.
const REVEAL_MOTION: f64 = 0.04;
const CAPTURE_PIXELS: usize = 96 * 1024 * 1024 / 4;

fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}
fn contains(r: CGRect, p: CGPoint) -> bool {
    p.x >= r.min().x && p.y >= r.min().y && p.x < r.max().x && p.y < r.max().y
}
fn intersects(a: CGRect, b: CGRect) -> bool {
    a.min().x < b.max().x && b.min().x < a.max().x && a.min().y < b.max().y && b.min().y < a.max().y
}
fn union(a: CGRect, b: CGRect) -> CGRect {
    rect(
        a.min().x.min(b.min().x),
        a.min().y.min(b.min().y),
        a.max().x.max(b.max().x) - a.min().x.min(b.min().x),
        a.max().y.max(b.max().y) - a.min().y.min(b.min().y),
    )
}

/// Position is the world coordinate at the viewport's top-left, in logical points.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Camera {
    position: CGPoint,
    zoom: f64,
}
impl Camera {
    fn project(self, p: CGPoint) -> CGPoint {
        CGPoint::new(
            (p.x - self.position.x) * self.zoom,
            (p.y - self.position.y) * self.zoom,
        )
    }

    fn transform(self) -> CATransform3D {
        CATransform3D::new_affine_transform(CGAffineTransform {
            a: self.zoom,
            b: 0.,
            c: 0.,
            d: self.zoom,
            tx: -self.position.x * self.zoom,
            ty: -self.position.y * self.zoom,
        })
    }

    fn unproject(self, p: CGPoint) -> CGPoint {
        CGPoint::new(
            p.x / self.zoom + self.position.x,
            p.y / self.zoom + self.position.y,
        )
    }

    fn frame(self, r: CGRect) -> CGRect {
        CGRect::new(
            self.project(r.origin),
            CGSize::new(r.size.width * self.zoom, r.size.height * self.zoom),
        )
    }

    fn zoom_at(&mut self, factor: f64, pivot: CGPoint) {
        let world = self.unproject(pivot);
        self.zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.position = CGPoint::new(world.x - pivot.x / self.zoom, world.y - pivot.y / self.zoom);
    }

    /// Interpolates the projected scene, so both edges move linearly on screen.
    fn mix(self, to: Self, t: f64) -> Self {
        let mix = |a: f64, b: f64| a + (b - a) * t;
        let zoom = mix(self.zoom, to.zoom);
        let project = |a: f64, b: f64| mix(a * self.zoom, b * to.zoom) / zoom;
        let x = project(self.position.x, to.position.x);
        let y = project(self.position.y, to.position.y);
        Self {
            zoom,
            position: CGPoint::new(x, y),
        }
    }

    fn fit(frame: CGRect, viewport: CGSize) -> Self {
        let zoom = ((viewport.width - 112.) / frame.size.width.max(1.))
            .min((viewport.height - 160.) / frame.size.height.max(1.))
            .clamp(MIN_ZOOM, 0.75);
        Self {
            zoom,
            position: CGPoint::new(
                frame.mid().x - viewport.width / (2. * zoom),
                frame.mid().y - (viewport.height - 32.) / (2. * zoom),
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum MotionCurve {
    Enter,
    Smooth,
    Retarget(f64),
}

define_class! {
    #[unsafe(super(NSObject))]
    #[ivars = (Arc<AtomicBool>, Option<crate::actor::mission_control::Sender>)]
    struct CameraCompletion;
    unsafe impl NSObjectProtocol for CameraCompletion {}
    unsafe impl CAAnimationDelegate for CameraCompletion {
        #[unsafe(method(animationDidStop:finished:))]
        fn stopped(&self, _animation: &CAAnimation, _finished: bool) {
            if !self.ivars().0.swap(true, Ordering::AcqRel) {
                if let Some(wake) = &self.ivars().1 {
                    wake.send(crate::actor::mission_control::Event::PumpPreviews);
                }
            }
        }
    }
}

struct Motion {
    from: Camera,
    to: Camera,
    start: Instant,
    duration: f64,
    curve: MotionCurve,
    submitted: bool,
    completed: Arc<AtomicBool>,
}
impl Motion {
    fn timing_function(&self) -> Retained<objc2_quartz_core::CAMediaTimingFunction> {
        // Linear time control points reproduce the cubic camera curves.
        objc2_quartz_core::CAMediaTimingFunction::functionWithControlPoints(
            1. / 3.,
            match self.curve {
                MotionCurve::Enter => 1.,
                MotionCurve::Smooth => 0.,
                MotionCurve::Retarget(slope) => (slope / 3.) as f32,
            },
            2. / 3.,
            1.,
        )
    }

    fn sample(&self, now: Instant) -> (Camera, bool) {
        let t = (now.duration_since(self.start).as_secs_f64() / self.duration).min(1.);
        // Entry settles quickly; focus accelerates into the window without a first-frame jump.
        let t = match self.curve {
            // A direct initial response with a zero-velocity landing, without bounce.
            MotionCurve::Enter => 1. - (1. - t).powi(3),
            MotionCurve::Smooth => t * t * (3. - 2. * t),
            MotionCurve::Retarget(slope) => t * (slope + t * (3. - 2. * slope + t * (slope - 2.))),
        };
        (self.from.mix(self.to, t), t >= 1.)
    }
}

/// Softly resists travel past the fully opened Overview.
fn rubber_band(progress: f64) -> f64 {
    let progress = progress.max(0.);
    progress.min(1.) + 0.14 * ((progress - 1.).max(0.) / 0.35).tanh()
}
fn smoothstep(t: f64) -> f32 {
    let t = t.clamp(0., 1.);
    (t * t * (3. - 2. * t)) as f32
}
/// Duration and initial slope that settle the remaining `delta` after a release.
fn release_motion(duration: f64, delta: f64, velocity: f64, overshoot: bool) -> (f64, f64) {
    let min = if overshoot { 0.14 } else { 0.10 };
    let max = if overshoot { 0.22 } else { duration.max(0.18) };
    let duration = (duration * (0.45 + 0.55 * delta.abs().min(1.))).clamp(min, max);
    let slope = (velocity * duration / delta).clamp(1.5, 3.);
    (duration, if delta.abs() > 1e-4 { slope } else { 0. })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub workspace: usize,
    pub window: Option<WindowId>,
}
pub(crate) enum OverviewAction {
    Dismiss,
    Activate {
        display: String,
        workspace: crate::model::VirtualWorkspaceId,
        selection: Selection,
    },
}

fn exit_transform(from: CGRect, to: CGRect) -> CATransform3D {
    CATransform3D::new_affine_transform(CGAffineTransform {
        a: to.size.width / from.size.width.max(1.),
        b: 0.,
        c: 0.,
        d: to.size.height / from.size.height.max(1.),
        tx: to.mid().x - from.mid().x,
        ty: to.mid().y - from.mid().y,
    })
}

fn exit_origin_matches(planned: CGRect, native: CGRect) -> bool {
    (native.origin.x - planned.origin.x).abs() <= 1.
        && (native.origin.y - planned.origin.y).abs() <= 1.
        && native.size.width > 0.
        && native.size.height > 0.
}

fn align_exit_preview(
    preview: &CALayer,
    world: CGRect,
    planned: CGRect,
    native: CGRect,
    revealing: bool,
) -> bool {
    // An app can clamp or change its size after the reactor requests placement.
    // Keep the cover up until the window reaches its destination origin.
    if !exit_origin_matches(planned, native) {
        return false;
    }
    if preview.frame().is_within(1., native) {
        return true;
    }
    if revealing {
        return false;
    }
    let _tx = LayerTransaction::disabled();
    preview.removeAnimationForKey(&NSString::from_str("exit"));
    preview.setTransform(exit_transform(world, native));
    preview.frame().is_within(1., native)
}

fn color(r: f64, g: f64, b: f64, a: f64) -> CFRetained<CGColor> {
    CGColor::new_generic_rgb(r, g, b, a)
}
fn layer(frame: CGRect, scale: f64) -> Retained<CALayer> {
    let l = CALayer::layer();
    l.setFrame(frame);
    l.setContentsScale(scale);
    l
}
fn decoration_fade(layer: &CALayer, shadow: bool, to: f32, duration: f64) {
    let displayed = (duration > 0.).then(|| unsafe { layer.presentationLayer() }).flatten();
    let from = if shadow {
        displayed.as_deref().unwrap_or(layer).shadowOpacity()
    } else {
        displayed.as_deref().unwrap_or(layer).opacity()
    };
    let key = NSString::from_str(if shadow { "shadowOpacity" } else { "opacity" });
    if shadow {
        layer.setShadowOpacity(to);
    } else {
        layer.setOpacity(to);
    }
    if duration > 0. && from != to {
        let animation = CABasicAnimation::animationWithKeyPath(Some(&key));
        unsafe {
            animation.setFromValue(Some(&NSNumber::new_f32(from)));
            animation.setToValue(Some(&NSNumber::new_f32(to)));
        }
        animation.setDuration(duration);
        layer.addAnimation_forKey(&animation, Some(&key));
    } else {
        layer.removeAnimationForKey(&key);
    }
}

fn place_workspace_label(label: &CALayer, target: CGPoint, motion: Option<&Motion>) {
    let key = NSString::from_str("position");
    let start = motion.filter(|_| !label.isHidden()).and_then(|motion| {
        let presented = unsafe { label.presentationLayer() };
        let source = presented.as_deref().unwrap_or(label);
        (source.opacity() > 0.).then(|| (motion, source.position()))
    });
    label.setPosition(target);
    if let Some((motion, from)) = start {
        let animation = CABasicAnimation::animationWithKeyPath(Some(&key));
        unsafe {
            animation.setFromValue(Some(&NSValue::valueWithPoint(from)));
            animation.setToValue(Some(&NSValue::valueWithPoint(target)));
        }
        animation.setDuration(motion.duration);
        animation.setTimingFunction(Some(&motion.timing_function()));
        label.addAnimation_forKey(&animation, Some(&key));
    } else {
        // A label newly entering the viewport has no visible starting position.
        label.removeAnimationForKey(&key);
    }
}

fn set_text(l: &CATextLayer, text: &str) {
    let text = CFString::from_str(text);
    unsafe {
        l.setString(Some(&*(text.as_ref() as *const AnyObject)));
    }
}
fn text(
    parent: &CALayer,
    value: &str,
    frame: CGRect,
    scale: f64,
    size: f64,
) -> Retained<CATextLayer> {
    let l = CATextLayer::layer();
    l.setFrame(frame);
    l.setContentsScale(scale);
    let font = NSFont::systemFontOfSize(size);
    unsafe {
        l.setFont(Some(&*(Retained::as_ptr(&font) as *const CFType)));
        l.setTruncationMode(objc2_quartz_core::kCATruncationEnd);
    }
    l.setFontSize(size);
    l.setForegroundColor(Some(&color(1., 1., 1., 0.9)));
    set_text(&l, value);
    parent.addSublayer(&l);
    l
}
fn pill(frame: CGRect, scale: f64, radius: f64) -> Retained<CALayer> {
    let l = layer(frame, scale);
    l.setCornerRadius(radius);
    l.setMasksToBounds(true);
    if let Some(blur) = cgs::compositor::backdrop_blur(16.) {
        blur.setFrame(l.bounds());
        blur.setAutoresizingMask(
            objc2_quartz_core::CAAutoresizingMask::LayerWidthSizable
                | objc2_quartz_core::CAAutoresizingMask::LayerHeightSizable,
        );
        l.addSublayer(&blur);
    }
    let tint = layer(l.bounds(), scale);
    tint.setAutoresizingMask(
        objc2_quartz_core::CAAutoresizingMask::LayerWidthSizable
            | objc2_quartz_core::CAAutoresizingMask::LayerHeightSizable,
    );
    tint.setBackgroundColor(Some(&color(0.12, 0.13, 0.14, 0.72)));
    l.addSublayer(&tint);
    l.setBorderWidth(0.5);
    l.setBorderColor(Some(&color(1., 1., 1., 0.15)));
    l
}
fn symbol(parent: &CALayer, name: &str, x: f64, scale: f64) {
    let config = objc2_app_kit::NSImageSymbolConfiguration::configurationWithHierarchicalColor(
        &NSColor::colorWithWhite_alpha(0.85, 0.7),
    );
    if let Some(image) =
        cgs::ui::image::Symbol::header(name).and_then(|i| i.imageWithSymbolConfiguration(&config))
        && let Some(cg) =
            unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }
    {
        let l = layer(rect(x, 11., 13., 13.), scale);
        image_contents(&l, &cg);
        parent.addSublayer(&l);
    }
}
fn image_contents(l: &CALayer, image: &CGImage) {
    unsafe {
        l.setContents(Some(&*(image as *const CGImage as *const AnyObject)));
    }
}
fn app_icon(pid: i32) -> Option<Retained<CGImage>> {
    let image = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?.icon()?;
    unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }
}

fn window_badge(
    name: &str,
    icon: Option<&CGImage>,
    scale: f64,
) -> (
    Retained<CALayer>,
    Retained<CATextLayer>,
    Retained<CALayer>,
    Retained<CALayer>,
    f64,
) {
    let width = (name.chars().count() as f64 * 7.5 + 42.).clamp(64., 240.);
    let badge = pill(rect(0., 0., width, 28.), scale, 14.);
    badge.setAnchorPoint(CGPoint::ZERO);
    badge.setZPosition(2.);
    let first = layer(rect(7., 6., 16., 16.), scale);
    if let Some(icon) = icon {
        image_contents(&first, icon);
    }
    badge.addSublayer(&first);
    let second = layer(rect(21., 6., 16., 16.), scale);
    second.setHidden(true);
    badge.addSublayer(&second);
    let title = text(&badge, name, rect(30., 5., width - 36., 20.), scale, 14.);
    (badge, title, first, second, width)
}

fn same_workspace_scene(
    a: &RuntimeWorkspaceData,
    b: &RuntimeWorkspaceData,
    shared: bool,
    space: Option<crate::sys::screen::SpaceId>,
) -> bool {
    a.workspace_id == b.workspace_id
        && a.index == b.index
        && a.name == b.name
        && a.space == b.space
        && a.display_frame == b.display_frame
        && a.layout_mode == b.layout_mode
        && a.display_uuid == b.display_uuid
        && a.focused_window == b.focused_window
        && a.is_active == (b.is_active && (!shared || Some(b.space) == space))
        && a.windows.len() == b.windows.len()
        && a.windows.iter().zip(&b.windows).all(|(a, b)| {
            a.id == b.id
                && a.info.sys_id == b.info.sys_id
                && a.app_name == b.app_name
                && a.is_floating == b.is_floating
                && a.layout_position == b.layout_position
                && a.layout_frame.unwrap_or(a.info.frame) == b.layout_frame.unwrap_or(b.info.frame)
                && a.info.is_minimized == b.info.is_minimized
        })
}

struct SceneWindow {
    data: RuntimeWindowData,
    workspace: crate::model::VirtualWorkspaceId,
    workspace_index: usize,
    world: CGRect,
    // Decorations share the camera but stay sharp and understated at small scales.
    shadow: Retained<CALayer>,
    preview: cgs::screencapture::preview::PreviewLayer,
    preview_frame: Option<(u32, i32, Instant)>,
    icon_image: Option<Retained<CGImage>>,
}
impl SceneWindow {
    fn new(
        data: RuntimeWindowData,
        ws: &RuntimeWorkspaceData,
        world: CGRect,
        scale: f64,
        icon: Option<Retained<CGImage>>,
    ) -> Self {
        let shadow = layer(CGRect::ZERO, scale);
        shadow.setCornerRadius(10.);
        shadow.setBackgroundColor(Some(&color(0.10, 0.105, 0.115, 1.)));
        shadow.setShadowColor(Some(&color(0., 0., 0., 1.)));
        shadow.setShadowOpacity(0.28);
        shadow.setShadowRadius(18.);
        shadow.setShadowOffset(CGSize::new(0., 10.));
        shadow.setZPosition(0.5);
        let preview = cgs::screencapture::preview::PreviewLayer::new();
        preview.layer().setMasksToBounds(true);
        preview.layer().setCornerRadius(10.);
        shadow.addSublayer(preview.layer());
        Self {
            data,
            workspace: ws.workspace_id,
            workspace_index: ws.index,
            world,
            shadow,
            preview,
            preview_frame: None,
            icon_image: icon,
        }
    }

    fn desktop_position(&self, frame: CGRect, bounds: CGRect) -> CGPoint {
        CGPoint::new(
            self.world.origin.x - frame.origin.x + bounds.origin.x,
            self.world.origin.y - frame.origin.y + bounds.origin.y,
        )
    }

    fn set_frame(&mut self, frame: &cgs::screencapture::preview::PreviewSurfaceFrame) -> bool {
        let identity = (frame.window_id(), frame.process_id());
        if self.preview_frame.is_some_and(|(id, pid, received)| {
            (id, pid) == identity && received > frame.received_at()
        }) {
            return false;
        }
        let changed = self.preview.set_surface_frame(frame);
        if changed {
            self.preview_frame = Some((identity.0, identity.1, frame.received_at()));
        }
        changed
    }

    fn detach(&self) { self.shadow.removeFromSuperlayer(); }

    fn apply_geometry(&self) {
        if !self.shadow.transform().is_identity() {
            self.shadow.setTransform(CATransform3D::new_scale(1., 1., 1.));
        }
        let bounds = CGRect::new(CGPoint::ZERO, self.world.size);
        if self.preview.layer().bounds() != bounds {
            let path = unsafe { CGPath::with_rounded_rect(bounds, 10., 10., std::ptr::null()) };
            self.shadow.setShadowPath(Some(&path));
            self.preview.layer().setFrame(bounds);
        }
        if self.shadow.frame() != self.world {
            self.shadow.setFrame(self.world);
        }
    }
}

// Translate scrolling workspaces around remembered focus; camera motion never relayouts them.
fn workspace_offset(ws: &RuntimeWorkspaceData, info: &ScreenInfo) -> f64 {
    if ws.layout_mode != "scrolling" {
        return (info.frame.size.width - ws.display_frame.size.width) / 2.;
    }
    ws.focused_window
        .and_then(|id| ws.windows.iter().find(|w| w.id == id))
        .or_else(|| ws.windows.first())
        .map(|w| {
            let frame = w.layout_frame.unwrap_or(w.info.frame);
            info.frame.size.width / 2. - (frame.mid().x - ws.display_frame.origin.x)
        })
        .unwrap_or((info.frame.size.width - ws.display_frame.size.width) / 2.)
}

struct WorkspaceRegion {
    id: crate::model::VirtualWorkspaceId,
    origin: CGPoint,
    label: Retained<CALayer>,
    title: Retained<CATextLayer>,
    caption: String,
    icon: Retained<CALayer>,
    extra_icon: Retained<CALayer>,
    bounds: Option<CGRect>,
    drops: crate::actor::drag::DragScene,
}
impl WorkspaceRegion {
    fn new(ws: &RuntimeWorkspaceData, origin: CGPoint, root: &CALayer, scale: f64) -> Self {
        let (label, title, icon, extra_icon, _) = window_badge("", None, scale);
        label.setOpacity(0.);
        label.setHidden(true);
        root.addSublayer(&label);
        let mut region = Self {
            id: ws.workspace_id,
            origin,
            label,
            title,
            caption: String::new(),
            icon,
            extra_icon,
            bounds: None,
            drops: Default::default(),
        };
        region.update_label(ws, &[]);
        region
    }

    fn update_label(&mut self, ws: &RuntimeWorkspaceData, windows: &[SceneWindow]) {
        let mut count = 0;
        let mut initial = None;
        let mut second = None;
        self.bounds = None;
        let first = windows
            .iter()
            .filter(|w| w.workspace == self.id)
            .inspect(|&w| {
                count += 1;
                self.bounds = Some(self.bounds.map_or(w.world, |bounds| union(bounds, w.world)));
                if count == 1 {
                    initial = Some(w);
                } else if second.is_none() && initial.is_some_and(|i| i.data.id != w.data.id) {
                    second = Some(w);
                }
            })
            .min_by(|a, b| {
                let a = a.world.origin;
                let b = b.world.origin;
                a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x))
            });
        // The extra icon follows inventory order even when the top-left window changes.
        if first.map(|w| w.data.id) != initial.map(|w| w.data.id) {
            second = initial;
        }
        for (layer, window) in [(&self.icon, first), (&self.extra_icon, second)] {
            let image = window.and_then(|w| w.icon_image.as_deref());
            layer.setHidden(image.is_none());
            if let Some(image) = image {
                image_contents(layer, image);
            } else {
                unsafe {
                    layer.setContents(None);
                }
            }
        }
        let (caption, leading) = match count {
            0 => (format!("{} · Empty", ws.name), 10.),
            1 => {
                let app = first.and_then(|w| w.data.app_name.as_deref()).unwrap_or("Window");
                (format!("{} · {app}", ws.name), 30.)
            }
            n => (format!("{} · {n} windows", ws.name), 44.),
        };
        if caption == self.caption {
            return;
        }
        let width = (caption.chars().count() as f64 * 7.5 + leading + 12.).clamp(64., 240.);
        self.label.setBounds(rect(0., 0., width, 28.));
        self.title.setFrame(rect(leading, 5., width - leading - 6., 20.));
        set_text(&self.title, &caption);
        self.caption = caption;
    }
}

struct DisplayOverview {
    info: ScreenInfo,
    bounds: CGRect,
    safe_top: f64,
    scale: f64,
    home_anchor: CGPoint,
    workspace_height: f64,
    regions: Vec<WorkspaceRegion>,
    workspaces: Vec<RuntimeWorkspaceData>,
    selection: Selection,
    windows: Vec<SceneWindow>,
    camera: Camera,
    home: Camera,
    /// Where a swipe that dismisses Overview lands.
    desktop: Camera,
    motion: Option<Motion>,
    background: PreviewLayer,
    root: Retained<CALayer>,
    pictures: Retained<CALayer>,
    focus_ring: Retained<CALayer>,
    controls: Retained<CALayer>,
    active: bool,
    percentage: Retained<CATextLayer>,
    help: Retained<CATextLayer>,
    help_index: Option<usize>,
    last_percentage: i32,
    captures: Option<cgs::screencapture::preview::PreviewCaptureSession>,
    clock: Option<crate::sys::display_link::DisplayLink>,
    camera_input: Instant,
    sources: Vec<cgs::screencapture::preview::PreviewSource>,
    policy_dirty: bool,
    capture_dirty: Arc<AtomicBool>,
    capture_pixels: usize,
    refresh_rate: f32,
    decoration_duration: f64,
    wake: Option<crate::actor::mission_control::Sender>,
    dragged: Option<WindowId>,
    applied: Option<(Camera, f32)>,
    // CAContext must detach before its CGS window is released.
    _surface: WindowSurface,
    _window: CgsWindow,
}
impl DisplayOverview {
    fn new(
        info: ScreenInfo,
        workspaces: Vec<RuntimeWorkspaceData>,
        mtm: MainThreadMarker,
        wallpaper: Option<&DesktopSurfaceFrame>,
    ) -> Option<Self> {
        let screen =
            NSScreen::screens(mtm).iter().find(|s| s.get_number().ok() == Some(info.id))?;
        let bounds = CGDisplayBounds(info.id.as_u32());
        let safe_top = screen.safeAreaInsets().top;
        let scale = screen.backingScaleFactor();
        let root = layer(CGRect::new(CGPoint::ZERO, bounds.size), scale);
        root.setGeometryFlipped(true);
        root.setMasksToBounds(true);
        let mut background = PreviewLayer::with_layer(layer(root.bounds(), scale));
        if let Some(image) = wallpaper {
            set_desktop_snapshot(&mut background, image);
        } else if let Some(url) = NSWorkspace::sharedWorkspace().desktopImageURLForScreen(&screen)
            && let Some(image) = NSImage::initWithContentsOfURL(NSImage::alloc(), &url)
            && let Some(image) = unsafe {
                image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None)
            }
        {
            image_contents(background.layer(), &image);
            unsafe {
                background
                    .layer()
                    .setContentsGravity(objc2_quartz_core::kCAGravityResizeAspectFill);
            }
        } else {
            // No usable image file; retain a neutral background if snapshot capture also fails.
            background
                .layer()
                .setBackgroundColor(Some(&NSColor::windowBackgroundColor().CGColor()));
        }
        background.layer().setOpacity(0.);
        root.addSublayer(background.layer());
        let pictures = layer(CGRect::ZERO, scale);
        pictures.setZPosition(0.5);
        pictures.setAnchorPoint(CGPoint::ZERO);
        root.addSublayer(&pictures);
        let focus_ring = layer(CGRect::ZERO, scale);
        focus_ring.setZPosition(2.);
        focus_ring.setBorderWidth(2.5);
        focus_ring.setBorderColor(Some(&NSColor::controlAccentColor().CGColor()));
        focus_ring.setHidden(true);
        pictures.addSublayer(&focus_ring);
        let window = CgsWindow::new_compositor(bounds, 0.).ok()?;
        window.set_resolution(scale).ok()?;
        // Cover both the menu bar and its status items while the overview is visible.
        window
            .set_level(CGWindowLevelForKey(CGWindowLevelKey::StatusWindowLevelKey) + 1)
            .ok()?;
        window.disable_shadow();
        let surface = WindowSurface::new_scaled(window.id(), root.bounds(), &root, scale).ok()?;
        let controls = pill(rect(18., bounds.size.height - 138., 270., 35.), scale, 17.5);
        controls.setZPosition(3.);
        controls.setOpacity(0.);
        controls.setHidden(true);
        root.addSublayer(&controls);
        symbol(&controls, "minus", 12., scale);
        let percentage = text(&controls, "34%", rect(42., 9., 40., 18.), scale, 13.);
        symbol(&controls, "plus", 88., scale);
        symbol(&controls, "arrow.up.left.and.arrow.down.right", 134., scale);
        symbol(&controls, "square.grid.2x2", 169., scale);
        // The final two compact glyphs focus the selected window / return to desktop.
        symbol(&controls, "rectangle.topthird.inset.filled", 211., scale);
        symbol(&controls, "macwindow", 242., scale);
        let help = text(
            &root,
            "",
            rect(18., bounds.size.height - 165., 620., 20.),
            scale,
            11.,
        );
        help.setZPosition(3.);
        help.setShadowOpacity(0.8);
        help.setShadowRadius(3.);
        help.setShadowOffset(CGSize::ZERO);
        help.setHidden(true);
        let camera = Camera {
            position: CGPoint::ZERO,
            zoom: 1.,
        };
        let origin_workspace = workspaces.iter().position(|w| w.is_active).unwrap_or(0);
        let home_anchor = CGPoint::new(0., origin_workspace as f64);
        let workspace_height = workspaces
            .iter()
            .map(|ws| ws.display_frame.size.height)
            .fold(info.frame.size.height, f64::max);
        let selection = Selection {
            workspace: workspaces[origin_workspace].index,
            window: workspaces[origin_workspace].focused_window,
        };
        let regions = workspaces
            .iter()
            .enumerate()
            .map(|(slot, ws)| {
                WorkspaceRegion::new(
                    ws,
                    CGPoint::new(
                        workspace_offset(ws, &info),
                        (slot as f64 - home_anchor.y) * (workspace_height + 120.),
                    ),
                    &root,
                    scale,
                )
            })
            .collect();
        let mut d = Self {
            info,
            bounds,
            safe_top,
            scale,
            home_anchor,
            workspace_height,
            regions,
            workspaces,
            selection,
            windows: Vec::new(),
            camera,
            home: camera,
            desktop: camera,
            motion: None,
            background,
            root,
            pictures,
            focus_ring,
            controls,
            active: false,
            percentage,
            help,
            help_index: None,
            last_percentage: 34,
            captures: None,
            clock: None,
            camera_input: Instant::now(),
            sources: Vec::new(),
            policy_dirty: true,
            capture_dirty: Arc::new(AtomicBool::new(true)),
            capture_pixels: CAPTURE_PIXELS,
            refresh_rate: screen.maximumFramesPerSecond().max(1) as f32,
            decoration_duration: 0.,
            wake: None,
            dragged: None,
            applied: None,
            _surface: surface,
            _window: window,
        };
        d.reconcile();
        d.home = d.default_camera();
        d.desktop = d.desktop_camera();
        d.camera = d.desktop;
        d._window.order_above(None).ok()?;
        Some(d)
    }

    fn workspace_origin(&self, index: usize) -> CGPoint {
        self.workspaces
            .iter()
            .find(|ws| ws.index == index)
            .and_then(|ws| self.regions.iter().find(|r| r.id == ws.workspace_id))
            .map_or(CGPoint::ZERO, |r| r.origin)
    }

    fn window_origin(&self, ws: &RuntimeWorkspaceData) -> CGPoint {
        let home = self.workspace_origin(ws.index);
        CGPoint::new(
            home.x - ws.display_frame.origin.x,
            home.y - ws.display_frame.origin.y
                + (self.workspace_height - ws.display_frame.size.height) / 2.,
        )
    }

    fn home_for_slot(&self, slot: usize) -> CGPoint {
        CGPoint::new(
            0.,
            (slot as f64 - self.home_anchor.y) * (self.workspace_height + 120.),
        )
    }

    fn reconcile(&mut self) {
        self.regions.retain(|r| {
            let keep = self.workspaces.iter().any(|ws| ws.workspace_id == r.id);
            if !keep {
                r.label.removeFromSuperlayer();
            }
            keep
        });
        for ws in &self.workspaces {
            if !self.regions.iter().any(|r| r.id == ws.workspace_id) {
                let slot = (0..=self.regions.len())
                    .find(|&i| !self.regions.iter().any(|r| r.origin.y == self.home_for_slot(i).y))
                    .unwrap();
                let mut origin = self.home_for_slot(slot);
                origin.x = workspace_offset(ws, &self.info);
                self.regions.push(WorkspaceRegion::new(ws, origin, &self.root, self.scale));
            }
        }
        let previous_order: Vec<_> =
            self.windows.iter().map(|w| (w.data.id, w.data.info.sys_id)).collect();
        let mut old = std::mem::take(&mut self.windows);
        // Map each workspace's real unparked geometry by a stable translation, never a layout.
        for ws in &self.workspaces {
            let home = if ws.layout_mode == "scrolling" {
                // Native viewport scrolling is a shared translation. Preserve a
                // stable tiled anchor while real topology/size edits move its neighbors.
                old.iter()
                    .filter(|w| w.workspace == ws.workspace_id && !w.data.is_floating)
                    .find_map(|w| {
                        let data = ws.windows.iter().find(|data| {
                            data.id == w.data.id
                                && !data.is_floating
                                && data.layout_frame.is_some()
                                && data.layout_position == w.data.layout_position
                        })?;
                        let native = data.layout_frame.unwrap_or(data.info.frame);
                        Some(CGPoint::new(
                            w.world.origin.x - native.origin.x,
                            w.world.origin.y - native.origin.y,
                        ))
                    })
                    .unwrap_or_else(|| self.window_origin(ws))
            } else {
                self.window_origin(ws)
            };
            for data in &ws.windows {
                if let Some(i) = old.iter().position(|w| w.data.id == data.id) {
                    let mut w = old.remove(i);
                    let native = data.layout_frame.unwrap_or(data.info.frame);
                    w.world = CGRect::new(
                        CGPoint::new(native.origin.x + home.x, native.origin.y + home.y),
                        native.size,
                    );
                    w.data = data.clone();
                    w.workspace = ws.workspace_id;
                    w.workspace_index = ws.index;
                    self.windows.push(w);
                } else {
                    let native = data.layout_frame.unwrap_or(data.info.frame);
                    let world = rect(
                        native.origin.x + home.x,
                        native.origin.y + home.y,
                        native.size.width,
                        native.size.height,
                    );
                    let icon = app_icon(data.id.pid);
                    self.windows.push(SceneWindow::new(data.clone(), ws, world, self.scale, icon));
                }
            }
        }
        for w in old {
            w.detach();
        }
        let inventory_changed = previous_order.len() != self.windows.len()
            || self
                .windows
                .iter()
                .any(|w| !previous_order.contains(&(w.data.id, w.data.info.sys_id)));
        if inventory_changed {
            let order = crate::sys::window_server::stacking_order();
            self.windows.sort_by_key(|w| {
                std::cmp::Reverse(
                    order
                        .iter()
                        .position(|id| Some(*id) == w.data.info.sys_id)
                        .unwrap_or(usize::MAX),
                )
            });
        } else {
            self.windows.sort_by_key(|w| {
                previous_order.iter().position(|(id, _)| *id == w.data.id).unwrap()
            });
        }
        for w in &self.windows {
            self.pictures.addSublayer(&w.shadow);
        }
        for region in &mut self.regions {
            if let Some(ws) = self.workspaces.iter().find(|ws| ws.workspace_id == region.id) {
                region.update_label(ws, &self.windows);
                region.drops.action_override = (ws.layout_mode == "stack")
                    .then_some(crate::layout_engine::WindowDropAction::Swap);
                region.drops.targets.clear();
                region.drops.targets.extend(
                    self.windows
                        .iter()
                        .rev()
                        .filter(|w| w.workspace == region.id && !w.data.is_floating)
                        .map(|w| crate::actor::drag::DragSceneTarget {
                            window: w.data.id,
                            space: ws.space,
                            frame: w.world,
                        }),
                );
            }
        }
        self.update_stacking(self.selection.window);
        self.invalidate_scene();
    }

    fn desktop_camera(&self) -> Camera {
        let workspace = self.workspaces.iter().find(|ws| ws.is_active);
        let window = workspace.and_then(|ws| {
            self.windows
                .iter()
                .find(|w| Some(w.data.id) == ws.focused_window)
                .or_else(|| self.windows.iter().find(|w| w.workspace == ws.workspace_id))
        });
        let position = window
            .map(|w| w.desktop_position(w.data.info.frame, self.bounds))
            .unwrap_or_else(|| {
                workspace.map_or(CGPoint::ZERO, |ws| self.workspace_origin(ws.index))
            });
        Camera { zoom: 1., position }
    }

    fn default_camera(&self) -> Camera {
        let workspace = self.workspaces.iter().find(|w| w.is_active).unwrap_or(&self.workspaces[0]);
        let origin = self.workspace_origin(workspace.index);
        Camera {
            zoom: OVERVIEW_ZOOM,
            position: CGPoint::new(
                self.info.frame.size.width / 2. - self.bounds.size.width / (2. * OVERVIEW_ZOOM),
                origin.y + self.workspace_height / 2.
                    - self.bounds.size.height / (2. * OVERVIEW_ZOOM),
            ),
        }
    }

    fn empty_workspace_frame(&self, workspace: &RuntimeWorkspaceData) -> CGRect {
        CGRect::new(self.workspace_origin(workspace.index), self.info.frame.size)
    }

    fn fit(&self, workspace: Option<&RuntimeWorkspaceData>) -> Camera {
        self.windows
            .iter()
            .filter(|w| workspace.is_none_or(|ws| w.workspace == ws.workspace_id))
            .map(|w| w.world)
            .chain(
                self.workspaces
                    .iter()
                    .filter(|ws| workspace.is_none() && ws.windows.is_empty())
                    .map(|ws| self.empty_workspace_frame(ws)),
            )
            .reduce(union)
            .or_else(|| workspace.map(|ws| self.empty_workspace_frame(ws)))
            .map(|r| Camera::fit(r, self.bounds.size))
            .unwrap_or(self.camera)
    }

    fn invalidate_scene(&mut self) {
        self.applied = None;
        self.policy_dirty = true;
    }

    fn apply_camera(&mut self, decorations: f32) {
        let camera = self.motion.as_ref().map_or(self.camera, |motion| motion.to);
        if self.applied == Some((camera, decorations))
            && !self.policy_dirty
            && self.motion.as_ref().is_none_or(|motion| motion.submitted)
        {
            return;
        }
        let previous = self.applied.replace((camera, decorations));
        let zoom = camera.zoom;
        let geometry = previous.is_none();
        let zoom_changed = previous.is_none_or(|(camera, _)| camera.zoom != zoom);
        let opacity_changed = previous.is_none_or(|(_, opacity)| opacity != decorations);
        let key = NSString::from_str("camera");
        let submitting = self.motion.as_ref().is_some_and(|motion| !motion.submitted);
        if let Some(motion) = &mut self.motion {
            if !motion.submitted {
                motion.submitted = true;
                motion.start = Instant::now();
                let animation =
                    CABasicAnimation::animationWithKeyPath(Some(&NSString::from_str("transform")));
                let from = unsafe { NSValue::valueWithCATransform3D(motion.from.transform()) };
                let to = unsafe { NSValue::valueWithCATransform3D(motion.to.transform()) };
                unsafe {
                    animation.setFromValue(Some(&from));
                    animation.setToValue(Some(&to));
                }
                animation.setTimingFunction(Some(&motion.timing_function()));
                animation.setDuration(motion.duration);
                if animation.respondsToSelector(objc2::sel!(setPreferredFrameRateRange:)) {
                    animation.setPreferredFrameRateRange(objc2_quartz_core::CAFrameRateRange::new(
                        30_f32.min(self.refresh_rate),
                        self.refresh_rate,
                        self.refresh_rate,
                    ));
                }
                let completion = CameraCompletion::alloc()
                    .set_ivars((motion.completed.clone(), self.wake.clone()));
                let completion: Retained<CameraCompletion> =
                    unsafe { objc2::msg_send![super(completion), init] };
                animation.setDelegate(Some(ProtocolObject::from_ref(&*completion)));
                self.pictures.setPosition(CGPoint::ZERO);
                self.pictures.setTransform(motion.to.transform());
                self.pictures.addAnimation_forKey(&animation, Some(&key));
                if let Some(clock) = &self.clock {
                    clock.set_paused(true);
                }
            }
        } else {
            self.pictures.removeAnimationForKey(&key);
            self.pictures.setPosition(CGPoint::ZERO);
            self.pictures.setTransform(self.camera.transform());
        }
        // Once exit chrome has faded, the compositor needs no decoration,
        // percentage-text, culling, or geometry writes on subsequent ticks.
        if !geometry
            && !submitting
            && !opacity_changed
            && decorations == 0.
            && self.motion.is_some()
        {
            return;
        }
        let factor = (zoom / OVERVIEW_ZOOM).sqrt().clamp(0.75, 1.1);
        let viewport = CGRect::new(CGPoint::ZERO, self.bounds.size);
        for region in &self.regions {
            let bounds = region.bounds.unwrap_or(CGRect::new(
                region.origin,
                CGSize::new(self.info.frame.size.width, self.workspace_height),
            ));
            let group = camera.frame(bounds);
            let visible =
                intersects(group, viewport) && group.max().y >= self.safe_top + 44. * factor;
            let was_visible = !region.label.isHidden() && region.label.opacity() > 0.;
            let hidden = !visible
                && (!was_visible
                    || self
                        .motion
                        .as_ref()
                        .is_none_or(|motion| !intersects(motion.from.frame(bounds), viewport)));
            if !hidden {
                let width = region.label.bounds().size.width * factor;
                let x =
                    group.origin.x.max(12.).min((self.bounds.size.width - width - 12.).max(12.));
                let y = (group.origin.y - 38. * factor).max(self.safe_top + 12.);
                let position = CGPoint::new(x, y);
                if submitting || !was_visible || self.motion.is_none() {
                    place_workspace_label(
                        &region.label,
                        position,
                        self.motion.as_ref().filter(|_| submitting),
                    );
                } else {
                    region.label.setPosition(position);
                }
                if zoom_changed || !was_visible {
                    region.label.setAffineTransform(CGAffineTransform {
                        a: factor,
                        b: 0.,
                        c: 0.,
                        d: factor,
                        tx: 0.,
                        ty: 0.,
                    });
                }
            }
            if region.label.isHidden() != hidden {
                region.label.setHidden(hidden);
            }
            if opacity_changed {
                decoration_fade(&region.label, false, decorations, self.decoration_duration);
            }
        }
        for w in &self.windows {
            let visible = intersects(camera.frame(w.world), viewport)
                || self.motion.as_ref().is_some_and(|m| {
                    intersects(union(m.from.frame(w.world), m.to.frame(w.world)), viewport)
                });
            let hidden = !visible || self.dragged == Some(w.data.id);
            if w.shadow.isHidden() != hidden {
                w.shadow.setHidden(hidden);
            }
            if opacity_changed {
                if w.preview.has_frame() {
                    w.shadow.setOpacity(1.);
                } else {
                    decoration_fade(&w.shadow, false, decorations, self.decoration_duration);
                }
                decoration_fade(&w.shadow, true, 0.28 * decorations, self.decoration_duration);
            }
            if geometry {
                w.apply_geometry();
            }
        }
        self.update_focus_ring(decorations);
        let percent = (self.camera.zoom * 100.).round() as i32;
        if !self.controls.isHidden() && percent != self.last_percentage {
            set_text(&self.percentage, &format!("{percent}%"));
            self.last_percentage = percent;
        }
        if opacity_changed {
            decoration_fade(&self.controls, false, decorations, self.decoration_duration);
        }
    }

    fn update_focus_ring(&self, opacity: f32) {
        let selected = self.windows.iter().find(|w| Some(w.data.id) == self.selection.window);
        let visible = self.active && self.dragged != self.selection.window && selected.is_some();
        self.focus_ring.setHidden(!visible);
        if let Some(w) = selected {
            self.focus_ring.setFrame(w.world);
            self.focus_ring.setBorderWidth(
                2.5 / self.applied.map_or(self.camera.zoom, |(camera, _)| camera.zoom),
            );
            self.focus_ring.setCornerRadius(10.);
        }
        if self.focus_ring.opacity() != opacity {
            decoration_fade(&self.focus_ring, false, opacity, self.decoration_duration);
        }
    }

    fn request_camera_frame(&mut self) {
        self.camera_input = Instant::now();
        if let Some(clock) = &self.clock {
            clock.set_paused(self.motion.as_ref().is_some_and(|motion| motion.submitted));
        }
    }

    fn animate(&mut self, to: Camera, duration: f64) {
        let now = Instant::now();
        let velocity = self.motion.as_ref().map(|motion| {
            let t =
                (now.duration_since(motion.start).as_secs_f64() / motion.duration).clamp(0., 1.);
            let derivative = match motion.curve {
                MotionCurve::Enter => 3. * (1. - t).powi(2),
                MotionCurve::Smooth => 6. * t * (1. - t),
                MotionCurve::Retarget(slope) => {
                    slope + 2. * (3. - 2. * slope) * t + 3. * (slope - 2.) * t * t
                }
            } / motion.duration;
            let a = motion.from.transform();
            let b = motion.to.transform();
            [
                (b.m11 - a.m11) * derivative,
                (b.m41 - a.m41) * derivative,
                (b.m42 - a.m42) * derivative,
            ]
        });
        self.sample(now);
        let curve = velocity.map_or(MotionCurve::Enter, |velocity| {
            let a = self.camera.transform();
            let b = to.transform();
            let delta = [b.m11 - a.m11, b.m41 - a.m41, b.m42 - a.m42];
            let distance = delta.iter().map(|v| v * v).sum::<f64>();
            let slope = if distance > 1e-9 {
                velocity.iter().zip(delta).map(|(v, d)| v * d).sum::<f64>() * duration / distance
            } else {
                0.
            };
            // A scalar transform animation cannot preserve sideways velocity.
            // Projection preserves forward speed; clamping prevents overshoot.
            MotionCurve::Retarget(slope.clamp(0., 3.))
        });
        self.pictures.removeAnimationForKey(&NSString::from_str("camera"));
        self.pictures.setTransform(self.camera.transform());
        self.motion = Some(Motion {
            from: self.camera,
            to,
            start: Instant::now(),
            duration: duration.max(0.001),
            curve,
            submitted: false,
            completed: Arc::new(AtomicBool::new(false)),
        });
        self.request_camera_frame();
    }

    fn sample(&mut self, now: Instant) {
        if let Some(motion) = &self.motion {
            let (camera, done) = motion.sample(now);
            self.camera = unsafe { self.pictures.presentationLayer() }
                .filter(|_| motion.submitted)
                .map(|layer| {
                    let t = layer.transform();
                    Camera {
                        zoom: t.m11,
                        position: CGPoint::new(-t.m41 / t.m11, -t.m42 / t.m11),
                    }
                })
                .unwrap_or(camera);
            if motion.completed.load(Ordering::Acquire)
                || (!motion.submitted && done)
                || now.duration_since(motion.start).as_secs_f64() >= motion.duration + 0.25
            {
                self.camera = motion.to;
                self.motion = None;
                self.decoration_duration = 0.;
                self.policy_dirty = true;
                self.request_camera_frame();
            }
        }
    }

    fn local(&self, p: CGPoint) -> CGPoint {
        CGPoint::new(p.x - self.bounds.origin.x, p.y - self.bounds.origin.y)
    }

    fn toolbar_item_at(&self, local: CGPoint) -> Option<usize> {
        let frame = self.controls.frame();
        if self.controls.isHidden() || !contains(frame, local) {
            return None;
        }
        let x = local.x - frame.origin.x;
        [36., 82., 112., 162., 204., 237., 270.].iter().position(|end| x < *end)
    }

    fn workspace_label_at(&self, local: CGPoint) -> Option<crate::model::VirtualWorkspaceId> {
        self.regions
            .iter()
            .find(|r| !r.label.isHidden() && contains(r.label.frame(), local))
            .map(|r| r.id)
    }

    /// Keep capture inventory stable while focus changes the visible stacking order.
    fn update_stacking(&mut self, selected: Option<WindowId>) {
        let mut ranks = std::collections::HashMap::with_capacity(self.windows.len());
        for (index, w) in self.windows.iter().enumerate() {
            let focused =
                self.workspaces.iter().find(|ws| ws.workspace_id == w.workspace).and_then(|ws| {
                    selected
                        .filter(|id| ws.windows.iter().any(|window| window.id == *id))
                        .or(ws.focused_window)
                });
            let rank = if w.data.is_floating {
                3
            } else if focused == Some(w.data.id) {
                2
            } else {
                1
            };
            w.shadow.setZPosition(rank as f64 * 0.5);
            ranks.insert(w.data.id, (rank, index));
        }
        // Drag targeting uses front-to-back order, just like pointer picking.
        for region in &mut self.regions {
            region.drops.targets.sort_by_key(|t| {
                std::cmp::Reverse(ranks.get(&t.window).copied().unwrap_or_default())
            });
        }
    }

    fn hit(&self, p: CGPoint) -> Option<usize> {
        let world = self.camera.unproject(self.local(p));
        self.windows
            .iter()
            .enumerate()
            .filter(|(_, w)| contains(w.world, world))
            .max_by(|(_, a), (_, b)| a.shadow.zPosition().total_cmp(&b.shadow.zPosition()))
            .map(|(index, _)| index)
    }

    fn warm_preview_sizes(&self, camera: Camera) -> impl Iterator<Item = WarmPreviewSize> + '_ {
        let desktop = self.desktop_camera();
        let viewport = self.bounds.size;
        self.windows.iter().filter_map(move |w| {
            let window_id = w.data.info.sys_id?.as_u32();
            let start = desktop.frame(w.world);
            let end = camera.frame(w.world);
            // CA interpolates the projected edges. Intersect the four intervals
            // in which a window overlaps the viewport to find its peak on-screen size.
            let edges = |frame: CGRect| {
                [
                    frame.max().x,
                    frame.max().y,
                    viewport.width - frame.min().x,
                    viewport.height - frame.min().y,
                ]
            };
            let mut first: f64 = 0.;
            let mut last: f64 = 1.;
            for (a, b) in edges(start).into_iter().zip(edges(end)) {
                if a <= 0. && b <= 0. {
                    first = 2.;
                    break;
                }
                if a < 0. {
                    first = first.max(a / (a - b));
                } else if b < 0. {
                    last = last.min(a / (a - b));
                }
            }
            let scale = if first <= last {
                let progress = if camera.zoom >= desktop.zoom {
                    last
                } else {
                    first
                };
                self.scale * (desktop.zoom + (camera.zoom - desktop.zoom) * progress).min(1.)
            } else {
                // Keep parked cards that stay offscreen at point resolution.
                self.scale.min(1.) * camera.zoom.min(OFFSCREEN_PREVIEW_ZOOM)
            };
            Some(WarmPreviewSize {
                window_id,
                process_id: w.data.id.pid,
                width: (w.world.size.width * scale).ceil().max(1.) as usize,
                height: (w.world.size.height * scale).ceil().max(1.) as usize,
            })
        })
    }

    fn update_sources_at(&mut self, selected: Option<WindowId>, immediate: bool, camera: Camera) {
        if !self.policy_dirty && !immediate {
            return;
        }
        let viewport = CGRect::new(CGPoint::ZERO, self.bounds.size);
        let captured = self.windows.iter().filter_map(|w| Some((w, w.data.info.sys_id?.as_u32())));
        let inventory_changed = captured
            .clone()
            .map(|(w, id)| (id, w.data.id.pid))
            .ne(self.sources.iter().map(|s| (s.window_id, s.process_id)));
        // Interactive camera updates can arrive at 120+ Hz. Reuse the current
        // capture sizes until input settles instead of reconfiguring SCStreams
        // for every fractional zoom. The existing input clock covers this tail.
        if !immediate
            && !inventory_changed
            && self.dragged.is_none()
            && self.camera_input.elapsed() < Duration::from_millis(100)
        {
            return;
        }
        let weight = |w: &SceneWindow| {
            if intersects(camera.frame(w.world), viewport) || self.dragged == Some(w.data.id) {
                if selected == Some(w.data.id) { 4 } else { 2 }
            } else {
                1
            }
        };
        let total_weight = captured.clone().map(|(w, _)| weight(w)).sum::<usize>().max(1);
        self.sources.clear();
        for (w, window_id) in captured {
            let projected = camera.frame(w.world);
            let visible = intersects(projected, viewport) || self.dragged == Some(w.data.id);
            let important = selected == Some(w.data.id);
            let zoom = self
                .motion
                .as_ref()
                .filter(|m| intersects(m.to.frame(w.world), viewport))
                .map_or(camera.zoom, |m| m.to.zoom.max(camera.zoom));
            let zoom = zoom.min(if visible { 1. } else { OFFSCREEN_PREVIEW_ZOOM });
            let width = (w.world.size.width * zoom * self.scale).ceil().max(1.) as usize;
            let height = (w.world.size.height * zoom * self.scale).ceil().max(1.) as usize;
            let pixels = (self.capture_pixels as f64 * weight(w) as f64 / total_weight as f64)
                .min(if important { 2_000_000. } else { 900_000. })
                .max(1.);
            let shrink = (pixels / (width as f64 * height as f64)).sqrt().min(1.);
            let width = (width as f64 * shrink).floor().max(1.) as usize;
            let height = (height as f64 * shrink).floor().max(1.) as usize;
            self.sources.push(cgs::screencapture::preview::PreviewSource {
                window_id,
                process_id: w.data.id.pid,
                mode: if visible {
                    cgs::screencapture::preview::CaptureMode::Live
                } else {
                    cgs::screencapture::preview::CaptureMode::Snapshot
                },
                resolution: cgs::screencapture::preview::CaptureResolution::Thumbnail {
                    width,
                    height,
                },
                priority: if important && visible {
                    3
                } else if visible {
                    1
                } else {
                    -1
                },
                frame_interval: Duration::from_secs_f64(
                    1. / if important {
                        if camera.zoom >= 0.75 { 30. } else { 15. }
                    } else {
                        5.
                    },
                ),
            });
        }
        if let Some(m) = &mut self.captures {
            let result = if inventory_changed {
                m.set_sources(&self.sources)
            } else {
                m.update_sources(&self.sources)
            };
            if let Err(error) = result {
                tracing::warn!(?error, "Spatial source update failed");
            }
        }
        self.policy_dirty = false;
    }
}

fn set_desktop_snapshot(background: &mut PreviewLayer, frame: &DesktopSurfaceFrame) {
    // A capture already contains the wallpaper sized and cropped for this display.
    unsafe {
        background.layer().setContentsGravity(objc2_quartz_core::kCAGravityResize);
    }
    background.set_desktop_frame(frame);
}

// Keep one capture per connected display and mode across overview sessions.
#[derive(Default)]
pub(crate) struct DesktopBackgrounds {
    entries: Vec<DesktopBackground>,
    displays: Vec<(u32, CGSize, f64, Option<crate::sys::screen::SpaceId>)>,
    appearance: Option<Retained<NSString>>,
    generation: u64,
}

struct DesktopBackground {
    display_id: u32,
    size: CGSize,
    scale: f64,
    wallpaper: Option<Retained<objc2_foundation::NSURL>>,
    generation: u64,
    snapshot: Option<cgs::screencapture::preview::DesktopSnapshot>,
    image: Option<DesktopSurfaceFrame>,
}

impl DesktopBackgrounds {
    fn sync_appearance(&mut self, appearance: Retained<NSString>) {
        if self.appearance.as_ref() != Some(&appearance) {
            // Dynamic wallpapers can change their rendered image without changing URL.
            // Drop pending captures too; their completion belongs to the old appearance.
            self.entries.clear();
            self.appearance = Some(appearance);
        }
    }

    pub(crate) fn displays_changed(&mut self, screens: &[ScreenInfo]) -> bool {
        let displays: Vec<_> = screens
            .iter()
            .map(|s| (s.id.as_u32(), s.frame.size, s.backing_scale, s.space))
            .collect();
        let changed = self.displays != displays;
        if changed {
            self.entries.retain(|entry| {
                let previous = self.displays.iter().find(|t| t.0 == entry.display_id);
                let current = displays.iter().find(|t| t.0 == entry.display_id);
                current.is_some_and(|new| previous.is_none_or(|old| old == new))
            });
            self.displays = displays;
        }
        changed
    }

    pub(crate) fn sync(&mut self, mtm: MainThreadMarker, wake: &Sender) {
        self.sync_appearance(NSApplication::sharedApplication(mtm).effectiveAppearance().name());
        if !CGPreflightScreenCaptureAccess() {
            self.entries.clear();
            return;
        }
        let workspace = NSWorkspace::sharedWorkspace();
        let screens: Vec<_> = NSScreen::screens(mtm)
            .iter()
            .filter_map(|screen| {
                let display = screen.get_number().ok()?.as_u32();
                Some((
                    display,
                    CGDisplayBounds(display).size,
                    screen.backingScaleFactor(),
                    workspace.desktopImageURLForScreen(&screen),
                ))
            })
            .collect();
        self.entries.retain(|entry| {
            screens.iter().any(|(id, size, scale, wallpaper)| {
                (*id, *size, *scale) == (entry.display_id, entry.size, entry.scale)
                    && wallpaper == &entry.wallpaper
            }) && (entry.image.is_some() || entry.snapshot.is_some())
        });
        for (display_id, size, scale, wallpaper) in screens {
            if self.entries.iter().any(|entry| entry.display_id == display_id) {
                continue;
            }
            let wake = wake.clone();
            self.generation += 1;
            let generation = self.generation;
            // Capture half a pixel per point for the dimmed overview background.
            match cgs::screencapture::preview::DesktopSnapshot::new(display_id, 0.5, move || {
                wake.send(Event::DesktopBackgroundReady(display_id, generation));
            }) {
                Ok(snapshot) => self.entries.push(DesktopBackground {
                    display_id,
                    size,
                    scale,
                    wallpaper,
                    generation,
                    snapshot: Some(snapshot),
                    image: None,
                }),
                Err(error) => {
                    tracing::warn!(display_id, ?error, "Desktop snapshot unavailable");
                }
            }
        }
    }

    pub(crate) fn ready(
        &mut self,
        display_id: u32,
        generation: u64,
    ) -> Option<&DesktopSurfaceFrame> {
        let entry = self.entries.iter().find(|entry| entry.display_id == display_id)?;
        (entry.generation == generation).then(|| self.image(display_id)).flatten()
    }

    pub(crate) fn image(&mut self, display_id: u32) -> Option<&DesktopSurfaceFrame> {
        let entry = self.entries.iter_mut().find(|entry| entry.display_id == display_id)?;
        if let Some(pending) = &entry.snapshot {
            match pending.take_frame() {
                Ok(Some(captured)) => {
                    entry.image = Some(captured);
                    entry.snapshot = None;
                }
                Err(error) => {
                    tracing::warn!(display_id, ?error, "Desktop background unavailable");
                    entry.snapshot = None;
                }
                Ok(None) => {}
            }
        }
        entry.image.as_ref()
    }
}

struct ViewState {
    camera: Camera,
    anchor: CGPoint,
    workspace: Option<crate::model::VirtualWorkspaceId>,
    selection: Selection,
    homes: Vec<(crate::model::VirtualWorkspaceId, f64)>,
    capture_dirty: Arc<AtomicBool>,
}
#[derive(Default)]
pub(crate) struct PreviewCache {
    captures: Vec<(
        ScreenInfo,
        CGRect,
        f64,
        cgs::screencapture::preview::PreviewCaptureSession,
        ViewState,
    )>,
}
impl PreviewCache {
    pub(crate) fn retain_displays(&mut self, screens: &[ScreenInfo]) {
        self.captures.retain(|(cached, _, _, _, _)| {
            screens.iter().any(|screen| {
                screen.id == cached.id
                    && screen.display_uuid == cached.display_uuid
                    && screen.space == cached.space
                    && screen.backing_scale == cached.backing_scale
                    && screen.frame == cached.frame
            })
        });
    }

    fn take(
        &mut self,
        d: &mut DisplayOverview,
    ) -> Option<cgs::screencapture::preview::PreviewCaptureSession> {
        self.captures.retain(|(key, bounds, scale, _, _)| {
            key.display_uuid != d.info.display_uuid
                || (key.id == d.info.id
                    && key.space == d.info.space
                    && *bounds == d.bounds
                    && *scale == d.scale)
        });
        let i = self
            .captures
            .iter()
            .position(|(key, _, _, _, _)| key.display_uuid == d.info.display_uuid)?;
        let (_, _, _, captures, state) = self.captures.swap_remove(i);
        d.capture_dirty = state.capture_dirty;
        if state
            .homes
            .iter()
            .map(|(id, _)| *id)
            .eq(d.workspaces.iter().map(|ws| ws.workspace_id))
        {
            d.home_anchor = state.anchor;
            for region in &mut d.regions {
                if let Some((_, y)) = state.homes.iter().find(|(id, _)| *id == region.id) {
                    region.origin.y = *y;
                }
            }
            d.home = state.camera;
            let active_ws = d.workspaces.iter().find(|ws| ws.is_active);
            if state.workspace == active_ws.map(|ws| ws.workspace_id)
                && let Some(ws) =
                    d.workspaces.iter().find(|ws| ws.index == state.selection.workspace)
            {
                d.selection = Selection {
                    workspace: ws.index,
                    window: ws
                        .focused_window
                        .filter(|id| d.windows.iter().any(|w| w.data.id == *id)),
                };
            }
            d.home.position.x =
                d.info.frame.size.width / 2. - d.bounds.size.width / (2. * d.home.zoom);
            if state.workspace != active_ws.map(|ws| ws.workspace_id) {
                let origin = active_ws.map_or(CGPoint::ZERO, |ws| d.workspace_origin(ws.index));
                d.home.position.y =
                    origin.y + d.workspace_height / 2. - d.bounds.size.height / (2. * d.home.zoom);
            }
            for ws in &d.workspaces {
                let origin = d.window_origin(ws);
                for w in d.windows.iter_mut().filter(|w| w.workspace == ws.workspace_id) {
                    let native = w.data.layout_frame.unwrap_or(w.data.info.frame);
                    w.world = rect(
                        native.origin.x + origin.x,
                        native.origin.y + origin.y,
                        native.size.width,
                        native.size.height,
                    );
                }
            }
            d.reconcile();
            // Every display starts aligned to its own native desktop, including negative origins.
            d.camera = d.desktop_camera();
        }
        Some(captures)
    }
}

fn start_display(
    d: &mut DisplayOverview,
    enabled: bool,
    wake: &crate::actor::mission_control::Sender,
    mut cache: Option<&mut PreviewCache>,
) {
    let tx = wake.clone();
    d.wake = Some(wake.clone());
    d.clock = Some(crate::sys::display_link::DisplayLink::for_display_callback(
        d.info.id.as_u32(),
        move || tx.send(crate::actor::mission_control::Event::PumpPreviews),
    ));
    if enabled {
        d.captures = cache.as_mut().and_then(|c| c.take(d));
        if d.captures.is_none() {
            let tx = wake.clone();
            let dirty = d.capture_dirty.clone();
            d.captures = cgs::screencapture::preview::PreviewCaptureSession::new(move || {
                if !dirty.swap(true, Ordering::AcqRel) {
                    tx.send(crate::actor::mission_control::Event::PumpPreviews);
                }
            })
            .map_err(|error| tracing::warn!(?error, "Spatial capture unavailable"))
            .ok();
        }
        d.capture_dirty.store(true, Ordering::Release);
    }
}

struct Drag {
    window: WindowId,
    display: usize,
    start: CGPoint,
    anchor: CGPoint,
    original: CGRect,
    moved: bool,
    pending: bool,
    destination: usize,
    canvas: Option<cgs::screencapture::preview::PreviewLayer>,
    badge: Retained<CALayer>,
    overlay: Retained<CALayer>,
    point: CGPoint,
    last_tick: Instant,
    indicator: Retained<CALayer>,
}

impl Drag {
    fn update_preview(&mut self, source: &DisplayOverview) {
        if let Some(canvas) = &mut self.canvas
            && let Some(owner) = &source.captures
            && let Some(w) = source.windows.iter().find(|w| w.data.id == self.window)
            && let Some(frame) = w.data.info.sys_id.and_then(|id| owner.captured_frame(id.as_u32()))
        {
            canvas.set_surface_frame(&frame);
        }
    }
}

/// A swipe driving the camera between the desktop (0) and Overview (1).
struct ScrubState {
    session: u64,
    opening: bool,
    base: f64,
    progress: f64,
    target: f64,
    last_frame: Instant,
    control: Control,
}
impl ScrubState {
    fn new(session: u64, opening: bool, base: f64, now: Instant, control: Control) -> Self {
        Self {
            session,
            opening,
            base,
            progress: base,
            target: base,
            last_frame: now,
            control,
        }
    }

    fn advance(&mut self, now: Instant) {
        const SCRUB_TAU: f64 = 0.016;
        if let Some(motion) = self.control.latest_overview(self.session) {
            self.target = rubber_band(self.base + motion.travel);
        }
        let dt = now.duration_since(self.last_frame).as_secs_f64().min(0.05);
        self.last_frame = now;
        self.progress += (self.target - self.progress) * (1. - (-dt / SCRUB_TAU).exp());
        if dt == 0. || (self.target - self.progress).abs() < 5e-4 {
            self.progress = self.target;
        }
    }

    /// Whether releasing now settles in Overview. Decides from raw, unsmoothed travel.
    fn commits(&self, travel: f64, velocity: f64, threshold: f64, cancelled: bool) -> bool {
        if cancelled {
            return !self.opening;
        } else if velocity.abs() >= 1.6 {
            return velocity > 0.;
        }
        let projected = self.base + travel + velocity * 0.14;
        let threshold = threshold.clamp(0., 1.);
        if self.opening {
            projected >= threshold
        } else {
            projected > 1. - threshold
        }
    }

    fn camera(&self, desktop: Camera, overview: Camera) -> Camera {
        // Overshooting a zoom out must not project the zoom through zero.
        let span = (desktop.zoom - overview.zoom).max(f64::MIN_POSITIVE);
        desktop.mix(overview, self.progress.min(1. + overview.zoom * 0.5 / span))
    }

    fn decorations(&self) -> f32 { smoothstep((self.progress - 0.08) / 0.52) }

    fn apply(&self, displays: &mut [DisplayOverview]) -> bool {
        let decorations = self.decorations();
        let wallpaper = smoothstep(self.progress / 0.12);
        let mut changed = false;
        for d in displays {
            let camera = self.camera(d.desktop, d.home);
            // An empty workspace keeps its camera still while the wallpaper fades.
            if d.motion.take().is_some()
                || d.applied != Some((camera, decorations))
                || d.background.layer().opacity() != wallpaper
            {
                d.decoration_duration = 0.;
                d.camera = camera;
                decoration_fade(d.background.layer(), false, wallpaper, 0.);
                d.apply_camera(decorations);
                changed = true;
            }
            d.request_camera_frame();
        }
        changed
    }
}

// Waiting keeps the real desktop visible until an actual preview has presented, along
// with a swipe that is already pulling Overview open.
// Exiting keeps textures until the reactor has installed a visible, matching real window.
enum Phase {
    Waiting(Instant, Option<ScrubState>),
    Scrubbing(ScrubState),
    Entering,
    Overview,
    Exiting {
        window: Option<WindowId>,
        start: Instant,
        target_ready: bool,
        focus_ready: bool,
    },
}

impl Phase {
    fn presented(&self) -> bool { matches!(self, Phase::Entering | Phase::Overview) }
}

struct ExitScene {
    target: OverviewTarget,
    outgoing: Vec<WindowId>,
    start: Instant,
    duration: f64,
}

pub struct OverviewSession {
    displays: Vec<DisplayOverview>,
    active: usize,
    selection: Selection,
    drag: Option<Drag>,
    pending_drop: Option<(Drag, Option<cgs::screencapture::preview::PreviewSurfaceFrame>)>,
    pressed: Option<(CGPoint, Camera)>,
    drop: Option<OverviewDrop>,
    phase: Phase,
    exit: Option<ExitScene>,
    reveal: Option<Instant>,
    show_empty: bool,
    hide_toolbar: bool,
    prevent_wrapping: bool,
    shared: bool,
    duration: f64,
    fade_duration: f64,
    wake: Option<crate::actor::mission_control::Sender>,
    previews: bool,
}
impl Drop for OverviewSession {
    fn drop(&mut self) {
        NSCursor::arrowCursor().set();
        let _tx = LayerTransaction::disabled().flush_on_commit();
        for d in &self.displays {
            release_layer_tree(&d.root);
        }
        self.displays.clear();
    }
}

fn filter_workspaces(
    workspaces: &mut Vec<RuntimeWorkspaceData>,
    space: Option<crate::sys::screen::SpaceId>,
    shared: bool,
    show_empty: bool,
) {
    workspaces.retain_mut(|ws| {
        if shared {
            ws.is_active &= Some(ws.space) == space;
        }
        show_empty || !ws.windows.is_empty()
    });
}

impl OverviewSession {
    pub(crate) fn new(
        reactor: &ReactorHandle,
        mtm: MainThreadMarker,
        settings: &MissionControlSettings,
        shared: bool,
        backgrounds: &mut DesktopBackgrounds,
    ) -> Option<Self> {
        let construction_start = Instant::now();
        let _tx = LayerTransaction::disabled();
        let mut displays = Vec::new();
        let mut active = 0;
        for d in reactor.query_displays() {
            if (shared && !d.is_active_context) || d.info.space.is_none() || !d.is_visible_space {
                continue;
            }
            let mut workspaces = reactor.query_workspaces(if shared { None } else { d.info.space });
            filter_workspaces(
                &mut workspaces,
                d.info.space,
                shared,
                settings.show_empty_workspaces,
            );
            if workspaces.is_empty() {
                continue;
            }
            let wallpaper = backgrounds.image(d.info.id.as_u32());
            if let Some(view) = DisplayOverview::new(d.info, workspaces, mtm, wallpaper) {
                if d.is_active_context {
                    active = displays.len();
                }
                displays.push(view);
            }
        }
        tracing::debug!(
            displays = displays.len(),
            construction_ms = construction_start.elapsed().as_secs_f64() * 1000.,
            "Spatial overview hosts created"
        );
        let d = displays.get(active)?;
        let ws = d.workspaces.iter().find(|w| w.is_active).unwrap_or(&d.workspaces[0]);
        let selection = Selection {
            workspace: ws.index,
            window: ws.focused_window,
        };
        Some(Self {
            displays,
            active,
            selection,
            drag: None,
            pending_drop: None,
            pressed: None,
            drop: None,
            phase: Phase::Waiting(Instant::now(), None),
            exit: None,
            reveal: None,
            wake: None,
            previews: false,
            show_empty: settings.show_empty_workspaces,
            hide_toolbar: settings.hide_toolbar,
            prevent_wrapping: settings.prevent_wrapping,
            shared,
            duration: settings.fade_duration_ms.max(1.) / 1000.,
            fade_duration: if settings.fade_enabled {
                settings.fade_duration_ms.max(1.) / 1000.
            } else {
                0.
            },
        })
    }

    pub(crate) fn input_bounds(&self) -> Vec<CGRect> {
        self.displays.iter().map(|d| d.bounds).collect()
    }

    pub(crate) fn set_desktop_background(&mut self, display: u32, frame: &DesktopSurfaceFrame) {
        if let Some(d) = self.displays.iter_mut().find(|d| d.info.id.as_u32() == display) {
            let _tx = LayerTransaction::disabled().flush_on_commit();
            set_desktop_snapshot(&mut d.background, frame);
        }
    }

    pub(crate) fn is_empty(&self) -> bool { self.displays.is_empty() }

    pub(crate) fn take_drop(&mut self) -> Option<OverviewDrop> { self.drop.take() }

    pub(crate) fn start_previews(
        &mut self,
        enabled: bool,
        wake: crate::actor::mission_control::Sender,
        mut cache: Option<&mut PreviewCache>,
        gesture: Option<(u64, Control)>,
    ) {
        let swipe = gesture.is_some();
        let _tx = LayerTransaction::disabled().flush_on_commit();
        self.activate_display(self.active);
        self.wake = Some(wake.clone());
        self.previews = enabled;
        let pixels = CAPTURE_PIXELS / self.displays.len().max(1);
        for d in &mut self.displays {
            d.capture_pixels = pixels;
            start_display(d, enabled, &wake, cache.as_deref_mut());
            if !swipe && d.captures.is_none() {
                d.camera = d.home;
                d.background.layer().setOpacity(1.);
                d.apply_camera(1.);
            }
        }
        self.selection = self.displays[self.active].selection;
        self.change_selection(self.selection);
        // Cached IOSurfaces are already presentable. Submit the warm opening
        // before source inventory changes can initialize or resize captures.
        drop(_tx);
        if let Some((session, control)) = gesture {
            self.begin_gesture(session, true, control);
        } else {
            self.pump_previews();
        }
        for d in &mut self.displays {
            d.update_sources_at(d.selection.window, true, d.home);
        }
        if !swipe && self.displays.iter().all(|d| d.captures.is_none() || d.windows.is_empty()) {
            self.phase = Phase::Overview;
            for d in &mut self.displays {
                d.background.layer().setOpacity(1.);
                d.apply_camera(1.);
            }
        }
    }

    pub fn begin_gesture(&mut self, session: u64, opening: bool, control: Control) {
        let _tx = LayerTransaction::disabled().flush_on_commit();
        let now = Instant::now();
        let settled = matches!(self.phase, Phase::Overview);
        let exiting = matches!(self.phase, Phase::Exiting { .. });
        for d in &mut self.displays {
            if !exiting {
                d.sample(now);
            }
            if settled {
                d.home = d.camera;
            }
            d.desktop = match &d.motion {
                Some(exit) if exiting && opening => exit.to,
                _ => d.desktop_camera(),
            };
        }
        if exiting {
            self.interrupt();
        }
        let d = &self.displays[self.active];
        let span = d.desktop.zoom - d.home.zoom;
        let base = if matches!(self.phase, Phase::Waiting(..)) {
            0.
        } else if settled || span.abs() <= 1e-6 {
            f64::from(settled || !opening)
        } else {
            ((d.desktop.zoom - d.camera.zoom) / span).clamp(0., 1.)
        };
        let mut scrub = ScrubState::new(session, opening, base, now, control);
        scrub.advance(now);
        if let Phase::Waiting(_, pending) = &mut self.phase {
            *pending = Some(scrub);
            self.pump_previews();
        } else {
            scrub.apply(&mut self.displays);
            self.phase = Phase::Scrubbing(scrub);
        }
    }

    /// Returns true if the actor can dismiss immediately without a handoff.
    pub fn end_gesture(&mut self, motion: OverviewMotion, cancelled: bool, threshold: f64) -> bool {
        let (Phase::Waiting(_, Some(scrub)) | Phase::Scrubbing(scrub)) = &self.phase else {
            return false;
        };
        if scrub.session != motion.session {
            return false;
        }
        let overview = scrub.commits(motion.travel, motion.velocity, threshold, cancelled);
        let progress = scrub.progress;
        if let Phase::Waiting(_, pending) = &mut self.phase {
            *pending = None;
            return !overview;
        }
        if !overview && (progress <= 0.005 || !self.needs_handoff()) {
            return true;
        }
        let _tx = LayerTransaction::disabled().flush_on_commit();
        let delta = f64::from(overview) - progress;
        let overshoot = overview && progress > 1.;
        let (duration, slope) = release_motion(self.duration, delta, motion.velocity, overshoot);
        for d in &mut self.displays {
            d.animate(if overview { d.home } else { d.desktop }, duration);
            d.motion.as_mut().unwrap().curve = MotionCurve::Retarget(slope);
            if overview {
                decoration_fade(d.background.layer(), false, 1., duration.min(0.12));
            } else if progress < 0.12 {
                // The wallpaper is still translucent; do not snap it away on dismiss.
                decoration_fade(d.background.layer(), false, 0., duration);
            }
            d.decoration_duration = self.fade_duration.min(if overview { duration } else { 0.12 });
            d.apply_camera(f32::from(overview));
        }
        if overview {
            self.phase = Phase::Entering;
        } else {
            self.begin_exit(None, true);
        }
        false
    }

    pub(crate) fn retain_previews(&mut self, cache: &mut Option<PreviewCache>) {
        // Remove the cover before stopping producers or releasing cached frames.
        // Capture cleanup must not extend the visible close transition.
        for d in &self.displays {
            if let Some(clock) = &d.clock {
                clock.set_paused(true);
            }
            if let Err(error) = d._window.order_out() {
                tracing::warn!(?error, "Failed to hide overview host");
            }
        }
        let cache = cache.get_or_insert_with(Default::default);
        cache.captures.clear();
        for d in &mut self.displays {
            if let Some(mut m) = d.captures.take() {
                tracing::debug!(display = %d.info.display_uuid, stats = ?m.stats(), "Spatial overview closed");
                let camera = if matches!(self.phase, Phase::Overview) {
                    d.motion.as_ref().map_or(d.camera, |m| m.to)
                } else {
                    d.home
                };
                m.park(d.warm_preview_sizes(camera));
                let state = ViewState {
                    camera,
                    anchor: d.home_anchor,
                    workspace: d
                        .workspaces
                        .iter()
                        .find(|ws| ws.is_active)
                        .map(|ws| ws.workspace_id),
                    selection: d.selection,
                    homes: d.regions.iter().map(|r| (r.id, r.origin.y)).collect(),
                    capture_dirty: d.capture_dirty.clone(),
                };
                cache.captures.push((d.info.clone(), d.bounds, d.scale, m, state));
            }
        }
    }

    pub(crate) fn refresh(
        &mut self,
        topology: &[RuntimeDisplayData],
        catalog: &[RuntimeWorkspaceData],
        moved: Option<WindowId>,
        backgrounds: &mut DesktopBackgrounds,
    ) {
        let matches_display = |d: &DisplayOverview| {
            topology.iter().any(|s| {
                s.is_visible_space
                    && s.info.id == d.info.id
                    && s.info.space == d.info.space
                    && s.info.frame == d.info.frame
                    && s.info.backing_scale == d.scale
            })
        };
        let mut same_displays = self.displays.iter().all(matches_display);
        let active_uuid = self.displays.get(self.active).map(|d| &d.info.display_uuid);
        // Workspace activation changes the live model behind us. Keep the visible
        // scene stable until the handoff; topology changes must still tear down hosts.
        if matches!(self.phase, Phase::Exiting { .. }) && same_displays {
            return;
        }
        let contexts = topology
            .iter()
            .filter(|s| {
                s.is_visible_space
                    && s.info.space.is_some()
                    && (!self.shared || Some(&s.info.display_uuid) == active_uuid)
            })
            .count();
        if moved.is_none()
            && contexts == self.displays.len()
            && same_displays
            && self.displays.iter().all(|d| {
                let mut incoming = catalog.iter().filter(|w| {
                    (self.shared || Some(w.space) == d.info.space)
                        && (self.show_empty || !w.windows.is_empty())
                });
                d.workspaces.iter().all(|a| {
                    incoming
                        .next()
                        .is_some_and(|b| same_workspace_scene(a, b, self.shared, d.info.space))
                }) && incoming.next().is_none()
            })
        {
            return;
        }
        let active_uuid = active_uuid.cloned();
        let shared = self.shared;
        let show_empty = self.show_empty;
        let workspaces_for = |space| {
            let mut workspaces =
                catalog.iter().filter(|w| shared || Some(w.space) == space).cloned().collect();
            filter_workspaces(&mut workspaces, space, shared, show_empty);
            workspaces
        };
        let _tx = LayerTransaction::disabled().flush_on_commit();
        let completed =
            if self.pending_drop.as_ref().is_some_and(|(drag, _)| Some(drag.window) == moved) {
                self.pending_drop.take().map(|(drag, frame)| {
                    let id = drag.window;
                    self.clear_drag(drag);
                    (id, frame)
                })
            } else {
                None
            };
        if let Some(d) = self.displays.get_mut(self.active) {
            d.selection = self.selection;
        }
        if !same_displays {
            self.pressed = None;
            if let Some(drag) = self.drag.take() {
                self.end_drag(drag);
            }
            if let Some((drag, _)) = self.pending_drop.take() {
                self.end_drag(drag);
            }
            self.displays.retain(matches_display);
        }
        for native in topology {
            if (self.shared && Some(&native.info.display_uuid) != active_uuid.as_ref())
                || native.info.space.is_none()
                || !native.is_visible_space
                || self.displays.iter().any(|d| d.info.id == native.info.id)
            {
                continue;
            }
            let workspaces = workspaces_for(native.info.space);
            if workspaces.is_empty() {
                continue;
            }
            if let Some(mut d) = DisplayOverview::new(
                native.info.clone(),
                workspaces,
                MainThreadMarker::new().unwrap(),
                backgrounds.image(native.info.id.as_u32()),
            ) {
                if let Some(wake) = &self.wake {
                    start_display(&mut d, self.previews, wake, None);
                }
                d.camera = d.home;
                d.background.layer().setOpacity(1.);
                d.apply_camera(1.);
                self.displays.push(d);
                same_displays = false;
            }
        }
        let pixels = CAPTURE_PIXELS / self.displays.len().max(1);
        for d in &mut self.displays {
            d.capture_pixels = pixels;
            d.workspaces = workspaces_for(d.info.space);
            let empty = d.windows.is_empty();
            if let Some(workspace) = moved
                .and_then(|id| d.workspaces.iter().find(|ws| ws.windows.iter().any(|w| w.id == id)))
            {
                if let Some(region) = d.regions.iter_mut().find(|r| r.id == workspace.workspace_id)
                {
                    region.origin.x = workspace_offset(workspace, &d.info);
                }
                let home = d.window_origin(workspace);
                for window in &workspace.windows {
                    if let Some(w) = d.windows.iter_mut().find(|w| w.data.id == window.id) {
                        let native = window.layout_frame.unwrap_or(window.info.frame);
                        w.world.origin =
                            CGPoint::new(native.origin.x + home.x, native.origin.y + home.y);
                    }
                }
            }
            d.reconcile();
            if let Some(w) = d.windows.iter().find(|w| Some(w.data.id) == d.selection.window) {
                d.selection.workspace = w.workspace_index;
            } else if !d.workspaces.iter().any(|ws| ws.index == d.selection.workspace) {
                if let Some(ws) =
                    d.workspaces.iter().find(|ws| ws.is_active).or(d.workspaces.first())
                {
                    d.selection = Selection {
                        workspace: ws.index,
                        window: ws.focused_window,
                    };
                }
            } else if !d.windows.iter().any(|w| Some(w.data.id) == d.selection.window) {
                d.selection.window = d
                    .workspaces
                    .iter()
                    .find(|ws| ws.index == d.selection.workspace)
                    .and_then(|ws| ws.focused_window);
            }
            d.update_stacking(d.selection.window);
            let scrubbing = matches!(self.phase, Phase::Scrubbing(_));
            // Keep an interrupted exit's destination across workspace-only refreshes.
            if !scrubbing || !same_displays {
                d.desktop = d.desktop_camera();
            }
            if scrubbing {
                d.invalidate_scene();
                continue;
            }
            if empty && !d.windows.is_empty() {
                d.home = d.default_camera();
                d.animate(d.home, self.duration);
            }
            d.apply_camera(f32::from(self.phase.presented()));
            d.update_sources_at(d.selection.window, true, d.camera);
        }
        if self.drag.as_ref().is_some_and(|drag| {
            !self.displays[drag.display].windows.iter().any(|w| w.data.id == drag.window)
                || self.displays.iter().any(|d| d.workspaces.is_empty())
        }) && let Some(drag) = self.drag.take()
        {
            self.end_drag(drag);
        }
        if let Some((id, Some(frame))) = completed {
            for d in &mut self.displays {
                if let Some(window) = d.windows.iter_mut().find(|window| {
                    window.data.id == id
                        && window.data.id.pid == frame.process_id()
                        && window
                            .data
                            .info
                            .sys_id
                            .is_some_and(|sys_id| sys_id.as_u32() == frame.window_id())
                }) {
                    window.set_frame(&frame);
                    window.shadow.setOpacity(1.);
                }
            }
        }
        self.displays.retain(|d| !d.workspaces.is_empty());
        self.active = self
            .displays
            .iter()
            .position(|d| Some(&d.info.display_uuid) == active_uuid.as_ref())
            .unwrap_or(0);
        let Some(d) = self.displays.get(self.active) else {
            return;
        };
        self.selection = d.selection;
        self.change_selection(self.selection);
        self.activate_display(self.active);
        if let Phase::Scrubbing(scrub) = &self.phase {
            scrub.apply(&mut self.displays);
        }
        if !self
            .displays
            .iter()
            .flat_map(|d| &d.windows)
            .any(|w| Some(w.data.id) == self.selection.window)
        {
            self.selection.window = None;
        }
    }

    pub(crate) fn needs_handoff(&self) -> bool {
        !matches!(self.phase, Phase::Waiting(..))
            && self.displays.get(self.active).is_some_and(|d| {
                d.captures.is_some()
                    && d.windows.iter().any(|w| {
                        w.preview.has_frame()
                            && intersects(
                                d.camera.frame(w.world),
                                CGRect::new(CGPoint::ZERO, d.bounds.size),
                            )
                    })
            })
    }

    fn activate(&mut self, dismiss: bool) -> Option<OverviewAction> {
        let d = &mut self.displays[self.active];
        let chosen = if dismiss {
            d.windows.iter().find(|w| {
                w.data.is_focused
                    && d.workspaces.iter().any(|ws| ws.workspace_id == w.workspace && ws.is_active)
            })
        } else {
            self.selection.window.and_then(|id| d.windows.iter().find(|w| w.data.id == id))
        };
        let workspace = d.workspaces.iter().find(|ws| {
            if dismiss {
                ws.is_active
            } else {
                ws.index == self.selection.workspace
            }
        });
        let remote =
            workspace.is_some_and(|ws| ws.display_uuid.as_deref() != Some(&d.info.display_uuid));
        let target = if dismiss || remote {
            d.desktop_camera()
        } else {
            Camera {
                zoom: 1.,
                position: chosen
                    .and_then(|w| {
                        w.data.layout_frame.map(|frame| w.desktop_position(frame, d.bounds))
                    })
                    .unwrap_or_else(|| {
                        workspace.map_or(CGPoint::ZERO, |ws| d.workspace_origin(ws.index))
                    }),
            }
        };
        let action = if !dismiss {
            chosen
                .map(|w| OverviewAction::Activate {
                    display: d.info.display_uuid.clone(),
                    workspace: w.workspace,
                    selection: Selection {
                        workspace: w.workspace_index,
                        window: Some(w.data.id),
                    },
                })
                .or_else(|| {
                    workspace.map(|ws| OverviewAction::Activate {
                        display: d.info.display_uuid.clone(),
                        workspace: ws.workspace_id,
                        selection: Selection {
                            workspace: ws.index,
                            window: None,
                        },
                    })
                })
        } else {
            None
        };
        if self.phase.presented() {
            d.home = d.motion.as_ref().map_or(d.camera, |m| m.to);
        }
        if !self.needs_handoff() {
            return action.or(Some(OverviewAction::Dismiss));
        }
        let dismiss = dismiss || action.is_none();
        self.begin_exit(self.selection.window.filter(|_| !dismiss), dismiss);
        let now = Instant::now();
        for d in &mut self.displays {
            d.sample(now);
            d.motion = None;
        }
        // Existing layout geometry gives immediate feedback. The reactor still
        // owns the destination and native reveal; its reply retargets from the
        // actual presentation transform rather than restarting at overview.
        self.animate_exit_for(target, EXIT_MOTION);
        tracing::debug!(dismiss, "Overview close submitted");
        action
    }

    /// A dismissal needs no destination or focus from the reactor, so it starts `ready`.
    fn begin_exit(&mut self, window: Option<WindowId>, ready: bool) {
        self.reveal = None;
        self.pressed = None;
        for (index, d) in self.displays.iter_mut().enumerate() {
            // Dismiss restores desktop focus; activation preserves the chosen preview.
            d.update_stacking(window.filter(|_| index == self.active));
            d.focus_ring.setHidden(true);
        }
        self.phase = Phase::Exiting {
            window,
            start: Instant::now(),
            target_ready: ready,
            focus_ready: ready,
        };
    }

    pub(crate) fn activation_stamp(&self) -> Option<Instant> {
        if let Phase::Exiting { start, .. } = self.phase {
            Some(start)
        } else {
            None
        }
    }

    pub(crate) fn activation_target(&mut self, prepared: OverviewTarget) {
        if !matches!(self.phase, Phase::Exiting { window, start, target_ready: false, .. }
            if window == prepared.window && start == prepared.stamp)
        {
            return;
        }
        let _tx = LayerTransaction::disabled().flush_on_commit();
        let d = &self.displays[self.active];
        // Resolve one authoritative destination before submitting the close.
        // Scrolling translates the strip; its selected window anchors the camera.
        let target =
            d.windows
                .iter()
                .find(|w| Some(w.data.id) == prepared.window)
                .filter(|w| {
                    d.workspaces.iter().any(|ws| {
                        ws.workspace_id == w.workspace
                            && ws.display_uuid.as_deref() == Some(&d.info.display_uuid)
                    })
                })
                .and_then(|w| {
                    prepared.frames.iter().find(|(id, _)| *id == w.data.id).map(|(_, frame)| {
                        Camera {
                            zoom: 1.,
                            position: w.desktop_position(*frame, d.bounds),
                        }
                    })
                })
                .unwrap_or_else(|| d.desktop_camera());
        if let Phase::Exiting { target_ready, window, .. } = &mut self.phase {
            *target_ready = true;
            if prepared.window.is_some_and(|id| !prepared.frames.iter().any(|(w, _)| *w == id)) {
                *window = None;
            }
        }
        let now = Instant::now();
        let elapsed = prepared.stamp.elapsed().as_secs_f64();
        let remaining = (EXIT_MOTION - elapsed).max(0.12);
        tracing::debug!(
            geometry_wait_ms = elapsed * 1000.,
            remaining_ms = remaining * 1000.,
            "Overview close geometry prepared"
        );
        self.animate_exit_for(target, remaining);
        let d = &mut self.displays[self.active];
        let local_workspace = d
            .workspaces
            .iter()
            .find(|ws| ws.workspace_id == prepared.workspace)
            .is_some_and(|ws| ws.display_uuid.as_deref() == Some(&d.info.display_uuid));
        let geometry: Vec<_> = prepared
            .frames
            .iter()
            .filter(|_| local_workspace)
            .filter_map(|&(id, frame)| {
                let w = d.windows.iter().find(|w| w.data.id == id)?;
                let local = CGPoint::new(
                    frame.origin.x - d.bounds.origin.x,
                    frame.origin.y - d.bounds.origin.y,
                );
                let to = CGRect::new(target.unproject(local), frame.size);
                Some((id, w.world, to))
            })
            .collect();
        for &(id, from, to) in &geometry {
            if from == to {
                continue;
            }
            let Some(w) = d.windows.iter_mut().find(|w| w.data.id == id) else {
                continue;
            };
            let transform = exit_transform(from, to);
            let values = unsafe {
                [
                    NSValue::valueWithCATransform3D(w.shadow.transform()),
                    NSValue::valueWithCATransform3D(transform),
                ]
            };
            let animation =
                CABasicAnimation::animationWithKeyPath(Some(&NSString::from_str("transform")));
            unsafe {
                animation.setFromValue(Some(&values[0]));
                animation.setToValue(Some(&values[1]));
            }
            animation.setDuration(remaining);
            animation.setTimingFunction(Some(
                &objc2_quartz_core::CAMediaTimingFunction::functionWithControlPoints(
                    0.333333, 0., 0.666667, 1.,
                ),
            ));
            // Keep persistent scene coordinates intact; only the exit layer
            // moves. Caching the reconciled frame would shift the next opening.
            w.shadow.setTransform(transform);
            w.shadow.addAnimation_forKey(&animation, Some(&NSString::from_str("exit")));
        }
        let outgoing = d
            .windows
            .iter()
            .filter(|w| {
                w.workspace != prepared.workspace
                    && d.workspaces.iter().any(|ws| {
                        ws.workspace_id == w.workspace
                            && ws.is_active
                            && ws.display_uuid.as_deref() == Some(&d.info.display_uuid)
                    })
            })
            .map(|w| w.data.id)
            .collect();
        self.exit = Some(ExitScene {
            target: prepared,
            outgoing,
            start: now,
            duration: remaining,
        });
    }

    fn animate_exit_for(&mut self, target: Camera, duration: f64) {
        for (i, d) in self.displays.iter_mut().enumerate() {
            let destination = if i == self.active {
                target
            } else {
                d.desktop_camera()
            };
            // An unchanged authoritative destination should not stop and restart
            // an already running close (especially on uninvolved displays).
            if !d.motion.as_ref().is_some_and(|motion| motion.to == destination) {
                d.animate(destination, duration);
                let motion = d.motion.as_mut().unwrap();
                if !matches!(motion.curve, MotionCurve::Retarget(_)) {
                    motion.curve = MotionCurve::Smooth;
                }
            }
            d.policy_dirty = true;
            d.decoration_duration = self.fade_duration.min(0.12);
            d.apply_camera(0.);
            d.focus_ring.setHidden(true);
        }
    }

    fn interrupt(&mut self) {
        if matches!(self.phase, Phase::Overview) && self.displays.iter().all(|d| d.motion.is_none())
        {
            return;
        }
        if matches!(self.phase, Phase::Exiting { .. }) {
            if let Some(wake) = &self.wake {
                wake.send(crate::actor::mission_control::Event::RefreshCurrentWorkspace);
            }
            for d in &mut self.displays {
                d.update_stacking(d.selection.window);
            }
        }
        let now = Instant::now();
        self.exit = None;
        let revealing = self.reveal.take().is_some();
        for d in &mut self.displays {
            if revealing {
                decoration_fade(&d.root, false, 1., REVEAL_MOTION);
            }
            d.sample(now);
            d.motion = None;
            d.applied = None;
            decoration_fade(d.background.layer(), false, 1., 0.);
            for w in &mut d.windows {
                if let Some(presentation) = unsafe { w.shadow.presentationLayer() } {
                    w.world = presentation.frame();
                }
                w.shadow.removeAnimationForKey(&NSString::from_str("exit"));
                w.apply_geometry();
            }
            d.apply_camera(1.);
        }
        self.phase = Phase::Overview;
    }

    fn select_workspace(&mut self, index: usize) {
        let d = &mut self.displays[self.active];
        let ws = &d.workspaces[index];
        let selection = Selection {
            workspace: ws.index,
            window: ws.focused_window,
        };
        let mut target = d.camera;
        let center_x = if ws.layout_mode == "scrolling" {
            ws.focused_window
                .and_then(|id| d.windows.iter().find(|w| w.data.id == id))
                .map_or(d.info.frame.size.width / 2., |w| w.world.mid().x)
        } else {
            d.info.frame.size.width / 2.
        };
        target.position.x = center_x - d.bounds.size.width / (2. * target.zoom);
        target.position.y = d.workspace_origin(ws.index).y + d.workspace_height / 2.
            - d.bounds.size.height / (2. * target.zoom);
        d.sample(Instant::now());
        d.animate(target, self.duration);
        d.policy_dirty = true;
        self.change_selection(selection);
    }

    fn select(&mut self, index: usize) {
        let d = &mut self.displays[self.active];
        let w = &d.windows[index];
        let selection = Selection {
            workspace: w.workspace_index,
            window: Some(w.data.id),
        };
        let viewport = CGRect::new(CGPoint::ZERO, d.bounds.size);
        if !contains(viewport, d.camera.project(w.world.mid())) {
            let mut target = d.camera;
            target.position = CGPoint::new(
                w.world.mid().x - d.bounds.size.width / (2. * target.zoom),
                w.world.mid().y - d.bounds.size.height / (2. * target.zoom),
            );
            d.sample(Instant::now());
            d.animate(target, self.duration);
        }
        d.policy_dirty = true;
        self.change_selection(selection);
    }

    // Zoom is one overview operation; workspace scrolling and ownership remain per display.
    fn zoom_view(&mut self, target: Camera, duration: Option<f64>) {
        let active = self.active;
        self.move_cameras(duration, |i, d| {
            if i == active {
                return target;
            }
            let mut camera = d.camera;
            camera.zoom_at(
                target.zoom / camera.zoom,
                CGPoint::new(d.bounds.size.width / 2., d.bounds.size.height / 2.),
            );
            camera
        });
    }

    fn move_cameras(
        &mut self,
        duration: Option<f64>,
        target: impl Fn(usize, &DisplayOverview) -> Camera,
    ) {
        let now = Instant::now();
        for (i, d) in self.displays.iter_mut().enumerate() {
            let camera = target(i, d);
            if let Some(duration) = duration {
                d.animate(camera, duration);
                d.motion.as_mut().unwrap().start = now;
            } else {
                d.camera = camera;
            }
            d.policy_dirty = true;
            d.request_camera_frame();
        }
    }

    fn camera_command(&mut self, input: &Input, center_on_selection: bool) {
        if self.pending_drop.is_some() {
            return;
        }
        let d = &self.displays[self.active];
        match input {
            Input::ZoomStep(step) => {
                let pivot = self
                    .selection
                    .window
                    .filter(|_| center_on_selection)
                    .and_then(|id| d.windows.iter().find(|w| w.data.id == id))
                    .map(|w| d.camera.project(w.world.mid()))
                    .unwrap_or(CGPoint::new(d.bounds.size.width / 2., d.bounds.size.height / 2.));
                let mut target = d.camera;
                target.zoom_at(
                    if *step == 0 {
                        1. / target.zoom
                    } else {
                        1.2_f64.powi(*step as i32)
                    },
                    pivot,
                );
                self.zoom_view(target, Some(0.18));
            }
            Input::FitWorkspace => {
                let ws = d
                    .workspaces
                    .iter()
                    .find(|ws| ws.index == d.selection.workspace)
                    .unwrap_or(&d.workspaces[0]);
                self.zoom_view(d.fit(Some(ws)), Some(self.duration));
            }
            Input::FitAllWorkspaces => {
                self.move_cameras(Some(self.duration), |_, d| d.fit(None));
            }
            _ => unreachable!(),
        }
    }

    fn activate_at(&mut self, point: CGPoint) -> Option<usize> {
        let i = self.displays.iter().position(|d| contains(d.bounds, point))?;
        self.activate_display(i);
        Some(i)
    }

    fn activate_display(&mut self, index: usize) {
        if self.active != index {
            self.displays[self.active].selection = self.selection;
            self.active = index;
            self.selection = self.displays[index].selection;
        }
        for (i, d) in self.displays.iter_mut().enumerate() {
            d.active = i == self.active;
            let hide_toolbar = self.hide_toolbar || !d.active;
            d.controls.setHidden(hide_toolbar);
            d.update_focus_ring(d.applied.map_or(0., |(_, opacity)| opacity));
            if hide_toolbar {
                d.help.setHidden(true);
                d.help_index = None;
            }
        }
    }

    fn change_selection(&mut self, selection: Selection) {
        let previous = self.selection.window;
        self.selection = selection;
        self.displays[self.active].selection = selection;
        let selected = selection.window;
        for d in &mut self.displays {
            d.policy_dirty |= previous != selected;
            d.update_stacking(d.selection.window);
            d.update_focus_ring(d.applied.map_or(0., |(_, opacity)| opacity));
        }
    }

    pub(crate) fn input(&mut self, input: Input) -> Option<OverviewAction> {
        if self.displays.is_empty() {
            return Some(OverviewAction::Dismiss);
        }
        if matches!(
            input,
            Input::ZoomStep(_) | Input::FitWorkspace | Input::FitAllWorkspaces
        ) && (matches!(self.phase, Phase::Exiting { .. })
            || self.pending_drop.is_some()
            || self.drag.is_some()
            || self.pressed.is_some())
        {
            return None;
        }
        if matches!(self.phase, Phase::Waiting(_, Some(_)) | Phase::Scrubbing(_))
            && !matches!(input, Input::Move(_) | Input::Dismiss | Input::Activate)
        {
            return None;
        }
        // Releases and repeated activation keys belong to the closing gesture;
        // they must not interrupt the exit or restart its handoff deadline.
        if matches!(self.phase, Phase::Exiting { .. })
            && matches!(
                input,
                Input::Move(_)
                    | Input::PointerDown(_)
                    | Input::PointerDrag(_)
                    | Input::PointerUp(_)
                    | Input::Click(_)
                    | Input::Activate
                    | Input::Dismiss
                    | Input::EndPan(_)
            )
        {
            return None;
        }
        for d in &mut self.displays {
            d.sample(Instant::now());
        }
        let transaction = LayerTransaction::disabled();
        let _tx = if matches!(
            input,
            Input::Pan(_)
                | Input::BeginPan(_)
                | Input::EndPan(_)
                | Input::Scroll { .. }
                | Input::Zoom { .. }
                | Input::Magnify { .. }
                | Input::PointerDrag(_)
        ) {
            transaction
        } else {
            transaction.flush_on_commit()
        };
        if matches!(input, Input::Dismiss) {
            if let Some(drag) = self.drag.take() {
                self.end_drag(drag);
                return None;
            }
            return self.activate(true);
        }
        if matches!(
            input,
            Input::Zoom { .. } | Input::Magnify { .. } | Input::Scroll { .. }
        ) {
            self.pressed = None;
            if let Some(drag) = self.drag.take() {
                self.end_drag(drag);
            }
        }
        if matches!(input, Input::Activate) {
            return self.activate(false);
        }
        if !matches!(input, Input::Move(_)) {
            self.interrupt();
        }
        match input {
            Input::Scroll { point, delta } | Input::Zoom { point, delta } => {
                self.activate_at(point);
                let d = &mut self.displays[self.active];
                if matches!(input, Input::Zoom { .. }) {
                    let mut target = d.camera;
                    target.zoom_at((delta.y * 0.008).exp(), d.local(point));
                    self.zoom_view(target, None);
                } else {
                    d.camera.position.x -= delta.x / d.camera.zoom;
                    d.camera.position.y -= delta.y / d.camera.zoom;
                    d.policy_dirty = true;
                }
            }
            Input::ZoomStep(_) | Input::FitWorkspace | Input::FitAllWorkspaces => {
                self.camera_command(&input, true);
            }
            Input::Magnify { point, factor } => {
                self.activate_at(point);
                let d = &mut self.displays[self.active];
                let mut target = d.camera;
                target.zoom_at(factor, d.local(point));
                self.zoom_view(target, None);
            }
            Input::Move(point) => {
                if self.drag.is_none() {
                    self.activate_at(point);
                }
                for d in &mut self.displays {
                    let index = d.toolbar_item_at(d.local(point));
                    if index != d.help_index {
                        if let Some(i) = index {
                            set_text(
                                &d.help,
                                [
                                    "Zoom out",
                                    "Actual size",
                                    "Zoom in",
                                    "Fit current workspace",
                                    "Fit all workspaces",
                                    "Open selected window · Return · ←→ select",
                                    "Return to desktop · Escape",
                                ][i],
                            );
                        }
                        d.help.setHidden(index.is_none());
                        d.help_index = index;
                    }
                }
                if self.drag.is_none() && self.pressed.is_none() {
                    let d = &self.displays[self.active];
                    let local = d.local(point);
                    if contains(d.bounds, point)
                        && d.toolbar_item_at(local).is_none()
                        && d.workspace_label_at(local).is_none()
                        && let Some(w) = d.hit(point).map(|i| &d.windows[i])
                        && Some(w.data.id) != self.selection.window
                    {
                        self.change_selection(Selection {
                            workspace: w.workspace_index,
                            window: Some(w.data.id),
                        });
                    }
                }
            }
            Input::PointerDown(point) => {
                if self.pending_drop.is_some() {
                    return None;
                }
                self.pressed = None;
                if let Some(i) = self.activate_at(point) {
                    let d = &self.displays[i];
                    if d.toolbar_item_at(d.local(point)).is_some()
                        || d.workspace_label_at(d.local(point)).is_some()
                    {
                        return None;
                    }
                    if let Some(j) = d.hit(point) {
                        let w = &d.windows[j];
                        self.drag = Some(Drag {
                            window: w.data.id,
                            display: i,
                            start: point,
                            anchor: d.camera.unproject(d.local(point)),
                            original: w.world,
                            moved: false,
                            pending: false,
                            destination: i,
                            canvas: None,
                            badge: window_badge(
                                w.data.app_name.as_deref().unwrap_or("Window"),
                                w.icon_image.as_deref(),
                                d.scale,
                            )
                            .0,
                            overlay: {
                                let l = layer(CGRect::new(CGPoint::ZERO, d.bounds.size), d.scale);
                                l.setZPosition(4.);
                                l
                            },
                            point,
                            last_tick: Instant::now(),
                            indicator: {
                                let l = layer(CGRect::ZERO, d.scale);
                                l.setZPosition(3.);
                                l.setBorderWidth(1.5);
                                l.setBorderColor(Some(&color(1., 1., 1., 0.55)));
                                l.setBackgroundColor(Some(&color(1., 1., 1., 0.05)));
                                l.setHidden(true);
                                l
                            },
                        });
                        self.change_selection(Selection {
                            workspace: w.workspace_index,
                            window: Some(w.data.id),
                        });
                    } else {
                        self.pressed = Some((point, d.camera));
                        NSCursor::closedHandCursor().set();
                    }
                }
            }
            Input::BeginPan(point) => {
                if let Some(drag) = self.drag.take() {
                    self.end_drag(drag);
                }
                self.activate_at(point);
                self.pressed = Some((point, self.displays[self.active].camera));
                NSCursor::closedHandCursor().set();
            }
            Input::EndPan(point) => {
                NSCursor::arrowCursor().set();
                self.pan_to(point);
                self.pressed = None;
            }
            Input::Pan(point) | Input::PointerDrag(point) => {
                if let Some(drag) = &mut self.drag {
                    drag.point = point;
                    drag.pending = true;
                    let display = self.displays.iter_mut().find(|d| contains(d.bounds, point));
                    if let Some(display) = display {
                        display.request_camera_frame();
                    }
                } else {
                    self.pan_to(point);
                }
            }
            Input::PointerUp(point) | Input::Click(point) => {
                if self.drag.as_ref().is_some_and(|drag| drag.pending) {
                    self.move_drag(point);
                }
                NSCursor::arrowCursor().set();
                if self.pressed.is_some() {
                    self.pan_to(point);
                    self.pressed = None;
                } else if let Some(drag) = self.drag.take().filter(|d| d.moved) {
                    self.drop = self.drop_target(&drag, point).map(|(intent, _)| intent);
                    if self.drop.is_some() {
                        let frame = self.displays[drag.display]
                            .windows
                            .iter()
                            .find(|w| w.data.id == drag.window)
                            .and_then(|w| {
                                self.displays[drag.display]
                                    .captures
                                    .as_ref()?
                                    .captured_frame(w.data.info.sys_id?.as_u32())
                            });
                        drag.indicator.removeFromSuperlayer();
                        self.pending_drop = Some((drag, frame));
                    } else {
                        self.end_drag(drag);
                    }
                } else {
                    let d = &mut self.displays[self.active];
                    let p = d.local(point);
                    if let Some(item) = d.toolbar_item_at(p) {
                        let action = match item {
                            0 => Input::ZoomStep(-1),
                            1 => Input::ZoomStep(0),
                            2 => Input::ZoomStep(1),
                            3 => Input::FitWorkspace,
                            4 => Input::FitAllWorkspaces,
                            5 => return self.activate(false),
                            _ => return self.activate(true),
                        };
                        self.camera_command(&action, false);
                    } else if let Some(index) = d
                        .workspace_label_at(p)
                        .and_then(|id| d.workspaces.iter().position(|w| w.workspace_id == id))
                    {
                        self.select_workspace(index);
                    } else if let Some(i) = d.hit(point) {
                        self.select(i);
                        return self.activate(false);
                    }
                }
            }
            Input::SwitchWorkspace(ref selector) | Input::MoveToWorkspace(ref selector, _) => {
                use crate::common::config::WorkspaceSelector;
                let d = &self.displays[self.active];
                let current =
                    d.workspaces.iter().position(|ws| ws.index == self.selection.workspace)?;
                let destination = match selector {
                    WorkspaceSelector::Index(index) => {
                        d.workspaces.iter().position(|ws| ws.index == *index)
                    }
                    WorkspaceSelector::Name(name) if name == "next" => {
                        (current + 1 < d.workspaces.len()).then_some(current + 1)
                    }
                    WorkspaceSelector::Name(name) if name == "prev" => current.checked_sub(1),
                    WorkspaceSelector::Name(name) => {
                        d.workspaces.iter().position(|ws| ws.name == *name)
                    }
                }?;
                if matches!(input, Input::MoveToWorkspace(..)) {
                    self.drop = Some(OverviewDrop {
                        window: self.selection.window?,
                        workspace: d.workspaces[destination].workspace_id,
                        target: None,
                        frame: d
                            .windows
                            .iter()
                            .find(|w| Some(w.data.id) == self.selection.window)
                            .filter(|w| w.data.is_floating)
                            .map(|w| w.data.layout_frame.unwrap_or(w.data.info.frame)),
                    });
                    if matches!(input, Input::MoveToWorkspace(_, true)) {
                        self.select_workspace(destination);
                    }
                } else {
                    self.select_workspace(destination);
                }
            }
            Input::MoveNode(direction) | Input::ConsumeOrExpel(direction) => {
                use crate::layout_engine::WindowDropAction;
                let d = &self.displays[self.active];
                let source = d.windows.iter().find(|w| Some(w.data.id) == self.selection.window)?;
                let workspace =
                    d.workspaces.iter().find(|ws| ws.index == source.workspace_index)?;
                self.drop = Some(OverviewDrop {
                    window: source.data.id,
                    workspace: workspace.workspace_id,
                    target: Some((source.data.id, match input {
                        Input::ConsumeOrExpel(_) => WindowDropAction::ConsumeOrExpel(direction),
                        _ => WindowDropAction::Move(direction),
                    })),
                    frame: None,
                });
            }
            Input::Up | Input::Down | Input::WorkspaceSteps(_) => {
                let d = &mut self.displays[self.active];
                let current = d
                    .workspaces
                    .iter()
                    .position(|ws| ws.index == self.selection.workspace)
                    .unwrap_or(0);
                let steps = match input {
                    Input::Up => -1,
                    Input::Down => 1,
                    Input::WorkspaceSteps(steps) => steps,
                    _ => unreachable!(),
                };
                let next = (current as i64)
                    .saturating_add(steps)
                    .clamp(0, d.workspaces.len() as i64 - 1) as usize;
                self.select_workspace(next);
            }
            Input::Left | Input::Right | Input::Cycle(_) | Input::WindowSteps(_) => {
                let d = &self.displays[self.active];
                let ws = d.workspaces.iter().find(|ws| ws.index == self.selection.workspace)?;
                let windows: Vec<_> = ws
                    .windows
                    .iter()
                    .filter_map(|window| {
                        d.windows.iter().position(|scene| scene.data.id == window.id)
                    })
                    .collect();
                if windows.is_empty() {
                    return None;
                }
                let current = windows
                    .iter()
                    .position(|&index| Some(d.windows[index].data.id) == self.selection.window);
                let steps = match input {
                    Input::Right | Input::Cycle(true) => 1,
                    Input::WindowSteps(steps) => steps,
                    _ => -1,
                };
                let count = windows.len() as i64;
                let stop_at_edge = self.prevent_wrapping && !matches!(input, Input::Cycle(_));
                let next = if stop_at_edge {
                    let start = current.map_or(if steps < 0 { count } else { -1 }, |i| i as i64);
                    start.saturating_add(steps).clamp(0, count - 1)
                } else {
                    match current {
                        Some(index) => (index as i64 + steps % count).rem_euclid(count),
                        None => (steps - steps.signum()).rem_euclid(count),
                    }
                } as usize;
                if stop_at_edge && current == Some(next) {
                    return None;
                }
                self.select(windows[next]);
            }
            _ => {}
        }
        if matches!(input, Input::Scroll { .. } | Input::Pan(_))
            || (matches!(input, Input::PointerDrag(_)) && self.drag.is_none())
        {
            let d = &self.displays[self.active];
            let center = d
                .camera
                .unproject(CGPoint::new(d.bounds.size.width / 2., d.bounds.size.height / 2.));
            if let Some(ws) = d.workspaces.iter().min_by(|a, b| {
                let distance = |ws: &RuntimeWorkspaceData| {
                    (d.workspace_origin(ws.index).y + d.workspace_height / 2. - center.y).abs()
                };
                distance(a).total_cmp(&distance(b))
            }) && ws.index != self.selection.workspace
            {
                self.change_selection(Selection {
                    workspace: ws.index,
                    window: ws.focused_window,
                });
            }
        }
        if !matches!(input, Input::Move(_) | Input::PointerDown(_))
            && !(matches!(input, Input::PointerDrag(_)) && self.drag.is_some())
        {
            let d = &mut self.displays[self.active];
            d.request_camera_frame();
        }
        for d in &mut self.displays {
            if d.motion.as_ref().is_some_and(|motion| !motion.submitted) {
                d.apply_camera(d.applied.map_or(1., |(_, opacity)| opacity));
            }
        }
        None
    }

    fn pan_to(&mut self, point: CGPoint) {
        if let Some((start, camera)) = self.pressed {
            let d = &mut self.displays[self.active];
            d.camera = Camera {
                zoom: camera.zoom,
                position: CGPoint::new(
                    camera.position.x - (point.x - start.x) / camera.zoom,
                    camera.position.y - (point.y - start.y) / camera.zoom,
                ),
            };
            d.policy_dirty = true;
        }
    }

    fn move_drag(&mut self, point: CGPoint) {
        let Some(mut drag) = self.drag.take() else {
            return;
        };
        drag.pending = false;
        if !drag.moved && (point.x - drag.start.x).hypot(point.y - drag.start.y) < 4. {
            self.drag = Some(drag);
            return;
        }
        drag.point = point;
        let destination = self
            .displays
            .iter()
            .position(|d| contains(d.bounds, point))
            .unwrap_or(drag.destination);
        let d = &self.displays[destination];
        let zoom = d.camera.zoom;
        let frame = rect(
            point.x - d.bounds.origin.x - (drag.anchor.x - drag.original.origin.x) * zoom,
            point.y - d.bounds.origin.y - (drag.anchor.y - drag.original.origin.y) * zoom,
            drag.original.size.width * zoom,
            drag.original.size.height * zoom,
        );
        if !drag.moved || destination != drag.destination {
            NSCursor::closedHandCursor().set();
            drag.canvas = None;
            drag.overlay.setFrame(CGRect::new(CGPoint::ZERO, d.bounds.size));
            d.root.addSublayer(&drag.overlay);
            let canvas = cgs::screencapture::preview::PreviewLayer::new();
            canvas.layer().setMasksToBounds(true);
            canvas.layer().setCornerRadius(10. * zoom);
            canvas.layer().setBorderWidth(2.5);
            canvas.layer().setBorderColor(Some(&NSColor::controlAccentColor().CGColor()));
            canvas.layer().setFrame(frame);
            drag.overlay.addSublayer(canvas.layer());
            drag.canvas = Some(canvas);
            drag.overlay.addSublayer(&drag.badge);
            drag.update_preview(&self.displays[drag.display]);
            let source = &mut self.displays[drag.display];
            source.dragged = Some(drag.window);
            source.invalidate_scene();
            source.apply_camera(1.);
        } else if let Some(canvas) = &drag.canvas {
            canvas.layer().setFrame(frame);
        }
        if let Some((intent, marker)) = self.drop_target(&drag, point) {
            self.displays[destination].root.addSublayer(&drag.indicator);
            drag.indicator.setFrame(marker);
            drag.indicator.setHidden(false);
            if let Some(region) =
                self.displays[destination].regions.iter().find(|r| r.id == intent.workspace)
            {
                region.label.setOpacity(1.);
            }
        } else {
            drag.indicator.setHidden(true);
        }
        self.displays[destination].request_camera_frame();
        drag.moved = true;
        drag.destination = destination;
        drag.badge.setPosition(CGPoint::new(frame.origin.x, frame.origin.y - 30.));
        drag.badge.setHidden(false);
        self.drag = Some(drag);
    }

    fn clear_drag(&mut self, mut drag: Drag) -> Option<&mut DisplayOverview> {
        NSCursor::arrowCursor().set();
        drag.indicator.removeFromSuperlayer();
        drag.overlay.removeFromSuperlayer();
        drag.canvas = None;
        let d = self.displays.get_mut(drag.display)?;
        d.dragged = None;
        Some(d)
    }

    fn end_drag(&mut self, drag: Drag) {
        if let Some(d) = self.clear_drag(drag) {
            d.reconcile();
            d.apply_camera(1.);
        }
    }

    pub(crate) fn toggle(&mut self) {
        let _tx = LayerTransaction::disabled().flush_on_commit();
        if matches!(self.phase, Phase::Exiting { .. }) {
            self.interrupt();
            for d in &mut self.displays {
                d.animate(d.home, self.duration);
                d.motion.as_mut().unwrap().curve = MotionCurve::Enter;
                d.apply_camera(d.applied.map_or(1., |(_, opacity)| opacity));
            }
            self.phase = Phase::Entering;
        } else {
            self.activate(true);
        }
    }

    fn drop_target(&self, drag: &Drag, point: CGPoint) -> Option<(OverviewDrop, CGRect)> {
        let Some(destination) = self.displays.iter().position(|d| contains(d.bounds, point)) else {
            return None;
        };
        let d = &self.displays[destination];
        let world = d.camera.unproject(d.local(point));
        let ws = d
            .workspace_label_at(d.local(point))
            .and_then(|id| d.workspaces.iter().find(|w| w.workspace_id == id))
            .or_else(|| {
                d.workspaces.iter().min_by(|a, b| {
                    let distance = |ws: &RuntimeWorkspaceData| {
                        let p = d.workspace_origin(ws.index);
                        (world.y - p.y - d.workspace_height / 2.).abs()
                    };
                    distance(a).total_cmp(&distance(b))
                })
            });
        let Some(ws) = ws else {
            return None;
        };
        let source = &self.displays[drag.display];
        let Some(w) = source.windows.iter().find(|w| w.data.id == drag.window) else {
            return None;
        };
        let region = d.regions.iter().find(|r| r.id == ws.workspace_id)?;
        let target = crate::actor::drag::hit_test_projected(&region.drops, drag.window, world);
        let action = target.map(|t| (t.window, t.action));
        let marker = target.map_or(
            rect(
                d.camera.position.x,
                region.origin.y,
                d.bounds.size.width / d.camera.zoom,
                d.info.frame.size.height,
            ),
            |t| {
                let mut frame = t.frame;
                let line = 2. / d.camera.zoom;
                match t.action {
                    crate::layout_engine::WindowDropAction::Insert(
                        crate::layout_engine::Direction::Left,
                    ) => frame.size.width = line,
                    crate::layout_engine::WindowDropAction::Insert(
                        crate::layout_engine::Direction::Right,
                    ) => {
                        frame.origin.x += frame.size.width - line;
                        frame.size.width = line;
                    }
                    crate::layout_engine::WindowDropAction::Insert(
                        crate::layout_engine::Direction::Up,
                    ) => frame.size.height = line,
                    crate::layout_engine::WindowDropAction::Insert(
                        crate::layout_engine::Direction::Down,
                    ) => {
                        frame.origin.y += frame.size.height - line;
                        frame.size.height = line;
                    }
                    _ => {}
                }
                frame
            },
        );
        Some((
            OverviewDrop {
                window: drag.window,
                workspace: ws.workspace_id,
                target: if w.data.is_floating { None } else { action },
                frame: w.data.is_floating.then(|| {
                    rect(
                        world.x - d.window_origin(ws).x - (drag.anchor.x - drag.original.origin.x),
                        world.y - d.window_origin(ws).y - (drag.anchor.y - drag.original.origin.y),
                        drag.original.size.width,
                        drag.original.size.height,
                    )
                }),
            },
            d.camera.frame(marker),
        ))
    }

    pub(crate) fn pump_previews(&mut self) {
        if !self.displays.iter().any(|d| {
            d.capture_dirty.load(Ordering::Acquire)
                || d.clock.as_ref().is_some_and(|clock| clock.has_update())
                || d.motion.as_ref().is_some_and(|m| m.completed.load(Ordering::Acquire))
        }) {
            return;
        }
        let _tx = LayerTransaction::disabled();
        let now = Instant::now();
        let drag_frame =
            self.displays.iter().any(|d| d.clock.as_ref().is_some_and(|c| c.has_update()));
        let scrub_frame = drag_frame || matches!(self.phase, Phase::Waiting(..));
        if let Phase::Waiting(start, ref mut pending) = self.phase {
            // Reading retained frames does not pump captures or initialize streams.
            // Test readiness against this wake's content, not the previous tick.
            for d in &mut self.displays {
                if let Some(captures) = &mut d.captures {
                    // Cold captures must import their completed samples before
                    // readiness is evaluated. Warm sessions need no pump here.
                    if !d.windows.iter().any(|w| w.preview.has_frame()) {
                        if let Err(error) = captures.pump() {
                            tracing::warn!(?error, "Spatial capture startup failed");
                        }
                    }
                    for w in &mut d.windows {
                        if let Some(frame) =
                            w.data.info.sys_id.and_then(|id| captures.captured_frame(id.as_u32()))
                            && frame.process_id() == w.data.id.pid
                            && w.set_frame(&frame)
                        {
                            w.shadow.setOpacity(1.);
                        }
                    }
                }
            }
            let ready = self.displays.iter().all(|d| {
                let view = CGRect::new(CGPoint::ZERO, d.bounds.size);
                let mut shown = d.windows.iter().filter(|w| {
                    w.data.info.sys_id.is_some() && intersects(d.camera.frame(w.world), view)
                });
                // No window on screen: nothing to wait for.
                d.captures.is_none()
                    || shown.clone().next().is_none()
                    || shown.any(|w| w.preview.has_frame())
            });
            // Wallpaper capture must never delay the opening transition.
            if ready || now.duration_since(start) > Duration::from_secs(2) {
                tracing::debug!(
                    preview_wait_ms = start.elapsed().as_secs_f64() * 1000.,
                    ready,
                    "Overview opening submitted"
                );
                self.phase = pending.take().map_or(Phase::Entering, Phase::Scrubbing);
                if matches!(self.phase, Phase::Entering) {
                    for d in &mut self.displays {
                        d.decoration_duration = self.fade_duration;
                        d.animate(d.home, self.duration);
                        d.motion.as_mut().unwrap().curve = MotionCurve::Enter;
                        d.background.layer().setOpacity(1.);
                    }
                }
            }
        }
        let mut submitted = false;
        if scrub_frame && let Phase::Scrubbing(scrub) = &mut self.phase {
            scrub.advance(now);
            submitted = scrub.apply(&mut self.displays);
        }
        let decorations = match self.phase {
            Phase::Scrubbing(ref scrub) => scrub.decorations(),
            Phase::Waiting(..) | Phase::Exiting { target_ready: true, .. } => 0.,
            _ => 1.,
        };
        if drag_frame && let Some(point) = self.drag.as_ref().filter(|d| d.pending).map(|d| d.point)
        {
            self.move_drag(point);
        }
        if drag_frame
            && let Some(drag) = &mut self.drag
            && drag.moved
        {
            let d = &mut self.displays[drag.destination];
            let y = d.local(drag.point).y;
            let edge = 64.;
            let velocity = if !contains(d.bounds, drag.point) {
                0.
            } else if y < edge {
                -((edge - y) / edge).clamp(0., 1.)
            } else {
                ((y - d.bounds.size.height + edge) / edge).clamp(0., 1.)
            };
            let elapsed = now.duration_since(drag.last_tick).as_secs_f64().min(0.05);
            drag.last_tick = now;
            if velocity != 0. {
                d.camera.position.y += velocity * 700. * elapsed / d.camera.zoom;
                d.policy_dirty = true;
                d.apply_camera(decorations);
                if let Some(clock) = &d.clock {
                    clock.set_paused(false);
                }
                let point = drag.point;
                self.move_drag(point);
            }
        }
        let scrubbing = matches!(self.phase, Phase::Scrubbing(_));
        for d in &mut self.displays {
            let tick = d.clock.as_ref().and_then(|clock| clock.latest());
            let completed = d.motion.as_ref().is_some_and(|m| m.completed.load(Ordering::Acquire));
            if completed || tick.is_some() {
                d.sample(now);
            }
            if completed
                || d.motion.as_ref().is_some_and(|m| !m.submitted)
                || d.applied.is_none()
                || tick.is_some() && d.motion.is_none() && !scrubbing
            {
                submitted |= d.motion.as_ref().is_some_and(|motion| !motion.submitted);
                d.apply_camera(decorations);
                if matches!(self.phase, Phase::Exiting { .. }) {
                    d.focus_ring.setHidden(true);
                }
            }
            if let Some(clock) = &d.clock {
                clock.set_paused(
                    (d.motion.as_ref().is_some_and(|m| m.submitted)
                        || d.motion.is_none()
                            && self.phase.presented()
                            && d.camera_input.elapsed() > Duration::from_millis(100))
                        && self.pressed.is_none()
                        && !self.drag.as_ref().is_some_and(|drag| {
                            drag.moved && contains(d.bounds, drag.point) && {
                                let y = d.local(drag.point).y;
                                y < 64. || y > d.bounds.size.height - 64.
                            }
                        }),
                );
            }
        }
        // Commit motion before source policy changes or capture pumping can block.
        drop(if submitted {
            _tx.flush_on_commit()
        } else {
            _tx
        });
        let _tx = LayerTransaction::disabled();
        for d in &mut self.displays {
            // Existing IOSurfaces keep updating during motion. Stream resizing
            // and snapshot/live policy changes wait until the camera settles.
            if self.phase.presented() && d.motion.is_none() {
                d.update_sources_at(d.selection.window, false, d.camera);
            }
            if !matches!(self.phase, Phase::Exiting { .. })
                && d.capture_dirty.swap(false, Ordering::AcqRel)
                && let Some(m) = &mut d.captures
            {
                if let Err(e) = m.pump() {
                    tracing::warn!(?e, "Spatial capture update failed");
                }
                for w in &mut d.windows {
                    if let Some(frame) =
                        w.data.info.sys_id.and_then(|id| m.captured_frame(id.as_u32()))
                        && w.set_frame(&frame)
                    {
                        w.shadow.setOpacity(1.);
                    }
                }
            }
        }
        for drag in self.drag.iter_mut().chain(self.pending_drop.iter_mut().map(|(d, _)| d)) {
            drag.update_preview(&self.displays[drag.display]);
        }
        if matches!(self.phase, Phase::Entering) && self.displays.iter().all(|d| d.motion.is_none())
        {
            self.phase = Phase::Overview;
        }
    }

    pub(crate) fn handoff_ready(&mut self) -> bool {
        let Phase::Exiting { start, .. } = self.phase else {
            return false;
        };
        if let Some(reveal) = self.reveal {
            // Focus/placement can change during the short dissolve (for
            // example, a late AX acknowledgement). Abort before removing the
            // cover if the desktop no longer matches the verified destination.
            if !self.native_handoff_ready() {
                let _tx = LayerTransaction::disabled().flush_on_commit();
                for d in &self.displays {
                    d.root.removeAnimationForKey(&NSString::from_str("opacity"));
                    d.root.setOpacity(1.);
                }
                self.reveal = None;
            } else {
                return reveal.elapsed().as_secs_f64() >= REVEAL_MOTION;
            }
        }
        // Sample the elapsed-time fallback too: a lost CA completion callback
        // must not leave a submitted motion blocking handoff indefinitely.
        for d in &mut self.displays {
            d.sample(Instant::now());
        }
        if self.displays.iter().any(|d| d.motion.is_some()) {
            return false;
        }
        // Preparation precedes AX focus and frame acknowledgements. Reveal only
        // once native focus and placement agree; failed closes recover below.
        if self.native_handoff_ready() {
            // Geometry and key focus are now verified underneath the cover.
            // A very short render-server dissolve softens stale preview pixels
            // and native chrome differences without timing native placement.
            if let Some(exit) = &self.exit {
                tracing::debug!(
                    reveal_delay_ms =
                        (exit.start.elapsed().as_secs_f64() - exit.duration).max(0.) * 1000.,
                    "Overview native handoff ready"
                );
            }
            let _tx = LayerTransaction::disabled().flush_on_commit();
            for d in &self.displays {
                decoration_fade(&d.root, false, 0., REVEAL_MOTION);
                // Use the existing display clock only for this short verified
                // reveal tail. Automatic camera motion remains clock-paused.
                if let Some(clock) = &d.clock {
                    clock.set_paused(false);
                }
            }
            self.reveal = Some(Instant::now());
            return false;
        }
        // A failed/rejected geometry reply must not trap input forever, and a
        // timeout alone cannot justify revealing parked windows. Cancel the
        // close and refresh from the reactor so another selection can succeed.
        if start.elapsed().as_secs_f64() >= HANDOFF_RECOVERY {
            tracing::warn!("Overview handoff did not converge; restoring interactive overview");
            self.recover_handoff();
        }
        false
    }

    pub(crate) fn focus_outcome(&mut self, stamp: Instant, focused: bool) -> bool {
        if let Phase::Exiting { start, focus_ready, .. } = &mut self.phase
            && *start == stamp
        {
            if focused {
                *focus_ready = true;
                return true;
            } else {
                self.recover_handoff();
            }
        }
        false
    }

    fn recover_handoff(&mut self) {
        self.interrupt();
        let _tx = LayerTransaction::disabled().flush_on_commit();
        for d in &mut self.displays {
            d.animate(d.home, self.duration);
            d.apply_camera(1.);
        }
    }

    fn native_handoff_ready(&self) -> bool {
        let Phase::Exiting {
            window,
            target_ready,
            focus_ready,
            ..
        } = self.phase
        else {
            return false;
        };
        if !target_ready || !focus_ready || self.displays.iter().any(|d| d.motion.is_some()) {
            return false;
        }
        let d = &self.displays[self.active];
        let ids: Vec<_> = d
            .windows
            .iter()
            .filter(|w| {
                Some(w.data.id) == window
                    || self.exit.as_ref().is_some_and(|exit| {
                        exit.outgoing.contains(&w.data.id)
                            || exit.target.frames.iter().any(|(id, _)| *id == w.data.id)
                    })
            })
            .filter_map(|w| w.data.info.sys_id)
            .collect();
        let native: std::collections::HashMap<_, _> = if ids.is_empty() {
            Default::default()
        } else {
            crate::sys::window_server::get_windows(&ids)
                .into_iter()
                .map(|info| (info.id, info))
                .collect()
        };
        let mut ordered = std::collections::HashMap::new();
        let mut is_ordered = |id| {
            *ordered
                .entry(id)
                .or_insert_with(|| crate::sys::window_server::window_is_ordered_in(id))
        };
        if let Some(exit) = &self.exit {
            if exit.start.elapsed().as_secs_f64() < exit.duration {
                return false;
            }
            // A focused window alone is insufficient: its neighbours may still be
            // moving out of parking positions on other app threads.
            let workspace = d.workspaces.iter().find(|ws| ws.workspace_id == exit.target.workspace);
            let local = workspace
                .is_some_and(|ws| ws.display_uuid.as_deref() == Some(&d.info.display_uuid));
            for &(id, frame) in &exit.target.frames {
                let visible = workspace.is_some_and(|ws| {
                    !crate::model::hidden_window_placement::HiddenWindowPlacement::is_hidden(
                        ws.display_frame,
                        frame,
                        &[],
                    )
                });
                if !visible {
                    continue;
                }
                let found = d.windows.iter().find(|w| w.data.id == id);
                let found = found.and_then(|w| Some((w, native.get(&w.data.info.sys_id?)?)));
                let Some((w, native)) = found.filter(|(_, native)| native.pid == id.pid) else {
                    continue;
                };
                if !is_ordered(native.id) {
                    return false;
                }
                if local {
                    let in_world = |frame: CGRect| {
                        CGRect::new(d.camera.unproject(d.local(frame.origin)), frame.size)
                    };
                    if !align_exit_preview(
                        &w.shadow,
                        w.world,
                        in_world(frame),
                        in_world(native.frame),
                        self.reveal.is_some(),
                    ) {
                        return false;
                    }
                } else if !exit_origin_matches(frame, native.frame) {
                    return false;
                }
            }
            for &id in &exit.outgoing {
                let native = d
                    .windows
                    .iter()
                    .find(|w| w.data.id == id)
                    .and_then(|w| w.data.info.sys_id)
                    .and_then(|id| native.get(&id))
                    .filter(|info| is_ordered(info.id));
                if let Some(native) = native.filter(|w| w.pid == id.pid) {
                    let width = native.frame.max().x.min(d.bounds.max().x)
                        - native.frame.min().x.max(d.bounds.min().x);
                    let height = native.frame.max().y.min(d.bounds.max().y)
                        - native.frame.min().y.max(d.bounds.min().y);
                    if width > 1. && height > 1. {
                        return false;
                    }
                }
            }
        }
        window.is_none_or(|id| {
            let Some(w) = d.windows.iter().find(|w| w.data.id == id) else {
                return true;
            };
            let Some(ws) = d.workspaces.iter().find(|ws| ws.workspace_id == w.workspace) else {
                return false;
            };
            // Ordered-in geometry does not prove this app is in front. Wait
            // for native key focus too; never expose the previously focused app
            // while an asynchronous AX raise is still in flight.
            if crate::sys::window_server::key_focused_window(ws.space) != Some(id) {
                return false;
            }
            let Some(sys_id) = w.data.info.sys_id else { return true };
            let Some(native) = native.get(&sys_id) else {
                return false;
            };
            if native.pid != id.pid || !is_ordered(sys_id) {
                return false;
            }
            if ws.display_uuid.as_deref() != Some(&d.info.display_uuid) {
                return intersects(native.frame, ws.display_frame);
            }
            let preview = d.camera.frame(w.shadow.frame());
            let tolerance = 1.;
            (preview.origin.x + d.bounds.origin.x - native.frame.origin.x).abs() <= tolerance
                && (preview.origin.y + d.bounds.origin.y - native.frame.origin.y).abs() <= tolerance
                && (preview.size.width - native.frame.size.width).abs() <= tolerance
                && (preview.size.height - native.frame.size.height).abs() <= tolerance
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_handoff_aligns_an_app_adjusted_size_under_the_cover() {
        let _tx = LayerTransaction::disabled();
        let world = rect(100., 200., 640., 480.);
        let planned = rect(420., 300., 800., 600.);
        let resized = rect(420., 300., 900., 540.);
        let preview = layer(world, 2.);
        preview.setTransform(exit_transform(world, planned));

        assert!(!align_exit_preview(&preview, world, planned, resized, true));
        assert_eq!(preview.frame(), planned);
        assert!(align_exit_preview(&preview, world, planned, resized, false));
        assert_eq!(preview.frame(), resized);
        assert!(align_exit_preview(&preview, world, planned, resized, true));
        let still_parked = rect(420., 900., 900., 540.);
        assert!(!align_exit_preview(
            &preview,
            world,
            planned,
            still_parked,
            false
        ));
        assert_eq!(preview.frame(), resized);
    }

    fn cached_desktop_backgrounds(appearance: &str) -> DesktopBackgrounds {
        DesktopBackgrounds {
            appearance: Some(NSString::from_str(appearance)),
            generation: 2,
            entries: [1, 2]
                .into_iter()
                .map(|display_id| DesktopBackground {
                    display_id,
                    size: CGSize::new(1920., 1080.),
                    scale: 1.,
                    wallpaper: Some(objc2_foundation::NSURL::fileURLWithPath(&NSString::from_str(
                        "/System/Library/Desktop Pictures/Wallpaper.heic",
                    ))),
                    generation: u64::from(display_id),
                    snapshot: None,
                    image: None,
                })
                .collect(),
            ..DesktopBackgrounds::default()
        }
    }

    #[test]
    fn desktop_background_appearance_change_invalidates_every_display() {
        for (before, after) in [
            ("NSAppearanceNameAqua", "NSAppearanceNameDarkAqua"),
            ("NSAppearanceNameDarkAqua", "NSAppearanceNameAqua"),
        ] {
            let mut backgrounds = cached_desktop_backgrounds(before);
            backgrounds.sync_appearance(NSString::from_str(before));
            assert_eq!(backgrounds.entries.len(), 2);
            backgrounds.sync_appearance(NSString::from_str(after));
            assert!(backgrounds.entries.is_empty(), "{before} -> {after}");
            assert_eq!(backgrounds.appearance, Some(NSString::from_str(after)));
            // A late capture from the previous appearance must not populate the new cache.
            assert!(backgrounds.ready(1, 1).is_none());
            assert_eq!(backgrounds.generation, 2);
        }
    }

    #[test]
    fn workspace_labels_enter_at_their_target_and_visible_labels_follow_motion() {
        let _tx = LayerTransaction::disabled();
        let label = layer(rect(0., 0., 120., 28.), 1.);
        let camera = Camera {
            position: CGPoint::ZERO,
            zoom: 1.,
        };
        let motion = Motion {
            from: camera,
            to: camera,
            start: Instant::now(),
            duration: 0.18,
            curve: MotionCurve::Enter,
            submitted: true,
            completed: Arc::default(),
        };
        let position = NSString::from_str("position");
        for (y, hidden, opacity, animates) in [
            (75., false, 0., false),
            (150., false, 1., true),
            (225., true, 1., false),
        ] {
            label.setHidden(hidden);
            label.setOpacity(opacity);
            let target = CGPoint::new(200., y);
            place_workspace_label(&label, target, Some(&motion));
            assert_eq!(label.position(), target);
            assert_eq!(unsafe { label.animationForKey(&position) }.is_some(), animates);
        }
    }

    #[test]
    fn cancelled_compositor_animation_wakes_paused_presenter_once() {
        let completed = Arc::new(AtomicBool::new(false));
        let (wake, mut events) = crate::actor::channel();
        let delegate = CameraCompletion::alloc().set_ivars((completed.clone(), Some(wake)));
        let delegate: Retained<CameraCompletion> =
            unsafe { objc2::msg_send![super(delegate), init] };
        let animation = CAAnimation::animation();
        for finished in [false, true, false] {
            let _: () = unsafe {
                objc2::msg_send![&*delegate, animationDidStop: &*animation, finished: finished]
            };
        }
        assert!(completed.load(Ordering::Acquire));
        assert!(matches!(
            events.try_recv().unwrap().1,
            crate::actor::mission_control::Event::PumpPreviews
        ));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn zoom_keeps_pointer_world_position_and_picking_consistent() {
        for (world, viewport, expected_zoom) in [
            (
                rect(-600., 200., 2400., 1600.),
                CGSize::new(1200., 900.),
                1088. / 2400.,
            ),
            (
                rect(100., -200., 1160., 3000.),
                CGSize::new(1920., 1080.),
                920. / 3000.,
            ),
        ] {
            let camera = Camera::fit(world, viewport);
            let fitted = camera.frame(world);
            assert!((camera.zoom - expected_zoom).abs() < 1e-9);
            assert!(fitted.min().x >= 55.999 && fitted.max().x <= viewport.width - 55.999);
            assert!(fitted.min().y >= 47.999 && fitted.max().y <= viewport.height - 79.999);
        }
        let mut c = Camera {
            position: CGPoint::new(-100., 50.),
            zoom: 0.5,
        };
        c.zoom_at(2., CGPoint::new(200., 100.));
        assert_eq!(c, Camera {
            position: CGPoint::new(100., 150.),
            zoom: 1.
        });
        assert_eq!(c.unproject(CGPoint::new(200., 100.)), CGPoint::new(300., 250.));
        assert!(contains(
            rect(280., 230., 40., 40.),
            c.unproject(CGPoint::new(200., 100.))
        ));
        let motion = Motion {
            from: Camera {
                position: CGPoint::new(-100., 50.),
                zoom: 0.5,
            },
            to: c,
            start: Instant::now(),
            duration: 0.3,
            curve: MotionCurve::Enter,
            submitted: false,
            completed: Arc::new(AtomicBool::new(false)),
        };
        // The compositor transform must preserve the same zoom pivot at both cadences.
        for frame in 1..36 {
            let camera =
                motion.sample(motion.start + Duration::from_secs_f64(frame as f64 / 120.)).0;
            let transform = camera.transform();
            assert!((300. * transform.m11 + transform.m41 - 200.).abs() < 1e-9);
            assert!((250. * transform.m22 + transform.m42 - 100.).abs() < 1e-9);
            let point = camera.project(CGPoint::new(300., 250.));
            assert!(
                (point.x - 200.).abs() < 1e-9 && (point.y - 100.).abs() < 1e-9,
                "animated zoom moved its pivot: {point:?}"
            );
        }
        c.zoom_at(0.5, CGPoint::new(200., 100.));
        assert_eq!(c, Camera {
            position: CGPoint::new(-100., 50.),
            zoom: 0.5
        });
    }
    #[test]
    fn interrupted_motion_starts_from_current_camera_without_overshoot() {
        let start = Instant::now();
        let first = Motion {
            from: Camera {
                position: CGPoint::ZERO,
                zoom: 1.,
            },
            to: Camera {
                position: CGPoint::new(800., 400.),
                zoom: 0.2,
            },
            start,
            duration: 0.3,
            curve: MotionCurve::Enter,
            submitted: false,
            completed: Arc::new(AtomicBool::new(false)),
        };
        let quarter = first.sample(start + Duration::from_millis(75)).0;
        let progress = (quarter.zoom - first.from.zoom) / (first.to.zoom - first.from.zoom);
        assert!(
            (0.4..0.65).contains(&progress),
            "entry must ease out without an initial lurch"
        );
        let (middle, done) = first.sample(start + Duration::from_millis(120));
        assert!(!done && middle.zoom > 0.2 && middle.zoom < 1.);
        let reverse = Motion {
            from: middle,
            to: first.from,
            start: start + Duration::from_millis(120),
            duration: 0.3,
            curve: MotionCurve::Smooth,
            submitted: false,
            completed: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(reverse.sample(reverse.start).0, middle);
        let early = reverse.sample(reverse.start + Duration::from_millis(75)).0;
        assert!(
            (early.zoom - middle.zoom) / (first.from.zoom - middle.zoom) < 0.25,
            "focus zoom should accelerate rather than jump most of the way on its first frames"
        );
        let (end, done) = reverse.sample(reverse.start + Duration::from_millis(300));
        assert!(done);
        assert_eq!(end, first.from);

        // Retargets retain forward speed while landing monotonically, including
        // the maximum admitted slope. This protects against a second ease-in
        // pause and against a velocity-preserving curve overshooting its target.
        for slope in [0., 0.5, 1.5, 3.] {
            let retarget = Motion {
                curve: MotionCurve::Retarget(slope),
                completed: reverse.completed.clone(),
                ..reverse
            };
            let mut previous = 0.;
            for step in 0..=300 {
                let camera = retarget.sample(retarget.start + Duration::from_millis(step)).0;
                let progress = (camera.zoom - middle.zoom) / (first.from.zoom - middle.zoom);
                assert!(progress >= previous - 1e-9 && progress <= 1. + 1e-9);
                previous = progress;
            }
            assert!((previous - 1.).abs() < 1e-9);
        }
    }

    #[test]
    fn scrub_follows_display_time_and_settles_within_bounds() {
        let camera = |zoom, x, y| Camera {
            zoom,
            position: CGPoint::new(x, y),
        };
        let (desktop, overview) = (camera(1., -100., 20.), camera(0.5, 40., 80.));
        assert_eq!([0., 1.].map(|t| desktop.mix(overview, t)), [desktop, overview]);
        let midpoint = desktop.mix(overview, 0.5);
        assert_eq!(midpoint.zoom, 0.75);
        assert_eq!(midpoint.project(CGPoint::ZERO), CGPoint::new(40., -30.));
        assert_eq!([-1., 0.7, 1.].map(rubber_band), [0., 0.7, 1.]);
        assert!((1.0..1.14).contains(&rubber_band(1.3)));
        assert!((rubber_band(100.) - 1.14).abs() < 1e-9);
        assert_eq!([-1., 0.25, 0.5, 2.].map(smoothstep), [0., 0.15625, 0.5, 1.]);
        assert!((0..100).map(|i| smoothstep(i as f64 / 100.)).is_sorted());

        let now = Instant::now();
        let control = Control::new(&crate::common::config::Config::default());
        let mut scrub = ScrubState::new(1, true, 0., now, control);
        scrub.progress = 1.14;
        assert!(scrub.camera(desktop, camera(MIN_ZOOM, 40., 80.)).zoom > 0.);
        scrub.target = 0.2;
        scrub.advance(now);
        assert_eq!(scrub.progress, 0.2);
        scrub.target = 1.;
        scrub.advance(now + Duration::from_millis(16));
        assert!((scrub.progress - (1. - 0.8 * (-1_f64).exp())).abs() < 1e-9);
        for frame in 2..=8 {
            scrub.advance(now + Duration::from_millis(16 * frame));
        }
        assert_eq!(scrub.progress, 1.);

        let settle = |delta, velocity| release_motion(0.1, delta, velocity, false);
        for sign in [-1., 1.] {
            let slopes = [0., -1., 0.25, 1.].map(|v| settle(sign * 0.01, sign * v).1);
            assert_eq!(slopes, [1.5, 1.5, 2.5, 3.]);
            assert_eq!(settle(sign * 1e-4, 1.), (0.1, 0.));
        }
        assert_eq!(settle(0., 1.), (0.1, 0.));
        assert_eq!(release_motion(0.1, -0.01, 0., true).0, 0.14);
        assert_eq!(release_motion(1., -0.14, 0., true).0, 0.22);
        for (opening, boundary) in [(true, 0.25), (false, 0.75)] {
            scrub.opening = opening;
            for (travel, velocity, threshold, cancelled, expected) in [
                (boundary, 0., 0.25, false, opening),
                (0.5, 0., 0.25, true, !opening),
                (0., 1.6, 0.25, true, !opening),
                (0., 1.6, 0.25, false, true),
                (1., -1.6, 0.25, false, false),
                (boundary - 0.1, 1., 0.25, false, true),
                (boundary + 0.1, -1., 0.25, false, false),
                (0., 0., if opening { -1. } else { 2. }, false, opening),
            ] {
                assert_eq!(scrub.commits(travel, velocity, threshold, cancelled), expected);
            }
        }
    }

    #[test]
    fn scrolling_workspace_centers_on_focused_window_across_scroll_offsets() {
        use crate::sys::app::WindowInfo;
        use crate::sys::screen::{ScreenId, SpaceId};

        let display_frame = rect(1440., 25., 1600., 875.);
        let info = ScreenInfo {
            id: ScreenId::new(1),
            frame: display_frame,
            backing_scale: 2.,
            is_builtin: false,
            display_uuid: "display-1".into(),
            name: None,
            space: Some(SpaceId::new(1)),
        };
        // Admission alone controls membership, even before a native ID arrives.
        let make_window = |idx: u32, x: f64, width: f64| RuntimeWindowData {
            layout_frame: Some(rect(x, 25., width, 875.)),
            id: WindowId::new(42, idx + 1),
            is_floating: false,
            externally_managed: false,
            is_focused: false,
            layout_position: Some(rift_protocol::WindowLayoutPosition {
                column: idx as usize,
                row: 0,
            }),
            app_name: Some("App".into()),
            info: WindowInfo {
                has_native_tabs: false,
                is_standard: false,
                is_root: true,
                is_minimized: false,
                is_resizable: true,
                title: String::new(),
                frame: rect(x, 25., width, 875.),
                min_size: None,
                max_size: None,
                sys_id: None,
                bundle_id: None,
                path: None,
                ax_role: None,
                ax_subrole: None,
                ignores_mouse_events: false,
            },
        };

        let workspace_id = crate::model::VirtualWorkspaceId::default();
        for (scroll_shift, focused_idx) in [(0., 0), (-720., 1), (-1600., 2), (450., 0)] {
            let windows = vec![
                make_window(0, display_frame.origin.x + scroll_shift, 700.),
                make_window(1, display_frame.origin.x + 720. + scroll_shift, 700.),
                make_window(2, display_frame.origin.x + 1440. + scroll_shift, 900.),
            ];
            let focused_id = windows[focused_idx].id;
            let mut ws = RuntimeWorkspaceData {
                workspace_id,
                focused_window: Some(focused_id),
                display_frame,
                space: SpaceId::new(1),
                id: "ws1".into(),
                index: 0,
                name: "1".into(),
                layout_mode: "scrolling".into(),
                is_active: true,
                display_uuid: Some("display-1".into()),
                is_focused: true,
                window_count: windows.len(),
                windows,
            };
            let origin_x = workspace_offset(&ws, &info) - ws.display_frame.origin.x;
            let focused = ws.windows.iter().find(|w| w.id == focused_id).unwrap();
            let focused_native = focused.layout_frame.unwrap();
            let focused_world_mid = focused_native.mid().x + origin_x;
            assert!(
                (focused_world_mid - info.frame.size.width / 2.).abs() < 1e-9,
                "shift={scroll_shift}, focused={focused_idx}: expected centered at {}, got {focused_world_mid}",
                info.frame.size.width / 2.,
            );
            // Relative strip spacing stays invariant across native scroll offsets.
            let w0_world = ws.windows[0].layout_frame.unwrap().origin.x + origin_x;
            let w1_world = ws.windows[1].layout_frame.unwrap().origin.x + origin_x;
            let w2_world = ws.windows[2].layout_frame.unwrap().origin.x + origin_x;
            assert!((w1_world - w0_world - 720.).abs() < 1e-9);
            assert!((w2_world - w1_world - 720.).abs() < 1e-9);
            ws.focused_window = None;
            let first_mid = ws.windows[0].info.frame.mid().x + workspace_offset(&ws, &info);
            assert!((first_mid - display_frame.origin.x - 800.).abs() < 1e-9);
        }
    }
}
