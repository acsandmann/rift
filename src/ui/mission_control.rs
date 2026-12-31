//! Persistent window geometry; only the camera projects it into the overview.
use std::cmp::Reverse;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use cgs::compositor::{
    CgsWindow, LayerTransaction, WindowSurface, backdrop_blur, release_layer_tree,
};
use cgs::screencapture::preview::{
    CaptureMode, CaptureResolution, DesktopSnapshot, DesktopSurfaceFrame, PreviewCaptureSession,
    PreviewLayer, PreviewSource, PreviewSurfaceFrame, WarmPreviewSize,
};
use cgs::ui::image::Symbol;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DeclaredClass, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSColor, NSCursor, NSFont, NSImage, NSImageSymbolConfiguration,
    NSRunningApplication, NSScreen, NSWorkspace,
};
use objc2_core_foundation::{
    CFRetained, CFString, CFType, CGAffineTransform, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGColor, CGDisplayBounds, CGImage, CGPath, CGPreflightScreenCaptureAccess, CGWindowLevelForKey,
    CGWindowLevelKey,
};
use objc2_foundation::{
    MainThreadMarker, NSNumber, NSObject, NSObjectProtocol, NSString, NSURL, NSValue, ns_string,
};
use objc2_quartz_core::{
    CAAnimation, CAAnimationDelegate, CAAutoresizingMask, CABasicAnimation, CAFrameRateRange,
    CALayer, CAMediaTiming, CAMediaTimingFunction, CATextLayer, CATransform3D,
    NSValueCATransform3DAdditions, kCAGravityResize, kCAGravityResizeAspectFill, kCATruncationEnd,
};

use crate::actor::app::WindowId;
use crate::actor::drag::{DragScene, DragSceneTarget, hit_test_projected};
use crate::actor::gesture::{Control, OverviewMotion};
use crate::actor::mission_control::{Event, Input, Sender};
use crate::actor::reactor::{OverviewDrop, OverviewTarget, ReactorHandle};
use crate::common::collections::HashMap;
use crate::common::config::{
    DEFAULT_OVERVIEW_ZOOM, MissionControlSettings, OVERVIEW_MAX_ZOOM, OVERVIEW_MIN_ZOOM,
    OverviewInitialZoom, OverviewWindowLayout, WorkspaceSelector,
};
use crate::layout_engine::{Direction, WindowDropAction};
use crate::model::VirtualWorkspaceId;
use crate::model::hidden_window_placement::HiddenWindowPlacement;
use crate::model::server::{RuntimeDisplayData, RuntimeWindowData, RuntimeWorkspaceData};
use crate::sys::display_link::DisplayLink;
use crate::sys::geometry::{CGRectExt, IsWithin, frame_on_display};
use crate::sys::screen::{NSScreenExt, ScreenInfo, SpaceId};
use crate::sys::window_server::{
    get_windows, key_focused_window, stacking_order, window_is_ordered_in,
};

const OFFSCREEN_PREVIEW_ZOOM: f64 = 0.20;
const SPREAD_GAP: f64 = 60.;
const EXIT_MOTION: f64 = 0.28;
const HANDOFF_RECOVERY: f64 = 1.5;
// Just a few refresh intervals: soften texture/chrome differences without a
// prolonged double image. This starts only after native handoff verification.
const REVEAL_MOTION: f64 = 0.04;
const CAPTURE_PIXELS: usize = 96 * 1024 * 1024 / 4;
/// Each toolbar control's symbol, symbol offset, right edge, and tooltip.
/// The unnamed control is the live zoom percentage.
#[rustfmt::skip]
const TOOLBAR: [(&str, f64, f64, &str); 7] = [
    ("minus", 12., 36., "Zoom out"),
    ("", 42., 82., "Actual size"),
    ("plus", 88., 112., "Zoom in"),
    ("arrow.up.left.and.arrow.down.right", 134., 162., "Fit current workspace"),
    ("square.grid.2x2", 169., 204., "Fit all workspaces"),
    ("rectangle.topthird.inset.filled", 211., 237., "Open selected window · Return · ←→ select"),
    ("macwindow", 242., 270., "Return to desktop · Escape"),
];

fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
    CGRect::new(CGPoint::new(x, y), CGSize::new(w, h))
}
fn size_rect(size: CGSize) -> CGRect { CGRect::new(CGPoint::ZERO, size) }
fn contains(r: CGRect, p: CGPoint) -> bool {
    p.x >= r.min().x && p.y >= r.min().y && p.x < r.max().x && p.y < r.max().y
}
fn intersects(a: CGRect, b: CGRect) -> bool {
    a.min().x < b.max().x && b.min().x < a.max().x && a.min().y < b.max().y && b.min().y < a.max().y
}
fn union(a: CGRect, b: CGRect) -> CGRect {
    let (x, y) = (a.min().x.min(b.min().x), a.min().y.min(b.min().y));
    rect(x, y, a.max().x.max(b.max().x) - x, a.max().y.max(b.max().y) - y)
}
fn mix(a: f64, b: f64, t: f64) -> f64 { a + (b - a) * t }
fn mix_rect(a: CGRect, b: CGRect, t: f64) -> CGRect {
    rect(
        mix(a.origin.x, b.origin.x, t),
        mix(a.origin.y, b.origin.y, t),
        mix(a.size.width, b.size.width, t),
        mix(a.size.height, b.size.height, t),
    )
}
/// Where the window belongs on its desktop, even while parked offscreen.
fn native_frame(data: &RuntimeWindowData) -> CGRect { data.layout_frame.unwrap_or(data.info.frame) }
fn affine(a: f64, d: f64, tx: f64, ty: f64) -> CATransform3D {
    CATransform3D::new_affine_transform(CGAffineTransform { a, b: 0., c: 0., d, tx, ty })
}

/// Position is the world coordinate at the viewport's top-left, in logical points.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Camera {
    position: CGPoint,
    zoom: f64,
}
impl Camera {
    fn desktop(position: CGPoint) -> Self { Self { position, zoom: 1. } }

    fn centered(center: CGPoint, zoom: f64, viewport: CGSize) -> Self {
        let half = CGPoint::new(viewport.width / (2. * zoom), viewport.height / (2. * zoom));
        let position = CGPoint::new(center.x - half.x, center.y - half.y);
        Self { position, zoom }
    }

    fn project(self, p: CGPoint) -> CGPoint {
        CGPoint::new(
            (p.x - self.position.x) * self.zoom,
            (p.y - self.position.y) * self.zoom,
        )
    }

    fn transform(self) -> CATransform3D {
        affine(
            self.zoom,
            self.zoom,
            -self.position.x * self.zoom,
            -self.position.y * self.zoom,
        )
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

    /// The world frame this unscaled camera shows at `native` on the display at `display`.
    fn world_frame(self, native: CGRect, display: CGPoint) -> CGRect {
        let local = CGPoint::new(native.origin.x - display.x, native.origin.y - display.y);
        CGRect::new(self.unproject(local), native.size)
    }

    fn zoom_at(&mut self, factor: f64, pivot: CGPoint) {
        let world = self.unproject(pivot);
        self.zoom = (self.zoom * factor).clamp(OVERVIEW_MIN_ZOOM, OVERVIEW_MAX_ZOOM);
        self.position = CGPoint::new(world.x - pivot.x / self.zoom, world.y - pivot.y / self.zoom);
    }

    /// Interpolates the projected scene, so both edges move linearly on screen.
    fn mix(self, to: Self, t: f64) -> Self {
        let zoom = mix(self.zoom, to.zoom, t);
        let project = |a: f64, b: f64| mix(a * self.zoom, b * to.zoom, t) / zoom;
        let x = project(self.position.x, to.position.x);
        let y = project(self.position.y, to.position.y);
        let position = CGPoint::new(x, y);
        Self { position, zoom }
    }

    fn fit(frame: CGRect, viewport: CGSize) -> Self {
        let zoom = ((viewport.width - 112.) / frame.size.width.max(1.))
            .min((viewport.height - 160.) / frame.size.height.max(1.))
            .clamp(OVERVIEW_MIN_ZOOM, 0.75);
        // Leave extra room below for the toolbar.
        Self::centered(
            frame.mid(),
            zoom,
            CGSize::new(viewport.width, viewport.height - 32.),
        )
    }
}

/// A cubic that lands at rest, identified by its initial slope. Slopes up to 3 never overshoot.
#[derive(Clone, Copy)]
struct MotionCurve(f64);
impl MotionCurve {
    /// A direct initial response with a zero-velocity landing, without bounce.
    const ENTER: Self = Self(3.);
    /// Accelerates into the destination without a first-frame jump.
    const SMOOTH: Self = Self(0.);

    fn ease(self, t: f64) -> f64 { t * (self.0 + t * (3. - 2. * self.0 + t * (self.0 - 2.))) }

    fn slope(self, t: f64) -> f64 {
        self.0 + 2. * (3. - 2. * self.0) * t + 3. * (self.0 - 2.) * t * t
    }

    fn timing_function(self) -> Retained<CAMediaTimingFunction> {
        // Linear time control points reproduce the cubic camera curves.
        let y = (self.0 / 3.) as f32;
        CAMediaTimingFunction::functionWithControlPoints(1. / 3., y, 2. / 3., 1.)
    }
}

define_class! {
    #[unsafe(super(NSObject))]
    #[ivars = (Arc<AtomicBool>, Sender)]
    struct CameraCompletion;
    unsafe impl NSObjectProtocol for CameraCompletion {}
    unsafe impl CAAnimationDelegate for CameraCompletion {
        #[unsafe(method(animationDidStop:finished:))]
        fn stopped(&self, _animation: &CAAnimation, _finished: bool) {
            let (completed, wake) = self.ivars();
            if !completed.swap(true, Ordering::AcqRel) {
                wake.send(Event::PumpPreviews);
            }
        }
    }
}
impl CameraCompletion {
    fn new(completed: Arc<AtomicBool>, wake: Sender) -> Retained<Self> {
        unsafe { msg_send![super(Self::alloc().set_ivars((completed, wake))), init] }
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
    fn new(from: Camera, to: Camera, start: Instant, duration: f64, curve: MotionCurve) -> Self {
        Self {
            from,
            to,
            start,
            duration,
            curve,
            submitted: false,
            completed: Arc::default(),
        }
    }

    fn progress(&self, now: Instant) -> f64 {
        (now.duration_since(self.start).as_secs_f64() / self.duration).min(1.)
    }

    fn sample(&self, now: Instant) -> (Camera, bool) {
        let t = self.progress(now);
        (self.from.mix(self.to, self.curve.ease(t)), t >= 1.)
    }

    fn is_completed(&self) -> bool { self.completed.load(Ordering::Acquire) }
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
struct Selection {
    workspace: usize,
    window: Option<WindowId>,
}
impl Selection {
    fn workspace(ws: &RuntimeWorkspaceData) -> Self {
        Self {
            workspace: ws.index,
            window: ws.focused_window,
        }
    }

    fn window(w: &SceneWindow) -> Self {
        Self {
            workspace: w.workspace_index,
            window: Some(w.data.id),
        }
    }
}
pub(crate) enum OverviewAction {
    Dismiss,
    Activate {
        display: String,
        workspace: VirtualWorkspaceId,
        window: Option<WindowId>,
    },
}

fn exit_transform(from: CGRect, to: CGRect) -> CATransform3D {
    affine(
        to.size.width / from.size.width.max(1.),
        to.size.height / from.size.height.max(1.),
        to.mid().x - from.mid().x,
        to.mid().y - from.mid().y,
    )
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
    preview.removeAnimationForKey(ns_string!("exit"));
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
/// Animates `path` without touching the model value. Without a curve, time is linear.
fn layer_animation(
    path: &NSString,
    [from, to]: [&AnyObject; 2],
    duration: f64,
    curve: Option<MotionCurve>,
) -> Retained<CABasicAnimation> {
    let animation = CABasicAnimation::animationWithKeyPath(Some(path));
    unsafe {
        animation.setFromValue(Some(from));
        animation.setToValue(Some(to));
    }
    animation.setDuration(duration);
    if let Some(curve) = curve {
        animation.setTimingFunction(Some(&curve.timing_function()));
    }
    animation
}
fn transform_animation(
    from: CATransform3D,
    to: CATransform3D,
    duration: f64,
    curve: MotionCurve,
) -> Retained<CABasicAnimation> {
    let [from, to] = [from, to].map(|t| unsafe { NSValue::valueWithCATransform3D(t) });
    layer_animation(ns_string!("transform"), [&from, &to], duration, Some(curve))
}
fn decoration_fade(layer: &CALayer, shadow: bool, to: f32, duration: f64) {
    let displayed = (duration > 0.).then(|| unsafe { layer.presentationLayer() }).flatten();
    let displayed = displayed.as_deref().unwrap_or(layer);
    let (key, from) = if shadow {
        let from = displayed.shadowOpacity();
        layer.setShadowOpacity(to);
        (ns_string!("shadowOpacity"), from)
    } else {
        let from = displayed.opacity();
        layer.setOpacity(to);
        (ns_string!("opacity"), from)
    };
    if duration > 0. && from != to {
        let values = [from, to].map(NSNumber::new_f32);
        let animation = layer_animation(key, [&values[0], &values[1]], duration, None);
        layer.addAnimation_forKey(&animation, Some(key));
    } else {
        layer.removeAnimationForKey(key);
    }
}

fn place_workspace_label(label: &CALayer, target: CGPoint, motion: Option<&Motion>) {
    let key = ns_string!("position");
    let start = motion.filter(|_| !label.isHidden()).and_then(|motion| {
        let presented = unsafe { label.presentationLayer() };
        let source = presented.as_deref().unwrap_or(label);
        (source.opacity() > 0.).then(|| (motion, source.position()))
    });
    label.setPosition(target);
    if let Some((motion, from)) = start {
        let [from, to] = [from, target].map(|p| unsafe { NSValue::valueWithPoint(p) });
        let animation = layer_animation(key, [&from, &to], motion.duration, Some(motion.curve));
        label.addAnimation_forKey(&animation, Some(key));
    } else {
        // A label newly entering the viewport has no visible starting position.
        label.removeAnimationForKey(key);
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
        l.setTruncationMode(kCATruncationEnd);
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
    let tint = layer(l.bounds(), scale);
    tint.setBackgroundColor(Some(&color(0.12, 0.13, 0.14, 0.72)));
    for fill in backdrop_blur(16.).into_iter().chain([tint]) {
        fill.setFrame(l.bounds());
        fill.setAutoresizingMask(
            CAAutoresizingMask::LayerWidthSizable | CAAutoresizingMask::LayerHeightSizable,
        );
        l.addSublayer(&fill);
    }
    l.setBorderWidth(0.5);
    l.setBorderColor(Some(&color(1., 1., 1., 0.15)));
    l
}
fn symbol(parent: &CALayer, name: &str, x: f64, scale: f64) {
    let config = NSImageSymbolConfiguration::configurationWithHierarchicalColor(
        &NSColor::colorWithWhite_alpha(0.85, 0.7),
    );
    let image = Symbol::header(name).and_then(|i| i.imageWithSymbolConfiguration(&config));
    if let Some(image) = image.and_then(|image| cg_image(&image)) {
        let l = layer(rect(x, 11., 13., 13.), scale);
        image_contents(&l, Some(&image));
        parent.addSublayer(&l);
    }
}
fn image_contents(l: &CALayer, image: Option<&CGImage>) {
    unsafe {
        l.setContents(image.map(|image| &*(image as *const CGImage as *const AnyObject)));
    }
}
fn cg_image(image: &NSImage) -> Option<Retained<CGImage>> {
    unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }
}
fn app_icon(pid: i32) -> Option<Retained<CGImage>> {
    cg_image(&*NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?.icon()?)
}

/// A pill with room for two icons, the second hidden, followed by its title.
fn window_badge(
    name: &str,
    icon: Option<&CGImage>,
    scale: f64,
) -> (Retained<CALayer>, Retained<CATextLayer>, [Retained<CALayer>; 2]) {
    let width = (name.chars().count() as f64 * 7.5 + 42.).clamp(64., 240.);
    let badge = pill(rect(0., 0., width, 28.), scale, 14.);
    badge.setAnchorPoint(CGPoint::ZERO);
    badge.setZPosition(2.);
    let icons = [7., 21.].map(|x| {
        let icon = layer(rect(x, 6., 16., 16.), scale);
        badge.addSublayer(&icon);
        icon
    });
    image_contents(&icons[0], icon);
    icons[1].setHidden(true);
    let title = text(&badge, name, rect(30., 5., width - 36., 20.), scale, 14.);
    (badge, title, icons)
}

fn same_workspace_scene(
    a: &RuntimeWorkspaceData,
    b: &RuntimeWorkspaceData,
    shared: bool,
    space: Option<SpaceId>,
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
                && native_frame(a) == native_frame(b)
                && a.info.is_minimized == b.info.is_minimized
        })
}

struct SceneWindow {
    data: RuntimeWindowData,
    workspace: VirtualWorkspaceId,
    workspace_index: usize,
    world: CGRect,
    /// Where a transition has moved this window's layer; `world` stays put.
    exit: Option<CGRect>,
    rank: u8,
    // Decorations share the camera but stay sharp and understated at small scales.
    shadow: Retained<CALayer>,
    preview: PreviewLayer,
    preview_frame: Option<(u32, Instant)>,
    icon_image: Option<Retained<CGImage>>,
}
impl SceneWindow {
    fn new(data: RuntimeWindowData, ws: &RuntimeWorkspaceData, world: CGRect, scale: f64) -> Self {
        let shadow = layer(CGRect::ZERO, scale);
        shadow.setCornerRadius(10.);
        shadow.setBackgroundColor(Some(&color(0.10, 0.105, 0.115, 1.)));
        shadow.setShadowColor(Some(&color(0., 0., 0., 1.)));
        shadow.setShadowOpacity(0.28);
        shadow.setShadowRadius(18.);
        shadow.setShadowOffset(CGSize::new(0., 10.));
        let preview = PreviewLayer::new();
        preview.layer().setMasksToBounds(true);
        preview.layer().setCornerRadius(10.);
        shadow.addSublayer(preview.layer());
        Self {
            icon_image: app_icon(data.id.pid),
            data,
            workspace: ws.workspace_id,
            workspace_index: ws.index,
            world,
            exit: None,
            rank: 0,
            shadow,
            preview,
            preview_frame: None,
        }
    }

    fn captured_frame(&self, captures: &PreviewCaptureSession) -> Option<PreviewSurfaceFrame> {
        captures.captured_frame(self.data.info.sys_id?.as_u32())
    }

    /// Presents `frame` unless it belongs to another window or predates the current one.
    fn set_frame(&mut self, frame: &PreviewSurfaceFrame) {
        let (id, received) = (frame.window_id(), frame.received_at());
        if self.data.info.sys_id.map(|id| id.as_u32()) == Some(id)
            && self.data.id.pid == frame.process_id()
            && !self.preview_frame.is_some_and(|(shown, at)| shown == id && at > received)
            && self.preview.set_surface_frame(frame)
        {
            self.preview_frame = Some((id, received));
            self.shadow.setOpacity(1.);
        }
    }

    fn apply_geometry(&mut self) {
        let bounds = size_rect(self.world.size);
        if self.preview.layer().bounds() != bounds {
            let path = unsafe { CGPath::with_rounded_rect(bounds, 10., 10., std::ptr::null()) };
            self.shadow.setShadowPath(Some(&path));
            self.shadow.setBounds(bounds);
            self.preview.layer().setFrame(bounds);
        }
        // Setting `frame` would undo the transform of a window in transition.
        self.shadow.setPosition(self.world.mid());
        self.shadow.setTransform(self.layer_transform());
    }

    fn layer_transform(&self) -> CATransform3D {
        exit_transform(self.world, self.exit.unwrap_or(self.world))
    }

    /// Moves only the layer, or returns it to the scene. Caching the destination in `world`
    /// would shift the next opening.
    fn place(&mut self, exit: Option<CGRect>) {
        self.exit = exit;
        // It can land on screen even when its place in the scene was culled.
        if exit.is_some() && self.shadow.isHidden() {
            self.shadow.setHidden(false);
        }
        self.shadow.removeAnimationForKey(ns_string!("exit"));
        self.shadow.setTransform(self.layer_transform());
    }

    /// Like `place`, but animated from wherever the layer is presented.
    fn glide(
        &mut self,
        exit: Option<CGRect>,
        duration: f64,
        curve: MotionCurve,
    ) -> Retained<CABasicAnimation> {
        let key = ns_string!("exit");
        let from = unsafe { self.shadow.animationForKey(key) }
            .and_then(|_| unsafe { self.shadow.presentationLayer() })
            .map_or_else(|| self.shadow.transform(), |layer| layer.transform());
        self.place(exit);
        let animation = transform_animation(from, self.shadow.transform(), duration, curve);
        self.shadow.addAnimation_forKey(&animation, Some(key));
        animation
    }
}

/// Floating windows always cover tiled ones. They keep their native order while browsing, so a
/// hovered one never hides smaller windows above it; only an exit raises the chosen one.
fn stacking_rank(floating: bool, focused: bool, raise_floating: bool) -> u8 {
    if floating {
        3 + u8::from(focused && raise_floating)
    } else {
        1 + u8::from(focused)
    }
}

/// The frontmost window at `world`; `windows` run back to front within each rank.
fn window_at(windows: &[SceneWindow], world: CGPoint) -> Option<&SceneWindow> {
    windows
        .iter()
        .filter(|w| contains(w.exit.unwrap_or(w.world), world))
        .max_by_key(|w| w.rank)
}

// Translate scrolling workspaces around remembered focus; camera motion never relayouts them.
fn workspace_offset(
    ws: &RuntimeWorkspaceData,
    info: &ScreenInfo,
    layout: OverviewWindowLayout,
) -> f64 {
    let width = info.frame.size.width;
    let focused = ws.windows.iter().find(|w| Some(w.id) == ws.focused_window);
    focused
        .or(ws.windows.first())
        .filter(|_| layout == OverviewWindowLayout::Actual && ws.layout_mode == "scrolling")
        .map_or((width - ws.display_frame.size.width) / 2., |w| {
            width / 2. - (native_frame(w).mid().x - ws.display_frame.origin.x)
        })
}

/// Translation from desktop to world coordinates for a workspace whose row starts at `region`.
fn window_origin(ws: &RuntimeWorkspaceData, region: CGPoint, workspace_height: f64) -> CGPoint {
    CGPoint::new(
        region.x - ws.display_frame.origin.x,
        region.y - ws.display_frame.origin.y
            + (workspace_height - ws.display_frame.size.height) / 2.,
    )
}

/// The unscaled camera that shows `ws`, whose row starts at `row`, just as its desktop does on
/// the display at `display`. Neighboring rows stay off screen whatever is focused.
fn workspace_desktop_camera(
    ws: &RuntimeWorkspaceData,
    row: CGPoint,
    workspace_height: f64,
    display: CGPoint,
) -> Camera {
    let origin = window_origin(ws, row, workspace_height);
    Camera::desktop(CGPoint::new(origin.x + display.x, origin.y + display.y))
}

/// World frames for `ws.windows`, in order. Actual positions are translated by `origin`;
/// a spread keeps only each size and lines the windows up along the row at `row_y`.
fn layout_workspace_windows(
    ws: &RuntimeWorkspaceData,
    layout: OverviewWindowLayout,
    origin: CGPoint,
    row_y: f64,
    row_size: CGSize,
) -> impl Iterator<Item = CGRect> + '_ {
    let widths: f64 = ws.windows.iter().map(|w| native_frame(w).size.width + SPREAD_GAP).sum();
    let mut x = (row_size.width - (widths - SPREAD_GAP)) / 2.;
    ws.windows.iter().map(move |data| {
        let CGRect { origin: native, size } = native_frame(data);
        let position = match layout {
            OverviewWindowLayout::Actual => CGPoint::new(native.x + origin.x, native.y + origin.y),
            OverviewWindowLayout::Spread => {
                let position = CGPoint::new(x, row_y + (row_size.height - size.height) / 2.);
                x += size.width + SPREAD_GAP;
                position
            }
        };
        CGRect::new(position, size)
    })
}

/// The whole row when it fits, otherwise the focused window without panning past either end.
fn row_center_x(row: CGRect, focus_x: Option<f64>, view_width: f64) -> f64 {
    let half = view_width / 2.;
    focus_x
        .filter(|_| row.size.width > view_width)
        .map_or(row.mid().x, |x| x.clamp(row.min().x + half, row.max().x - half))
}

/// Where a floating window lands on another workspace: at the exact `dropped` frame, or at its
/// proportional place on another display. A drop that changes nothing has no frame.
fn floating_drop_frame(
    data: &RuntimeWindowData,
    source: &RuntimeWorkspaceData,
    destination: &RuntimeWorkspaceData,
    dropped: Option<CGRect>,
) -> Option<CGRect> {
    dropped.or_else(|| {
        let (from, to) = (source.display_frame, destination.display_frame);
        let frame = native_frame(data);
        (source.workspace_id != destination.workspace_id).then(|| match from == to {
            true => frame,
            false => frame_on_display(frame, Some(from), to, CGSize::ZERO),
        })
    })
}

struct WorkspaceRegion {
    id: VirtualWorkspaceId,
    origin: CGPoint,
    label: Retained<CALayer>,
    title: Retained<CATextLayer>,
    caption: String,
    icons: [Retained<CALayer>; 2],
    bounds: Option<CGRect>,
    drops: DragScene,
}
impl WorkspaceRegion {
    fn new(id: VirtualWorkspaceId, origin: CGPoint, root: &CALayer, scale: f64) -> Self {
        let (label, title, icons) = window_badge("", None, scale);
        label.setOpacity(0.);
        label.setHidden(true);
        root.addSublayer(&label);
        Self {
            id,
            origin,
            label,
            title,
            caption: String::new(),
            icons,
            bounds: None,
            drops: Default::default(),
        }
    }

    fn update_label(&mut self, ws: &RuntimeWorkspaceData, windows: &[SceneWindow]) {
        let id = self.id;
        let members = || windows.iter().filter(|w| w.workspace == id);
        self.bounds = members().map(|w| w.world).reduce(union);
        let first = members().min_by(|a, b| {
            let (a, b) = (a.world.origin, b.world.origin);
            a.y.total_cmp(&b.y).then_with(|| a.x.total_cmp(&b.x))
        });
        // The extra icon follows inventory order even when the top-left window changes.
        let extra = members().find(|w| first.is_some_and(|first| first.data.id != w.data.id));
        for (layer, window) in self.icons.iter().zip([first, extra]) {
            let image = window.and_then(|w| w.icon_image.as_deref());
            layer.setHidden(image.is_none());
            image_contents(layer, image);
        }
        let (caption, leading) = match members().count() {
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
    initial_zoom: OverviewInitialZoom,
    window_layout: OverviewWindowLayout,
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
    captures: Option<PreviewCaptureSession>,
    clock: DisplayLink,
    camera_input: Instant,
    sources: Vec<PreviewSource>,
    policy_dirty: bool,
    capture_dirty: Arc<AtomicBool>,
    capture_pixels: usize,
    refresh_rate: f32,
    decoration_duration: f64,
    wake: Sender,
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
        settings: &MissionControlSettings,
        wallpaper: Option<&DesktopSurfaceFrame>,
        cache: Option<&mut PreviewCache>,
        wake: &Sender,
    ) -> Option<Self> {
        let screen =
            NSScreen::screens(mtm).iter().find(|s| s.get_number().ok() == Some(info.id))?;
        let bounds = CGDisplayBounds(info.id.as_u32());
        let scale = screen.backingScaleFactor();
        let root = layer(size_rect(bounds.size), scale);
        root.setGeometryFlipped(true);
        root.setMasksToBounds(true);
        let mut background = PreviewLayer::with_layer(layer(root.bounds(), scale));
        if let Some(image) = wallpaper {
            set_desktop_snapshot(&mut background, image);
        } else if let Some(url) = NSWorkspace::sharedWorkspace().desktopImageURLForScreen(&screen)
            && let Some(image) = NSImage::initWithContentsOfURL(NSImage::alloc(), &url)
            && let Some(image) = cg_image(&image)
        {
            image_contents(background.layer(), Some(&image));
            unsafe { background.layer().setContentsGravity(kCAGravityResizeAspectFill) };
        } else {
            // No usable image file; retain a neutral background if snapshot capture also fails.
            let color = NSColor::windowBackgroundColor().CGColor();
            background.layer().setBackgroundColor(Some(&color));
        }
        background.layer().setOpacity(0.);
        root.addSublayer(background.layer());
        let pictures = layer(CGRect::ZERO, scale);
        pictures.setZPosition(0.5);
        pictures.setAnchorPoint(CGPoint::ZERO);
        root.addSublayer(&pictures);
        let focus_ring = layer(CGRect::ZERO, scale);
        // Above every window; see `stacking_rank`.
        focus_ring.setZPosition(3.);
        focus_ring.setCornerRadius(10.);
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
        for (name, x, ..) in TOOLBAR.iter().filter(|(name, ..)| !name.is_empty()) {
            symbol(&controls, name, *x, scale);
        }
        let percentage = text(&controls, "", rect(TOOLBAR[1].1, 9., 40., 18.), scale, 13.);
        let help_frame = rect(18., bounds.size.height - 165., 620., 20.);
        let help = text(&root, "", help_frame, scale, 11.);
        help.setZPosition(3.);
        help.setShadowOpacity(0.8);
        help.setShadowRadius(3.);
        help.setShadowOffset(CGSize::ZERO);
        help.setHidden(true);

        let tx = wake.clone();
        let clock = DisplayLink::for_display_callback(info.id.as_u32(), move || {
            tx.send(Event::PumpPreviews);
        });
        let cached = cache
            .filter(|_| settings.window_previews)
            .and_then(|cache| cache.take(&info, bounds, scale));
        let (mut captures, capture_dirty) = cached.unzip();
        let capture_dirty = capture_dirty.unwrap_or_default();
        capture_dirty.store(true, Ordering::Release);
        if settings.window_previews && captures.is_none() {
            let (tx, dirty) = (wake.clone(), capture_dirty.clone());
            captures = PreviewCaptureSession::new(move || {
                if !dirty.swap(true, Ordering::AcqRel) {
                    tx.send(Event::PumpPreviews);
                }
            })
            .map_err(|error| tracing::warn!(?error, "Spatial capture unavailable"))
            .ok();
        }

        let camera = Camera::desktop(CGPoint::ZERO);
        let selected = workspaces.iter().find(|ws| ws.is_active).unwrap_or(&workspaces[0]);
        let mut d = Self {
            bounds,
            safe_top: screen.safeAreaInsets().top,
            scale,
            initial_zoom: settings.initial_zoom,
            window_layout: settings.window_layout,
            workspace_height: workspaces
                .iter()
                .map(|ws| ws.display_frame.size.height)
                .fold(info.frame.size.height, f64::max),
            regions: Vec::new(),
            selection: Selection::workspace(selected),
            info,
            workspaces,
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
            last_percentage: -1,
            captures,
            clock,
            camera_input: Instant::now(),
            sources: Vec::new(),
            policy_dirty: true,
            capture_dirty,
            capture_pixels: CAPTURE_PIXELS,
            refresh_rate: screen.maximumFramesPerSecond().max(1) as f32,
            decoration_duration: 0.,
            wake: wake.clone(),
            dragged: None,
            applied: None,
            _surface: surface,
            _window: window,
        };
        d.reconcile(None);
        d.home = d.default_camera();
        // Every display starts aligned to its own native desktop, including negative origins.
        d.desktop = d.desktop_camera();
        d.camera = d.desktop;
        d.set_spread_progress(0.);
        d._window.order_above(None).ok()?;
        Some(d)
    }

    fn viewport(&self) -> CGRect { size_rect(self.bounds.size) }

    fn viewport_center(&self) -> CGPoint { self.viewport().mid() }

    fn on_screen(&self, w: &SceneWindow) -> bool {
        intersects(self.camera.frame(w.exit.unwrap_or(w.world)), self.viewport())
    }

    fn window(&self, id: WindowId) -> Option<&SceneWindow> {
        self.windows.iter().find(|w| w.data.id == id)
    }

    fn workspace(&self, id: VirtualWorkspaceId) -> Option<&RuntimeWorkspaceData> {
        self.workspaces.iter().find(|ws| ws.workspace_id == id)
    }

    fn region(&self, id: VirtualWorkspaceId) -> Option<&WorkspaceRegion> {
        self.regions.iter().find(|r| r.id == id)
    }

    fn active_workspace(&self) -> &RuntimeWorkspaceData {
        self.workspaces.iter().find(|ws| ws.is_active).unwrap_or(&self.workspaces[0])
    }

    fn selected_workspace(&self) -> Option<usize> {
        self.workspaces.iter().position(|ws| ws.index == self.selection.workspace)
    }

    /// Shared workspaces can live on another display; only local ones share its coordinates.
    fn is_local(&self, ws: &RuntimeWorkspaceData) -> bool {
        ws.display_uuid.as_deref() == Some(&self.info.display_uuid)
    }

    fn nearest_workspace(&self, y: f64) -> Option<&RuntimeWorkspaceData> {
        let distance = |ws: &RuntimeWorkspaceData| (self.workspace_center_y(ws) - y).abs();
        self.workspaces.iter().min_by(|a, b| distance(a).total_cmp(&distance(b)))
    }

    fn workspace_origin(&self, ws: &RuntimeWorkspaceData) -> CGPoint {
        self.region(ws.workspace_id).map_or(CGPoint::ZERO, |r| r.origin)
    }

    fn workspace_center_y(&self, ws: &RuntimeWorkspaceData) -> f64 {
        self.workspace_origin(ws).y + self.workspace_height / 2.
    }

    fn workspace_center_x(&self, ws: &RuntimeWorkspaceData, zoom: f64) -> f64 {
        let focus_x = ws.focused_window.and_then(|id| self.window(id)).map(|w| w.world.mid().x);
        let bounds = self.region(ws.workspace_id).and_then(|r| r.bounds);
        match self.window_layout {
            OverviewWindowLayout::Spread => {
                bounds.map(|row| row_center_x(row, focus_x, self.bounds.size.width / zoom))
            }
            OverviewWindowLayout::Actual => focus_x.filter(|_| ws.layout_mode == "scrolling"),
        }
        .unwrap_or(self.info.frame.size.width / 2.)
    }

    fn reconcile(&mut self, reset_scroll: Option<VirtualWorkspaceId>) {
        self.regions.retain(|r| {
            let keep = self.workspaces.iter().any(|ws| ws.workspace_id == r.id);
            if !keep {
                r.label.removeFromSuperlayer();
            }
            keep
        });
        for ws in &self.workspaces {
            let region = self.regions.iter_mut().find(|r| r.id == ws.workspace_id);
            if region.is_some() && reset_scroll != Some(ws.workspace_id) {
                continue;
            }
            let x = workspace_offset(ws, &self.info, self.window_layout);
            if let Some(region) = region {
                region.origin.x = x;
                continue;
            }
            let y = (0..)
                .map(|slot| f64::from(slot) * (self.workspace_height + 120.))
                .find(|y| !self.regions.iter().any(|r| r.origin.y == *y))
                .unwrap();
            let origin = CGPoint::new(x, y);
            let region = WorkspaceRegion::new(ws.workspace_id, origin, &self.root, self.scale);
            self.regions.push(region);
        }
        let mut old = std::mem::take(&mut self.windows);
        let previous_order: Vec<_> = old.iter().map(|w| (w.data.id, w.data.info.sys_id)).collect();
        // Map each workspace's real unparked geometry by a stable translation, never a layout.
        for ws in &self.workspaces {
            // Native viewport scrolling is a shared translation. Preserve a
            // stable tiled anchor while real topology/size edits move its neighbors.
            let anchor = old
                .iter()
                .filter(|w| {
                    ws.layout_mode == "scrolling"
                        && reset_scroll != Some(ws.workspace_id)
                        && w.workspace == ws.workspace_id
                        && !w.data.is_floating
                })
                .find_map(|w| {
                    let data = ws.windows.iter().find(|data| {
                        data.id == w.data.id
                            && !data.is_floating
                            && data.layout_position == w.data.layout_position
                    })?;
                    let native = data.layout_frame?.origin;
                    Some(CGPoint::new(
                        w.world.origin.x - native.x,
                        w.world.origin.y - native.y,
                    ))
                });
            let row = self.workspace_origin(ws);
            let origin = anchor.unwrap_or_else(|| window_origin(ws, row, self.workspace_height));
            let layout = self.window_layout;
            let frames = layout_workspace_windows(ws, layout, origin, row.y, self.row_size());
            for (data, world) in ws.windows.iter().zip(frames) {
                let data = data.clone();
                let w = if let Some(i) = old.iter().position(|w| w.data.id == data.id) {
                    let mut w = old.remove(i);
                    w.data = data;
                    w.workspace = ws.workspace_id;
                    w.workspace_index = ws.index;
                    w.world = world;
                    w.exit = None;
                    w
                } else {
                    SceneWindow::new(data, ws, world, self.scale)
                };
                self.windows.push(w);
            }
        }
        for w in old {
            w.shadow.removeFromSuperlayer();
        }
        let known = |w: &SceneWindow| previous_order.contains(&(w.data.id, w.data.info.sys_id));
        if previous_order.len() != self.windows.len() || !self.windows.iter().all(known) {
            let order = stacking_order();
            self.windows.sort_by_key(|w| {
                let depth = order.iter().position(|id| Some(*id) == w.data.info.sys_id);
                Reverse(depth.unwrap_or(usize::MAX))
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
                region.drops.action_override =
                    (ws.layout_mode == "stack").then_some(WindowDropAction::Swap);
                let tiled = self.windows.iter().filter(|w| !w.data.is_floating);
                region.drops.targets.clear();
                region.drops.targets.extend(tiled.filter(|w| w.workspace == region.id).map(|w| {
                    DragSceneTarget {
                        window: w.data.id,
                        space: ws.space,
                        frame: w.world,
                    }
                }));
            }
        }
        self.update_stacking(self.selection.window, false);
        self.invalidate_scene();
    }

    fn desktop_camera(&self) -> Camera {
        let Some(ws) = self.workspaces.iter().find(|ws| ws.is_active) else {
            return Camera::desktop(CGPoint::ZERO);
        };
        let anchor = ws
            .focused_window
            .and_then(|id| self.window(id))
            .or_else(|| self.windows.iter().find(|w| w.workspace == ws.workspace_id));
        self.landing_camera(ws, anchor.map(|w| (w, w.data.info.frame)))
    }

    /// The unscaled camera that shows `ws` as its desktop. Actual positions can be scrolled away
    /// from the real ones, so there the camera holds the `anchor` window at its native frame.
    fn landing_camera(
        &self,
        ws: &RuntimeWorkspaceData,
        anchor: Option<(&SceneWindow, CGRect)>,
    ) -> Camera {
        let display = self.bounds.origin;
        match anchor.filter(|_| self.window_layout == OverviewWindowLayout::Actual) {
            Some((w, frame)) => Camera::desktop(CGPoint::new(
                w.world.origin.x - frame.origin.x + display.x,
                w.world.origin.y - frame.origin.y + display.y,
            )),
            None => self.workspace_desktop_camera(ws),
        }
    }

    fn workspace_desktop_camera(&self, ws: &RuntimeWorkspaceData) -> Camera {
        let row = self.workspace_origin(ws);
        workspace_desktop_camera(ws, row, self.workspace_height, self.bounds.origin)
    }

    /// The spread workspace that `desktop` shows, whose windows must return to their real places.
    fn spread_workspace(&self, desktop: Camera) -> Option<VirtualWorkspaceId> {
        let spread = self.window_layout == OverviewWindowLayout::Spread;
        let mut workspaces = self.workspaces.iter().filter(|_| spread);
        let ws = workspaces.find(|ws| self.workspace_desktop_camera(ws) == desktop)?;
        Some(ws.workspace_id)
    }

    fn default_camera(&self) -> Camera {
        let ws = self.active_workspace();
        match self.initial_zoom {
            OverviewInitialZoom::FitWorkspace => self.fit(Some(ws)),
            OverviewInitialZoom::FitAllWorkspaces => self.fit(None),
            OverviewInitialZoom::Zoom(zoom) => self.workspace_camera(ws, zoom),
        }
    }

    fn workspace_camera(&self, ws: &RuntimeWorkspaceData, zoom: f64) -> Camera {
        let zoom = zoom.clamp(OVERVIEW_MIN_ZOOM, OVERVIEW_MAX_ZOOM);
        let center = CGPoint::new(self.workspace_center_x(ws, zoom), self.workspace_center_y(ws));
        Camera::centered(center, zoom, self.bounds.size)
    }

    /// Fits `ws`, or every workspace.
    fn fit(&self, ws: Option<&RuntimeWorkspaceData>) -> Camera {
        let regions = self.regions.iter().filter(|r| ws.is_none_or(|ws| ws.workspace_id == r.id));
        let frame = regions.map(|r| self.region_frame(r)).reduce(union);
        Camera::fit(frame.unwrap_or(size_rect(self.row_size())), self.bounds.size)
    }

    fn row_size(&self) -> CGSize { CGSize::new(self.info.frame.size.width, self.workspace_height) }

    /// The world area a workspace's windows occupy, or its whole desktop when empty.
    fn region_frame(&self, region: &WorkspaceRegion) -> CGRect {
        region.bounds.unwrap_or(CGRect::new(region.origin, self.row_size()))
    }

    fn invalidate_scene(&mut self) {
        self.applied = None;
        self.policy_dirty = true;
    }

    /// Shows the settled Overview without an opening transition.
    fn present(&mut self) {
        self.set_spread_progress(1.);
        self.background.layer().setOpacity(1.);
        self.apply_camera(1.);
    }

    fn apply_camera(&mut self, decorations: f32) {
        let submitting = self.motion.as_ref().is_some_and(|motion| !motion.submitted);
        let camera = self.motion.as_ref().map_or(self.camera, |motion| motion.to);
        if self.applied == Some((camera, decorations)) && !self.policy_dirty && !submitting {
            return;
        }
        let previous = self.applied.replace((camera, decorations));
        let zoom = camera.zoom;
        let geometry = previous.is_none();
        let zoom_changed = previous.is_none_or(|(camera, _)| camera.zoom != zoom);
        let opacity_changed = previous.is_none_or(|(_, opacity)| opacity != decorations);
        let key = ns_string!("camera");
        if let Some(motion) = self.motion.as_mut().filter(|motion| !motion.submitted) {
            motion.submitted = true;
            motion.start = Instant::now();
            let (from, to) = (motion.from.transform(), motion.to.transform());
            let animation = transform_animation(from, to, motion.duration, motion.curve);
            if animation.respondsToSelector(sel!(setPreferredFrameRateRange:)) {
                let rate = self.refresh_rate;
                let range = CAFrameRateRange::new(30_f32.min(rate), rate, rate);
                animation.setPreferredFrameRateRange(range);
            }
            let completion = CameraCompletion::new(motion.completed.clone(), self.wake.clone());
            animation.setDelegate(Some(ProtocolObject::from_ref(&*completion)));
            self.pictures.setPosition(CGPoint::ZERO);
            self.pictures.setTransform(to);
            self.pictures.addAnimation_forKey(&animation, Some(key));
            self.clock.set_paused(true);
        } else if self.motion.is_none() {
            self.pictures.removeAnimationForKey(key);
            self.pictures.setPosition(CGPoint::ZERO);
            self.pictures.setTransform(camera.transform());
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
        let factor = (zoom / DEFAULT_OVERVIEW_ZOOM).sqrt().clamp(0.75, 1.1);
        let viewport = self.viewport();
        for region in &self.regions {
            let bounds = self.region_frame(region);
            let group = camera.frame(bounds);
            let visible =
                intersects(group, viewport) && group.max().y >= self.safe_top + 44. * factor;
            let was_visible = !region.label.isHidden() && region.label.opacity() > 0.;
            let leaving = was_visible
                && self
                    .motion
                    .as_ref()
                    .is_some_and(|motion| intersects(motion.from.frame(bounds), viewport));
            let hidden = !visible && !leaving;
            if !hidden {
                let width = region.label.bounds().size.width * factor;
                let x = group.origin.x.max(12.).min((viewport.size.width - width - 12.).max(12.));
                let y = (group.origin.y - 38. * factor).max(self.safe_top + 12.);
                let position = CGPoint::new(x, y);
                if submitting || !was_visible || self.motion.is_none() {
                    let motion = self.motion.as_ref().filter(|_| submitting);
                    place_workspace_label(&region.label, position, motion);
                } else {
                    region.label.setPosition(position);
                }
                if zoom_changed || !was_visible {
                    region.label.setTransform(CATransform3D::new_scale(factor, factor, 1.));
                }
            }
            if region.label.isHidden() != hidden {
                region.label.setHidden(hidden);
            }
            if opacity_changed {
                decoration_fade(&region.label, false, decorations, self.decoration_duration);
            }
        }
        for w in &mut self.windows {
            if geometry {
                w.apply_geometry();
            }
            let to = camera.frame(w.exit.unwrap_or(w.world));
            let swept =
                self.motion.as_ref().map_or(to, |motion| union(motion.from.frame(w.world), to));
            // A gliding window can start on screen even when its row does not.
            let gliding = self.motion.is_some()
                && unsafe { w.shadow.animationForKey(ns_string!("exit")) }.is_some();
            let hidden =
                !(gliding || intersects(swept, viewport)) || self.dragged == Some(w.data.id);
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
        }
        self.update_focus_ring(decorations);
        self.update_percentage();
        if opacity_changed {
            decoration_fade(&self.controls, false, decorations, self.decoration_duration);
        }
    }

    fn update_percentage(&mut self) {
        let Some((camera, _)) = self.applied.filter(|_| !self.controls.isHidden()) else {
            return;
        };
        let percent = (camera.zoom * 100.).round() as i32;
        if percent != self.last_percentage {
            set_text(&self.percentage, &format!("{percent}%"));
            self.last_percentage = percent;
        }
    }

    fn update_focus_ring(&self, opacity: f32) {
        let selected = self.selection.window.and_then(|id| self.window(id));
        let visible = self.active && self.dragged != self.selection.window && selected.is_some();
        self.focus_ring.setHidden(!visible);
        if let Some(w) = selected {
            let zoom = self.applied.map_or(self.camera, |(camera, _)| camera).zoom;
            self.focus_ring.setFrame(w.exit.unwrap_or(w.world));
            self.focus_ring.setBorderWidth(2.5 / zoom);
        }
        if self.focus_ring.opacity() != opacity {
            decoration_fade(&self.focus_ring, false, opacity, self.decoration_duration);
        }
    }

    /// Moves window layers to the real frames `target` lands on, without touching the scene: the
    /// reactor's `frames`, or else where a spread workspace's windows already belong.
    fn restack_desktop(&mut self, target: Camera, frames: &[(WindowId, CGRect)], duration: f64) {
        let spread = self.spread_workspace(target);
        // Windows keep pace with the camera.
        let curve = self.motion.as_ref().map_or(MotionCurve::SMOOTH, |motion| motion.curve);
        for w in &mut self.windows {
            let native = (spread == Some(w.workspace)).then(|| native_frame(&w.data));
            let prepared = frames.iter().find(|(id, _)| *id == w.data.id).map(|(_, frame)| *frame);
            if let Some(frame) = prepared.or(native) {
                let to = target.world_frame(frame, self.bounds.origin);
                if w.exit.unwrap_or(w.world) != to {
                    w.glide(Some(to), duration, curve);
                }
            }
        }
    }

    /// Fans a spread workspace out from the real desktop (0) to its row (1).
    fn set_spread_progress(&mut self, progress: f64) {
        let Some(id) = self.spread_workspace(self.desktop) else {
            return;
        };
        self.focus_ring.removeAnimationForKey(ns_string!("exit"));
        for w in self.windows.iter_mut().filter(|w| w.workspace == id) {
            let real = self.desktop.world_frame(native_frame(&w.data), self.bounds.origin);
            w.place((progress < 1.).then(|| mix_rect(real, w.world, progress.max(0.))));
        }
    }

    /// Returns every displaced window to the scene from wherever it is presented.
    fn animate_spread_to_row(&mut self, duration: f64, curve: MotionCurve) {
        for w in self.windows.iter_mut().filter(|w| w.exit.is_some()) {
            let animation = w.glide(None, duration, curve);
            if self.selection.window == Some(w.data.id) {
                self.focus_ring.addAnimation_forKey(&animation, Some(ns_string!("exit")));
            }
        }
    }

    fn request_camera_frame(&mut self) {
        self.camera_input = Instant::now();
        self.clock
            .set_paused(self.motion.as_ref().is_some_and(|motion| motion.submitted));
    }

    /// Moves to `to` along `curve`, or by default carries over the current motion's speed.
    fn animate(&mut self, to: Camera, duration: f64, curve: Option<MotionCurve>) {
        let now = Instant::now();
        let delta = |from: Camera, to: Camera| {
            let (a, b) = (from.transform(), to.transform());
            [b.m11 - a.m11, b.m41 - a.m41, b.m42 - a.m42]
        };
        let velocity = self.motion.as_ref().map(|motion| {
            let speed = motion.curve.slope(motion.progress(now)) / motion.duration;
            delta(motion.from, motion.to).map(|d| d * speed)
        });
        self.sample(now);
        let retarget = velocity.map_or(MotionCurve::ENTER, |velocity| {
            let delta = delta(self.camera, to);
            let distance = delta.iter().map(|v| v * v).sum::<f64>();
            let speed = velocity.iter().zip(delta).map(|(v, d)| v * d).sum::<f64>();
            let slope = if distance > 1e-9 {
                speed * duration / distance
            } else {
                0.
            };
            // A scalar transform animation cannot preserve sideways velocity.
            // Projection preserves forward speed; clamping prevents overshoot.
            MotionCurve(slope.clamp(0., 3.))
        });
        self.pictures.removeAnimationForKey(ns_string!("camera"));
        self.pictures.setTransform(self.camera.transform());
        let duration = duration.max(0.001);
        self.motion = Some(Motion::new(
            self.camera,
            to,
            now,
            duration,
            curve.unwrap_or(retarget),
        ));
        self.request_camera_frame();
    }

    fn sample(&mut self, now: Instant) {
        if let Some(motion) = &self.motion {
            let (camera, done) = motion.sample(now);
            self.camera = unsafe { self.pictures.presentationLayer() }
                .filter(|_| motion.submitted)
                .map_or(camera, |layer| {
                    let t = layer.transform();
                    let position = CGPoint::new(-t.m41 / t.m11, -t.m42 / t.m11);
                    Camera { position, zoom: t.m11 }
                });
            if motion.is_completed()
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
        TOOLBAR.iter().position(|(_, _, end, _)| local.x - frame.origin.x < *end)
    }

    fn workspace_label_at(&self, local: CGPoint) -> Option<usize> {
        let region = self
            .regions
            .iter()
            .find(|r| !r.label.isHidden() && contains(r.label.frame(), local))?;
        self.workspaces.iter().position(|ws| ws.workspace_id == region.id)
    }

    fn chrome_contains(&self, local: CGPoint) -> bool {
        self.toolbar_item_at(local).is_some() || self.workspace_label_at(local).is_some()
    }

    /// Keep capture inventory stable while focus changes the visible stacking order.
    fn update_stacking(&mut self, selected: Option<WindowId>, raise_floating: bool) {
        for w in &mut self.windows {
            let ws = self.workspaces.iter().find(|ws| ws.workspace_id == w.workspace);
            let focused = ws.and_then(|ws| {
                selected
                    .filter(|id| ws.windows.iter().any(|w| w.id == *id))
                    .or(ws.focused_window)
            });
            let focused = focused == Some(w.data.id);
            let rank = stacking_rank(w.data.is_floating, focused, raise_floating);
            if w.rank != rank {
                w.rank = rank;
                w.shadow.setZPosition(f64::from(rank) * 0.5);
            }
        }
        // Drag targeting uses front-to-back order, just like pointer picking.
        for region in &mut self.regions {
            region.drops.targets.sort_by_cached_key(|t| {
                let index = self.windows.iter().position(|w| w.data.id == t.window);
                Reverse(index.map(|index| (self.windows[index].rank, index)))
            });
        }
    }

    fn hit(&self, p: CGPoint) -> Option<&SceneWindow> {
        window_at(&self.windows, self.camera.unproject(self.local(p)))
    }

    /// How hard a drag at `point` pushes the camera past the top (-1) or bottom (1) edge.
    fn edge_velocity(&self, point: CGPoint) -> f64 {
        const EDGE: f64 = 64.;
        let y = self.local(point).y;
        if !contains(self.bounds, point) {
            0.
        } else if y < EDGE {
            -((EDGE - y) / EDGE).clamp(0., 1.)
        } else {
            ((y - self.bounds.size.height + EDGE) / EDGE).clamp(0., 1.)
        }
    }

    fn import_frames(&mut self, pump: bool) {
        let Some(captures) = &mut self.captures else { return };
        if pump && let Err(error) = captures.pump() {
            tracing::warn!(?error, "Spatial capture update failed");
        }
        for w in &mut self.windows {
            if let Some(frame) = w.captured_frame(captures) {
                w.set_frame(&frame);
            }
        }
    }

    fn warm_preview_sizes(&self, camera: Camera) -> impl Iterator<Item = WarmPreviewSize> + '_ {
        let desktop = self.desktop_camera();
        let spread = self.spread_workspace(desktop);
        let viewport = self.bounds.size;
        self.windows.iter().filter_map(move |w| {
            let window_id = w.data.info.sys_id?.as_u32();
            let start = if spread == Some(w.workspace) {
                CGRect::new(self.local(native_frame(&w.data).origin), w.world.size)
            } else {
                desktop.frame(w.world)
            };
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

    fn update_sources_at(&mut self, immediate: bool, camera: Camera) {
        if !self.policy_dirty && !immediate {
            return;
        }
        let viewport = self.viewport();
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
        let selected = self.selection.window;
        let visible = |w: &SceneWindow| {
            intersects(camera.frame(w.world), viewport) || self.dragged == Some(w.data.id)
        };
        let weight = |w: &SceneWindow| match visible(w) {
            true if selected == Some(w.data.id) => 4.,
            true => 2.,
            false => 1.,
        };
        let total_weight = captured.clone().map(|(w, _)| weight(w)).sum::<f64>();
        self.sources.clear();
        for (w, window_id) in captured {
            let visible = visible(w);
            let important = selected == Some(w.data.id);
            let zoom = self
                .motion
                .as_ref()
                .filter(|m| intersects(m.to.frame(w.world), viewport))
                .map_or(camera.zoom, |m| m.to.zoom.max(camera.zoom))
                .min(if visible { 1. } else { OFFSCREEN_PREVIEW_ZOOM });
            let size = [w.world.size.width, w.world.size.height]
                .map(|length| (length * zoom * self.scale).ceil().max(1.));
            let pixels = (self.capture_pixels as f64 * weight(w) / total_weight)
                .min(if important { 2_000_000. } else { 900_000. })
                .max(1.);
            let shrink = (pixels / (size[0] * size[1])).sqrt().min(1.);
            let [width, height] = size.map(|length| (length * shrink).floor().max(1.) as usize);
            let (mode, priority) = match visible {
                true if important => (CaptureMode::Live, 3),
                true => (CaptureMode::Live, 1),
                false => (CaptureMode::Snapshot, -1),
            };
            self.sources.push(PreviewSource {
                window_id,
                process_id: w.data.id.pid,
                mode,
                resolution: CaptureResolution::Thumbnail { width, height },
                priority,
                frame_interval: Duration::from_secs_f64(match important {
                    true if camera.zoom >= 0.75 => 1. / 30.,
                    true => 1. / 15.,
                    false => 1. / 5.,
                }),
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
    unsafe { background.layer().setContentsGravity(kCAGravityResize) };
    background.set_desktop_frame(frame);
}

// Keep one capture per connected display and mode across overview sessions.
#[derive(Default)]
pub(crate) struct DesktopBackgrounds {
    entries: Vec<DesktopBackground>,
    displays: Vec<(u32, CGSize, f64, Option<SpaceId>)>,
    appearance: Option<Retained<NSString>>,
    generation: u64,
}

struct DesktopBackground {
    display_id: u32,
    size: CGSize,
    scale: f64,
    wallpaper: Option<Retained<NSURL>>,
    generation: u64,
    snapshot: Option<DesktopSnapshot>,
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
            match DesktopSnapshot::new(display_id, 0.5, move || {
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

struct CachedCaptures {
    info: ScreenInfo,
    bounds: CGRect,
    scale: f64,
    session: PreviewCaptureSession,
    dirty: Arc<AtomicBool>,
}

/// Parked captures only. Every opening derives its own geometry and camera.
#[derive(Default)]
pub(crate) struct PreviewCache(Vec<CachedCaptures>);
impl PreviewCache {
    pub(crate) fn retain_displays(&mut self, screens: &[ScreenInfo]) {
        self.0.retain(|CachedCaptures { info, .. }| {
            screens.iter().any(|screen| {
                screen.id == info.id
                    && screen.display_uuid == info.display_uuid
                    && screen.space == info.space
                    && screen.backing_scale == info.backing_scale
                    && screen.frame == info.frame
            })
        });
    }

    fn take(
        &mut self,
        info: &ScreenInfo,
        bounds: CGRect,
        scale: f64,
    ) -> Option<(PreviewCaptureSession, Arc<AtomicBool>)> {
        let i = self.0.iter().position(|c| c.info.display_uuid == info.display_uuid)?;
        let c = self.0.swap_remove(i);
        ((c.info.id, c.info.space, c.bounds, c.scale) == (info.id, info.space, bounds, scale))
            .then_some((c.session, c.dirty))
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
    canvas: Option<PreviewLayer>,
    badge: Retained<CALayer>,
    overlay: Retained<CALayer>,
    point: CGPoint,
    last_tick: Instant,
    indicator: Retained<CALayer>,
}

impl Drag {
    fn new(display: usize, d: &DisplayOverview, w: &SceneWindow, point: CGPoint) -> Self {
        let overlay = layer(d.viewport(), d.scale);
        overlay.setZPosition(4.);
        let indicator = layer(CGRect::ZERO, d.scale);
        indicator.setZPosition(3.);
        indicator.setBorderWidth(1.5);
        indicator.setBorderColor(Some(&color(1., 1., 1., 0.55)));
        indicator.setBackgroundColor(Some(&color(1., 1., 1., 0.05)));
        indicator.setHidden(true);
        let name = w.data.app_name.as_deref().unwrap_or("Window");
        Self {
            window: w.data.id,
            display,
            start: point,
            anchor: d.camera.unproject(d.local(point)),
            original: w.world,
            moved: false,
            pending: false,
            destination: display,
            canvas: None,
            badge: window_badge(name, w.icon_image.as_deref(), d.scale).0,
            overlay,
            point,
            last_tick: Instant::now(),
            indicator,
        }
    }

    /// The dragged window's frame in the space where `scale` applies and the pointer is `p`.
    fn frame_at(&self, p: CGPoint, scale: f64) -> CGRect {
        rect(
            p.x - (self.anchor.x - self.original.origin.x) * scale,
            p.y - (self.anchor.y - self.original.origin.y) * scale,
            self.original.size.width * scale,
            self.original.size.height * scale,
        )
    }

    fn captured_frame(&self, source: &DisplayOverview) -> Option<PreviewSurfaceFrame> {
        source.window(self.window)?.captured_frame(source.captures.as_ref()?)
    }

    fn update_preview(&mut self, source: &DisplayOverview) {
        if let Some(frame) = self.captured_frame(source)
            && let Some(canvas) = &mut self.canvas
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
            d.set_spread_progress(self.progress);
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
    fn presented(&self) -> bool { matches!(self, Self::Entering | Self::Overview) }

    fn exiting(&self) -> bool { matches!(self, Self::Exiting { .. }) }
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
    drag: Option<Drag>,
    pending_drop: Option<(Drag, Option<PreviewSurfaceFrame>)>,
    pressed: Option<(CGPoint, Camera)>,
    drop: Option<OverviewDrop>,
    phase: Phase,
    exit: Option<ExitScene>,
    reveal: Option<Instant>,
    settings: MissionControlSettings,
    shared: bool,
    duration: f64,
    fade_duration: f64,
    wake: Sender,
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
    space: Option<SpaceId>,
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
        mut cache: Option<&mut PreviewCache>,
        wake: Sender,
    ) -> Option<Self> {
        let construction_start = Instant::now();
        let _tx = LayerTransaction::disabled();
        let mut displays = Vec::new();
        let mut active = 0;
        for d in reactor.query_displays() {
            if (shared && !d.is_active_context) || d.info.space.is_none() || !d.is_visible_space {
                continue;
            }
            let space = d.info.space;
            let mut workspaces = reactor.query_workspaces(if shared { None } else { space });
            filter_workspaces(&mut workspaces, space, shared, settings.show_empty_workspaces);
            if workspaces.is_empty() {
                continue;
            }
            let wallpaper = backgrounds.image(d.info.id.as_u32());
            let cache = cache.as_deref_mut();
            if let Some(view) =
                DisplayOverview::new(d.info, workspaces, mtm, settings, wallpaper, cache, &wake)
            {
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
        let duration = settings.fade_duration_ms.max(1.) / 1000.;
        (!displays.is_empty()).then(|| Self {
            displays,
            active,
            drag: None,
            pending_drop: None,
            pressed: None,
            drop: None,
            phase: Phase::Waiting(Instant::now(), None),
            exit: None,
            reveal: None,
            settings: settings.clone(),
            shared,
            duration,
            fade_duration: if settings.fade_enabled { duration } else { 0. },
            wake,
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

    pub(crate) fn start_previews(&mut self, gesture: Option<(u64, Control)>) {
        let swipe = gesture.is_some();
        let _tx = LayerTransaction::disabled().flush_on_commit();
        self.activate_display(self.active);
        self.share_capture_pixels();
        for d in &mut self.displays {
            if !swipe && d.captures.is_none() {
                d.camera = d.home;
                d.present();
            }
        }
        // Cached IOSurfaces are already presentable. Submit the warm opening
        // before source inventory changes can initialize or resize captures.
        drop(_tx);
        if let Some((session, control)) = gesture {
            self.begin_gesture(session, true, control);
        } else {
            self.pump_previews();
        }
        for d in &mut self.displays {
            d.update_sources_at(true, d.home);
        }
        if !swipe && self.displays.iter().all(|d| d.captures.is_none() || d.windows.is_empty()) {
            self.phase = Phase::Overview;
            self.displays.iter_mut().for_each(DisplayOverview::present);
        }
    }

    fn share_capture_pixels(&mut self) {
        let pixels = CAPTURE_PIXELS / self.displays.len().max(1);
        for d in &mut self.displays {
            d.capture_pixels = pixels;
        }
    }

    pub fn begin_gesture(&mut self, session: u64, opening: bool, control: Control) {
        let _tx = LayerTransaction::disabled().flush_on_commit();
        let now = Instant::now();
        let settled = matches!(self.phase, Phase::Overview);
        let exiting = self.phase.exiting();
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
            self.interrupt(false);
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
            let target = if overview { d.home } else { d.desktop };
            d.animate(target, duration, Some(MotionCurve(slope)));
            if overview {
                d.animate_spread_to_row(duration, MotionCurve(slope));
                decoration_fade(d.background.layer(), false, 1., duration.min(0.12));
            } else {
                d.restack_desktop(target, &[], duration);
                if progress < 0.12 {
                    // The wallpaper is still translucent; do not snap it away on dismiss.
                    decoration_fade(d.background.layer(), false, 0., duration);
                }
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
            d.clock.set_paused(true);
            if let Err(error) = d._window.order_out() {
                tracing::warn!(?error, "Failed to hide overview host");
            }
        }
        let PreviewCache(cache) = cache.get_or_insert_default();
        cache.clear();
        for d in &mut self.displays {
            if let Some(mut session) = d.captures.take() {
                tracing::debug!(display = %d.info.display_uuid, stats = ?session.stats(), "Spatial overview closed");
                // Size parked textures for the camera the next opening lands on.
                session.park(d.warm_preview_sizes(d.default_camera()));
                cache.push(CachedCaptures {
                    info: d.info.clone(),
                    bounds: d.bounds,
                    scale: d.scale,
                    session,
                    dirty: d.capture_dirty.clone(),
                });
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
        // Workspace activation changes the live model behind us. Keep the visible
        // scene stable until the handoff; topology changes must still tear down hosts.
        if self.phase.exiting() && same_displays {
            return;
        }
        let active_uuid = self.displays.get(self.active).map(|d| d.info.display_uuid.clone());
        let (shared, show_empty) = (self.shared, self.settings.show_empty_workspaces);
        let hosts = || {
            topology.iter().filter(|s| {
                s.is_visible_space
                    && s.info.space.is_some()
                    && (!shared || Some(&s.info.display_uuid) == active_uuid.as_ref())
            })
        };
        if moved.is_none()
            && hosts().count() == self.displays.len()
            && same_displays
            && self.displays.iter().all(|d| {
                let mut incoming = catalog.iter().filter(|w| {
                    (shared || Some(w.space) == d.info.space)
                        && (show_empty || !w.windows.is_empty())
                });
                d.workspaces.iter().all(|a| {
                    incoming
                        .next()
                        .is_some_and(|b| same_workspace_scene(a, b, shared, d.info.space))
                }) && incoming.next().is_none()
            })
        {
            return;
        }
        let workspaces_for = |space| {
            let mut workspaces =
                catalog.iter().filter(|w| shared || Some(w.space) == space).cloned().collect();
            filter_workspaces(&mut workspaces, space, shared, show_empty);
            workspaces
        };
        let _tx = LayerTransaction::disabled().flush_on_commit();
        let completed = self.pending_drop.take_if(|(drag, _)| Some(drag.window) == moved);
        let completed = completed.and_then(|(drag, frame)| {
            let id = drag.window;
            self.clear_drag(drag);
            Some((id, frame?))
        });
        if !same_displays {
            self.pressed = None;
            self.cancel_drag();
            if let Some((drag, _)) = self.pending_drop.take() {
                self.end_drag(drag);
            }
            self.displays.retain(matches_display);
        }
        for native in hosts() {
            if self.displays.iter().any(|d| d.info.id == native.info.id) {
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
                &self.settings,
                backgrounds.image(native.info.id.as_u32()),
                None,
                &self.wake,
            ) {
                d.camera = d.home;
                d.present();
                self.displays.push(d);
                same_displays = false;
            }
        }
        self.share_capture_pixels();
        for d in &mut self.displays {
            d.workspaces = workspaces_for(d.info.space);
            let empty = d.windows.is_empty();
            let holds_moved =
                |ws: &&RuntimeWorkspaceData| ws.windows.iter().any(|w| Some(w.id) == moved);
            d.reconcile(d.workspaces.iter().find(holds_moved).map(|ws| ws.workspace_id));
            if let Some(w) = d.selection.window.and_then(|id| d.window(id)) {
                d.selection.workspace = w.workspace_index;
            } else if let Some(ws) = d
                .selected_workspace()
                .map(|index| &d.workspaces[index])
                .or_else(|| d.workspaces.iter().find(|ws| ws.is_active))
                .or(d.workspaces.first())
            {
                d.selection = Selection::workspace(ws);
            }
            d.update_stacking(d.selection.window, false);
            let scrubbing = matches!(self.phase, Phase::Scrubbing(_));
            // Keep an interrupted exit's destination across workspace-only refreshes.
            if !scrubbing || !same_displays {
                d.desktop = d.desktop_camera();
            }
            if scrubbing {
                continue;
            }
            if matches!(self.phase, Phase::Waiting(..)) {
                d.set_spread_progress(0.);
            }
            if empty && !d.windows.is_empty() {
                d.home = d.default_camera();
                d.animate(d.home, self.duration, None);
            }
            d.apply_camera(f32::from(self.phase.presented()));
            d.update_sources_at(true, d.camera);
        }
        if self.drag.as_ref().is_some_and(|drag| {
            self.displays[drag.display].window(drag.window).is_none()
                || self.displays.iter().any(|d| d.workspaces.is_empty())
        }) {
            self.cancel_drag();
        }
        if let Some((id, frame)) = completed {
            let windows = self.displays.iter_mut().flat_map(|d| &mut d.windows);
            windows.filter(|w| w.data.id == id).for_each(|w| w.set_frame(&frame));
        }
        self.displays.retain(|d| !d.workspaces.is_empty());
        self.active = self
            .displays
            .iter()
            .position(|d| Some(&d.info.display_uuid) == active_uuid.as_ref())
            .unwrap_or(0);
        if self.displays.is_empty() {
            return;
        }
        self.activate_display(self.active);
        if let Phase::Scrubbing(scrub) = &self.phase {
            scrub.apply(&mut self.displays);
        }
    }

    pub(crate) fn needs_handoff(&self) -> bool {
        !matches!(self.phase, Phase::Waiting(..))
            && self.displays.get(self.active).is_some_and(|d| {
                d.captures.is_some()
                    && d.windows.iter().any(|w| w.preview.has_frame() && d.on_screen(w))
            })
    }

    fn activate(&mut self, dismiss: bool) -> Option<OverviewAction> {
        let d = &mut self.displays[self.active];
        let selected = d.selection.window;
        let chosen = selected.and_then(|id| d.window(id));
        let workspace = d.selected_workspace().map(|index| &d.workspaces[index]);
        let target = workspace
            .filter(|ws| !dismiss && d.is_local(ws))
            .map(|ws| d.landing_camera(ws, chosen.map(|w| (w, native_frame(&w.data)))));
        let action = chosen
            .map(|w| w.workspace)
            .or(workspace.map(|ws| ws.workspace_id))
            .filter(|_| !dismiss)
            .map(|workspace| OverviewAction::Activate {
                display: d.info.display_uuid.clone(),
                workspace,
                window: chosen.map(|w| w.data.id),
            });
        if self.phase.presented() {
            d.home = d.motion.as_ref().map_or(d.camera, |m| m.to);
        }
        if !self.needs_handoff() {
            return action.or(Some(OverviewAction::Dismiss));
        }
        let dismiss = action.is_none();
        self.begin_exit(selected.filter(|_| !dismiss), dismiss);
        let now = Instant::now();
        for d in &mut self.displays {
            d.sample(now);
            d.motion = None;
        }
        // Existing layout geometry gives immediate feedback. The reactor still
        // owns the destination and native reveal; its reply retargets from the
        // actual presentation transform rather than restarting at overview.
        self.animate_exit(target, &[], EXIT_MOTION);
        tracing::debug!(dismiss, "Overview close submitted");
        action
    }

    /// A dismissal needs no destination or focus from the reactor, so it starts `ready`.
    fn begin_exit(&mut self, window: Option<WindowId>, ready: bool) {
        self.reveal = None;
        self.pressed = None;
        for (index, d) in self.displays.iter_mut().enumerate() {
            // Dismiss restores desktop focus; activation preserves the chosen preview.
            d.update_stacking(window.filter(|_| index == self.active), true);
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
        match self.phase {
            Phase::Exiting { start, .. } => Some(start),
            _ => None,
        }
    }

    pub(crate) fn activation_target(&mut self, prepared: OverviewTarget) {
        let Phase::Exiting {
            window, start, target_ready, ..
        } = &mut self.phase
        else {
            return;
        };
        if *target_ready || *window != prepared.window || *start != prepared.stamp {
            return;
        }
        *target_ready = true;
        let chosen = prepared.frames.iter().find(|(id, _)| Some(*id) == prepared.window);
        *window = chosen.map(|(id, _)| *id);
        let _tx = LayerTransaction::disabled().flush_on_commit();
        let d = &self.displays[self.active];
        // Resolve one authoritative destination before submitting the close.
        let target = d.workspace(prepared.workspace).filter(|ws| d.is_local(ws)).map(|ws| {
            let anchor = chosen.and_then(|&(id, frame)| Some((d.window(id)?, frame)));
            d.landing_camera(ws, anchor)
        });
        let outgoing = d
            .windows
            .iter()
            .filter(|w| {
                w.workspace != prepared.workspace
                    && d.workspace(w.workspace).is_some_and(|ws| ws.is_active && d.is_local(ws))
            })
            .map(|w| w.data.id)
            .collect();
        let start = Instant::now();
        let elapsed = prepared.stamp.elapsed().as_secs_f64();
        let duration = (EXIT_MOTION - elapsed).max(0.12);
        tracing::debug!(
            geometry_wait_ms = elapsed * 1000.,
            remaining_ms = duration * 1000.,
            "Overview close geometry prepared"
        );
        self.animate_exit(target, &prepared.frames, duration);
        self.exit = Some(ExitScene {
            target: prepared,
            outgoing,
            start,
            duration,
        });
    }

    /// Lands the active display on `target` with its windows at `frames`. Every other display,
    /// or all of them without a target, returns to its desktop.
    fn animate_exit(
        &mut self,
        target: Option<Camera>,
        frames: &[(WindowId, CGRect)],
        duration: f64,
    ) {
        for (i, d) in self.displays.iter_mut().enumerate() {
            let target = target.filter(|_| i == self.active);
            let destination = target.unwrap_or_else(|| d.desktop_camera());
            // An unchanged authoritative destination should not stop and restart
            // an already running close (especially on uninvolved displays).
            if d.motion.as_ref().is_none_or(|motion| motion.to != destination) {
                let curve = d.motion.is_none().then_some(MotionCurve::SMOOTH);
                d.animate(destination, duration, curve);
            }
            let frames = target.map_or(&[][..], |_| frames);
            d.restack_desktop(destination, frames, duration);
            d.policy_dirty = true;
            d.decoration_duration = self.fade_duration.min(0.12);
            d.apply_camera(0.);
            d.focus_ring.setHidden(true);
        }
    }

    /// Stops every transition where it stands. Windows `glide` back to the scene, or snap to it
    /// so that picking matches what is shown.
    fn interrupt(&mut self, glide: bool) {
        if matches!(self.phase, Phase::Overview) && self.displays.iter().all(|d| d.motion.is_none())
        {
            return;
        }
        if self.phase.exiting() {
            self.wake.send(Event::RefreshCurrentWorkspace);
            for d in &mut self.displays {
                d.update_stacking(d.selection.window, false);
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
            if glide {
                d.animate_spread_to_row(self.duration, MotionCurve::ENTER);
            } else {
                d.focus_ring.removeAnimationForKey(ns_string!("exit"));
                d.windows.iter_mut().for_each(|w| w.place(None));
            }
            d.applied = None;
            decoration_fade(d.background.layer(), false, 1., 0.);
            d.apply_camera(1.);
        }
        self.phase = Phase::Overview;
    }

    fn select_workspace(&mut self, index: usize) {
        let d = &mut self.displays[self.active];
        let ws = &d.workspaces[index];
        let selection = Selection::workspace(ws);
        let target = d.workspace_camera(ws, d.camera.zoom);
        d.animate(target, self.duration, None);
        d.policy_dirty = true;
        self.change_selection(selection);
    }

    fn select(&mut self, id: WindowId) {
        let d = &mut self.displays[self.active];
        let Some(w) = d.window(id) else { return };
        let selection = Selection::window(w);
        let center = w.world.mid();
        if !contains(d.viewport(), d.camera.project(center)) {
            let target = Camera::centered(center, d.camera.zoom, d.bounds.size);
            d.animate(target, self.duration, None);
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
            camera.zoom_at(target.zoom / camera.zoom, d.viewport_center());
            camera
        });
    }

    fn zoom_at_pointer(&mut self, point: CGPoint, factor: f64) {
        self.activate_at(point);
        let d = &self.displays[self.active];
        let mut target = d.camera;
        target.zoom_at(factor, d.local(point));
        self.zoom_view(target, None);
    }

    fn move_cameras(
        &mut self,
        duration: Option<f64>,
        target: impl Fn(usize, &DisplayOverview) -> Camera,
    ) {
        for (i, d) in self.displays.iter_mut().enumerate() {
            let camera = target(i, d);
            if let Some(duration) = duration {
                d.animate(camera, duration, None);
            } else {
                d.camera = camera;
            }
            d.policy_dirty = true;
            d.request_camera_frame();
        }
    }

    fn zoom_step(&mut self, step: i8, center_on_selection: bool) {
        let d = &self.displays[self.active];
        let selected = d.selection.window.filter(|_| center_on_selection);
        let pivot = selected
            .and_then(|id| d.window(id))
            .map_or(d.viewport_center(), |w| d.camera.project(w.world.mid()));
        let mut target = d.camera;
        let factor = if step == 0 {
            1. / target.zoom
        } else {
            1.2_f64.powi(step.into())
        };
        target.zoom_at(factor, pivot);
        self.zoom_view(target, Some(0.18));
    }

    fn fit_workspace(&mut self) {
        let d = &self.displays[self.active];
        let target = d.fit(Some(&d.workspaces[d.selected_workspace().unwrap_or(0)]));
        self.zoom_view(target, Some(self.duration));
    }

    fn fit_all_workspaces(&mut self) { self.move_cameras(Some(self.duration), |_, d| d.fit(None)); }

    fn activate_at(&mut self, point: CGPoint) -> Option<usize> {
        let i = self.displays.iter().position(|d| contains(d.bounds, point))?;
        self.activate_display(i);
        Some(i)
    }

    fn activate_display(&mut self, index: usize) {
        self.active = index;
        for (i, d) in self.displays.iter_mut().enumerate() {
            d.active = i == index;
            let hide_toolbar = self.settings.hide_toolbar || !d.active;
            d.controls.setHidden(hide_toolbar);
            d.update_focus_ring(d.applied.map_or(0., |(_, opacity)| opacity));
            // A newly shown toolbar missed every zoom made while it was hidden.
            d.update_percentage();
            if hide_toolbar {
                d.help.setHidden(true);
                d.help_index = None;
            }
        }
    }

    fn change_selection(&mut self, selection: Selection) {
        let d = &mut self.displays[self.active];
        let changed = std::mem::replace(&mut d.selection, selection).window != selection.window;
        if changed {
            d.focus_ring.removeAnimationForKey(ns_string!("exit"));
        }
        for d in &mut self.displays {
            d.policy_dirty |= changed;
            d.update_stacking(d.selection.window, false);
            d.update_focus_ring(d.applied.map_or(0., |(_, opacity)| opacity));
        }
    }

    pub(crate) fn input(&mut self, input: Input) -> Option<OverviewAction> {
        if self.displays.is_empty() {
            return Some(OverviewAction::Dismiss);
        }
        let exiting = self.phase.exiting();
        let ignored = match input {
            Input::ZoomStep(_) | Input::FitWorkspace | Input::FitAllWorkspaces => {
                exiting
                    || self.pending_drop.is_some()
                    || self.drag.is_some()
                    || self.pressed.is_some()
            }
            // Releases and repeated activation keys belong to the closing gesture;
            // they must not interrupt the exit or restart its handoff deadline.
            Input::Move(_)
            | Input::PointerDown(_)
            | Input::PointerDrag(_)
            | Input::PointerUp(_)
            | Input::Click(_)
            | Input::Activate
            | Input::Dismiss
            | Input::EndPan(_) => exiting,
            _ => false,
        };
        let scrubbing = matches!(self.phase, Phase::Waiting(_, Some(_)) | Phase::Scrubbing(_));
        if ignored
            || (scrubbing && !matches!(input, Input::Move(_) | Input::Dismiss | Input::Activate))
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
        match input {
            Input::Dismiss if self.cancel_drag() => return None,
            Input::Dismiss => return self.activate(true),
            Input::Activate => return self.activate(false),
            Input::Zoom { .. } | Input::Magnify { .. } | Input::Scroll { .. } => {
                self.pressed = None;
                self.cancel_drag();
            }
            _ => {}
        }
        if !matches!(input, Input::Move(_)) {
            self.interrupt(false);
        }
        match input {
            Input::Scroll { point, delta } => {
                self.activate_at(point);
                let d = &mut self.displays[self.active];
                d.camera.position.x -= delta.x / d.camera.zoom;
                d.camera.position.y -= delta.y / d.camera.zoom;
                d.policy_dirty = true;
            }
            Input::Zoom { point, delta } => self.zoom_at_pointer(point, (delta.y * 0.008).exp()),
            Input::Magnify { point, factor } => self.zoom_at_pointer(point, factor),
            Input::ZoomStep(step) => self.zoom_step(step, true),
            Input::FitWorkspace => self.fit_workspace(),
            Input::FitAllWorkspaces => self.fit_all_workspaces(),
            Input::Move(point) => {
                if self.drag.is_none() {
                    self.activate_at(point);
                }
                for d in &mut self.displays {
                    let index = d.toolbar_item_at(d.local(point));
                    if index != d.help_index {
                        if let Some(index) = index {
                            set_text(&d.help, TOOLBAR[index].3);
                        }
                        d.help.setHidden(index.is_none());
                        d.help_index = index;
                    }
                }
                let d = &self.displays[self.active];
                if self.drag.is_none()
                    && self.pressed.is_none()
                    && contains(d.bounds, point)
                    && !d.chrome_contains(d.local(point))
                    && let Some(w) = d.hit(point)
                    && Some(w.data.id) != d.selection.window
                {
                    self.change_selection(Selection::window(w));
                }
            }
            Input::PointerDown(point) => {
                if self.pending_drop.is_some() {
                    return None;
                }
                self.pressed = None;
                let i = self.activate_at(point)?;
                let d = &self.displays[i];
                if d.chrome_contains(d.local(point)) {
                    return None;
                }
                if let Some(w) = d.hit(point) {
                    self.drag = Some(Drag::new(i, d, w, point));
                    self.change_selection(Selection::window(w));
                } else {
                    self.pressed = Some((point, d.camera));
                    NSCursor::closedHandCursor().set();
                }
            }
            Input::BeginPan(point) => {
                self.cancel_drag();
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
                    if let Some(d) = self.displays.iter_mut().find(|d| contains(d.bounds, point)) {
                        d.request_camera_frame();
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
                        let frame = drag.captured_frame(&self.displays[drag.display]);
                        drag.indicator.removeFromSuperlayer();
                        self.pending_drop = Some((drag, frame));
                    } else {
                        self.end_drag(drag);
                    }
                } else {
                    let d = &self.displays[self.active];
                    let local = d.local(point);
                    if let Some(item) = d.toolbar_item_at(local) {
                        match item {
                            5 => return self.activate(false),
                            6 => return self.activate(true),
                            _ if self.pending_drop.is_some() => {}
                            3 => self.fit_workspace(),
                            4 => self.fit_all_workspaces(),
                            step => self.zoom_step(step as i8 - 1, false),
                        }
                    } else if let Some(index) = d.workspace_label_at(local) {
                        self.select_workspace(index);
                    } else if let Some(id) = d.hit(point).map(|w| w.data.id) {
                        self.select(id);
                        return self.activate(false);
                    }
                }
            }
            Input::SwitchWorkspace(ref selector) | Input::MoveToWorkspace(ref selector, _) => {
                let d = &self.displays[self.active];
                let current = d.selected_workspace()?;
                let index = match selector {
                    WorkspaceSelector::Index(index) => {
                        d.workspaces.iter().position(|ws| ws.index == *index)?
                    }
                    WorkspaceSelector::Name(name) => match name.as_str() {
                        "next" => current + 1,
                        "prev" => current.checked_sub(1)?,
                        name => d.workspaces.iter().position(|ws| ws.name == name)?,
                    },
                };
                let destination = d.workspaces.get(index)?;
                if matches!(input, Input::MoveToWorkspace(..)) {
                    let w = d.window(d.selection.window?)?;
                    let source = d.workspace(w.workspace)?;
                    self.drop = Some(OverviewDrop {
                        window: w.data.id,
                        workspace: destination.workspace_id,
                        target: None,
                        frame: floating_drop_frame(&w.data, source, destination, None)
                            .filter(|_| w.data.is_floating),
                    });
                }
                if !matches!(input, Input::MoveToWorkspace(_, false)) {
                    self.select_workspace(index);
                }
            }
            Input::MoveNode(direction) | Input::ConsumeOrExpel(direction) => {
                let d = &self.displays[self.active];
                let w = d.window(d.selection.window?)?;
                let action = match input {
                    Input::ConsumeOrExpel(_) => WindowDropAction::ConsumeOrExpel(direction),
                    _ => WindowDropAction::Move(direction),
                };
                self.drop = Some(OverviewDrop {
                    window: w.data.id,
                    workspace: w.workspace,
                    target: Some((w.data.id, action)),
                    frame: None,
                });
            }
            Input::Up | Input::Down | Input::WorkspaceSteps(_) => {
                let d = &self.displays[self.active];
                let (_, steps) = input.navigation()?;
                let next = (d.selected_workspace().unwrap_or(0) as i64)
                    .saturating_add(steps)
                    .clamp(0, d.workspaces.len() as i64 - 1);
                self.select_workspace(next as usize);
            }
            Input::Left | Input::Right | Input::Cycle(_) | Input::WindowSteps(_) => {
                let d = &self.displays[self.active];
                let windows = &d.workspaces[d.selected_workspace()?].windows;
                if windows.is_empty() {
                    return None;
                }
                let current = windows.iter().position(|w| Some(w.id) == d.selection.window);
                let (_, steps) = input.navigation()?;
                let count = windows.len() as i64;
                let stop_at_edge =
                    self.settings.prevent_wrapping && !matches!(input, Input::Cycle(_));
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
                self.select(windows[next].id);
            }
            _ => {}
        }
        if matches!(input, Input::Scroll { .. } | Input::Pan(_))
            || (matches!(input, Input::PointerDrag(_)) && self.drag.is_none())
        {
            let d = &self.displays[self.active];
            let center = d.camera.unproject(d.viewport_center());
            if let Some(ws) = d.nearest_workspace(center.y)
                && ws.index != d.selection.workspace
            {
                self.change_selection(Selection::workspace(ws));
            }
        }
        if !matches!(input, Input::Move(_) | Input::PointerDown(_))
            && !(matches!(input, Input::PointerDrag(_)) && self.drag.is_some())
        {
            self.displays[self.active].request_camera_frame();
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
            d.camera.zoom = camera.zoom;
            d.camera.position.x = camera.position.x - (point.x - start.x) / camera.zoom;
            d.camera.position.y = camera.position.y - (point.y - start.y) / camera.zoom;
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
        let frame = drag.frame_at(d.local(point), zoom);
        if !drag.moved || destination != drag.destination {
            NSCursor::closedHandCursor().set();
            drag.overlay.setFrame(d.viewport());
            d.root.addSublayer(&drag.overlay);
            let canvas = PreviewLayer::new();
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
            let region = self.displays[destination].region(intent.workspace);
            if let Some(region) = region {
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
            d.reconcile(None);
            d.apply_camera(1.);
        }
    }

    /// Returns whether a drag was in progress.
    fn cancel_drag(&mut self) -> bool {
        let drag = self.drag.take();
        let dragging = drag.is_some();
        drag.into_iter().for_each(|drag| self.end_drag(drag));
        dragging
    }

    pub(crate) fn toggle(&mut self) {
        let _tx = LayerTransaction::disabled().flush_on_commit();
        if self.phase.exiting() {
            self.reopen();
        } else {
            self.activate(true);
        }
    }

    fn drop_target(&self, drag: &Drag, point: CGPoint) -> Option<(OverviewDrop, CGRect)> {
        let d = self.displays.iter().find(|d| contains(d.bounds, point))?;
        let local = d.local(point);
        let world = d.camera.unproject(local);
        let ws = d
            .workspace_label_at(local)
            .map(|index| &d.workspaces[index])
            .or_else(|| d.nearest_workspace(world.y))?;
        let source = &self.displays[drag.display];
        let w = source.window(drag.window)?;
        let region = d.region(ws.workspace_id)?;
        let frame = if w.data.is_floating {
            // Spread positions mean nothing on the desktop, so only the workspace can change.
            let dropped = (d.window_layout == OverviewWindowLayout::Actual).then(|| {
                let origin = window_origin(ws, region.origin, d.workspace_height);
                drag.frame_at(CGPoint::new(world.x - origin.x, world.y - origin.y), 1.)
            });
            Some(floating_drop_frame(
                &w.data,
                source.workspace(w.workspace)?,
                ws,
                dropped,
            )?)
        } else {
            None
        };
        let target = (!w.data.is_floating)
            .then(|| hit_test_projected(&region.drops, drag.window, world))
            .flatten();
        let marker = target.map_or_else(
            || {
                let origin = CGPoint::new(d.camera.position.x, region.origin.y);
                let width = d.bounds.size.width / d.camera.zoom;
                CGRect::new(origin, CGSize::new(width, d.info.frame.size.height))
            },
            |t| {
                let CGRect { origin: CGPoint { x, y }, size } = t.frame;
                let (w, h, line) = (size.width, size.height, 2. / d.camera.zoom);
                match t.action {
                    WindowDropAction::Insert(Direction::Left) => rect(x, y, line, h),
                    WindowDropAction::Insert(Direction::Right) => rect(x + w - line, y, line, h),
                    WindowDropAction::Insert(Direction::Up) => rect(x, y, w, line),
                    WindowDropAction::Insert(Direction::Down) => rect(x, y + h - line, w, line),
                    _ => t.frame,
                }
            },
        );
        let drop = OverviewDrop {
            window: drag.window,
            workspace: ws.workspace_id,
            target: target.map(|t| (t.window, t.action)),
            frame,
        };
        Some((drop, d.camera.frame(marker)))
    }

    pub(crate) fn pump_previews(&mut self) {
        let motion_completed =
            |d: &DisplayOverview| d.motion.as_ref().is_some_and(Motion::is_completed);
        if !self.displays.iter().any(|d| {
            d.capture_dirty.load(Ordering::Acquire) || d.clock.has_update() || motion_completed(d)
        }) {
            return;
        }
        let _tx = LayerTransaction::disabled();
        let now = Instant::now();
        let drag_frame = self.displays.iter().any(|d| d.clock.has_update());
        let scrub_frame = drag_frame || matches!(self.phase, Phase::Waiting(..));
        if let Phase::Waiting(start, ref mut pending) = self.phase {
            // Reading retained frames does not pump captures or initialize streams.
            // Test readiness against this wake's content, not the previous tick.
            for d in &mut self.displays {
                // Cold captures must import their completed samples before
                // readiness is evaluated. Warm sessions need no pump here.
                d.import_frames(!d.windows.iter().any(|w| w.preview.has_frame()));
            }
            let ready = self.displays.iter().all(|d| {
                let mut shown =
                    d.windows.iter().filter(|w| w.data.info.sys_id.is_some() && d.on_screen(w));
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
                        d.animate(d.home, self.duration, Some(MotionCurve::ENTER));
                        d.animate_spread_to_row(self.duration, MotionCurve::ENTER);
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
            let velocity = d.edge_velocity(drag.point);
            let elapsed = now.duration_since(drag.last_tick).as_secs_f64().min(0.05);
            drag.last_tick = now;
            if velocity != 0. {
                d.camera.position.y += velocity * 700. * elapsed / d.camera.zoom;
                d.policy_dirty = true;
                d.apply_camera(decorations);
                d.clock.set_paused(false);
                let point = drag.point;
                self.move_drag(point);
            }
        }
        let scrubbing = matches!(self.phase, Phase::Scrubbing(_));
        let edge_drag = self.drag.as_ref().filter(|drag| drag.moved).map(|drag| drag.point);
        for d in &mut self.displays {
            let tick = d.clock.latest().is_some();
            let completed = motion_completed(d);
            if completed || tick {
                d.sample(now);
            }
            let submitting = d.motion.as_ref().is_some_and(|motion| !motion.submitted);
            if completed
                || submitting
                || d.applied.is_none()
                || tick && d.motion.is_none() && !scrubbing
            {
                submitted |= submitting;
                d.apply_camera(decorations);
                if self.phase.exiting() {
                    d.focus_ring.setHidden(true);
                }
            }
            let idle = d.motion.as_ref().map_or_else(
                || self.phase.presented() && d.camera_input.elapsed() > Duration::from_millis(100),
                |motion| motion.submitted,
            );
            d.clock.set_paused(
                idle && self.pressed.is_none()
                    && edge_drag.is_none_or(|point| d.edge_velocity(point) == 0.),
            );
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
                d.update_sources_at(false, d.camera);
            }
            if !self.phase.exiting() && d.capture_dirty.swap(false, Ordering::AcqRel) {
                d.import_frames(true);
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
            if self.native_handoff_ready() {
                return reveal.elapsed().as_secs_f64() >= REVEAL_MOTION;
            }
            let _tx = LayerTransaction::disabled().flush_on_commit();
            for d in &self.displays {
                decoration_fade(&d.root, false, 1., 0.);
            }
            self.reveal = None;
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
                d.clock.set_paused(false);
            }
            self.reveal = Some(Instant::now());
            return false;
        }
        // A failed/rejected geometry reply must not trap input forever, and a
        // timeout alone cannot justify revealing parked windows. Cancel the
        // close and refresh from the reactor so another selection can succeed.
        if start.elapsed().as_secs_f64() >= HANDOFF_RECOVERY {
            tracing::warn!("Overview handoff did not converge; restoring interactive overview");
            self.reopen();
        }
        false
    }

    pub(crate) fn focus_outcome(&mut self, stamp: Instant, focused: bool) -> bool {
        match &mut self.phase {
            Phase::Exiting { start, focus_ready, .. } if *start == stamp => {
                *focus_ready |= focused;
                if !focused {
                    self.reopen();
                }
                focused
            }
            _ => false,
        }
    }

    /// Abandons a close and glides back to Overview from wherever it had got to.
    fn reopen(&mut self) {
        let _tx = LayerTransaction::disabled().flush_on_commit();
        self.interrupt(true);
        for d in &mut self.displays {
            d.animate(d.home, self.duration, Some(MotionCurve::ENTER));
            d.apply_camera(1.);
        }
        self.phase = Phase::Entering;
    }

    fn native_handoff_ready(&self) -> bool {
        let Phase::Exiting {
            window,
            target_ready: true,
            focus_ready: true,
            ..
        } = self.phase
        else {
            return false;
        };
        if self.displays.iter().any(|d| d.motion.is_some()) {
            return false;
        }
        let d = &self.displays[self.active];
        let exit = self.exit.as_ref();
        let involved = |id| {
            Some(id) == window
                || exit.is_some_and(|exit| {
                    exit.outgoing.contains(&id)
                        || exit.target.frames.iter().any(|(target, _)| *target == id)
                })
        };
        let ids: Vec<_> = d
            .windows
            .iter()
            .filter(|w| involved(w.data.id))
            .filter_map(|w| w.data.info.sys_id)
            .collect();
        let native: HashMap<_, _> = if ids.is_empty() {
            HashMap::default()
        } else {
            get_windows(&ids).into_iter().map(|info| (info.id, info)).collect()
        };
        let native = |id: WindowId| {
            let w = d.window(id)?;
            let info = native.get(&w.data.info.sys_id?)?;
            (info.pid == id.pid).then_some((w, info))
        };
        let mut ordered = HashMap::default();
        let mut is_ordered = |id| *ordered.entry(id).or_insert_with(|| window_is_ordered_in(id));
        if let Some(exit) = exit {
            if exit.start.elapsed().as_secs_f64() < exit.duration {
                return false;
            }
            // A focused window alone is insufficient: its neighbours may still be
            // moving out of parking positions on other app threads.
            let workspace = d.workspace(exit.target.workspace);
            let local = workspace.is_some_and(|ws| d.is_local(ws));
            for &(id, frame) in &exit.target.frames {
                let visible = workspace.is_some_and(|ws| {
                    !HiddenWindowPlacement::is_hidden(ws.display_frame, frame, &[])
                });
                let Some((w, native)) = native(id).filter(|_| visible) else {
                    continue;
                };
                if !is_ordered(native.id) {
                    return false;
                }
                let aligned = if local {
                    let [planned, actual] = [frame, native.frame]
                        .map(|frame| d.camera.world_frame(frame, d.bounds.origin));
                    let revealing = self.reveal.is_some();
                    align_exit_preview(&w.shadow, w.world, planned, actual, revealing)
                } else {
                    exit_origin_matches(frame, native.frame)
                };
                if !aligned {
                    return false;
                }
            }
            for (_, native) in exit.outgoing.iter().filter_map(|id| native(*id)) {
                let overlap = native.frame.intersection(&d.bounds).size;
                if overlap.width > 1. && overlap.height > 1. && is_ordered(native.id) {
                    return false;
                }
            }
        }
        let Some(w) = window.and_then(|id| d.window(id)) else {
            return true;
        };
        // Ordered-in geometry does not prove this app is in front. Wait
        // for native key focus too; never expose the previously focused app
        // while an asynchronous AX raise is still in flight.
        let Some(ws) = d
            .workspace(w.workspace)
            .filter(|ws| key_focused_window(ws.space) == Some(w.data.id))
        else {
            return false;
        };
        if w.data.info.sys_id.is_none() {
            return true;
        }
        let Some((_, native)) = native(w.data.id).filter(|(_, info)| is_ordered(info.id)) else {
            return false;
        };
        if !d.is_local(ws) {
            return intersects(native.frame, ws.display_frame);
        }
        let shown = CGRect::new(d.local(native.frame.origin), native.frame.size);
        d.camera.frame(w.shadow.frame()).is_within(1., shown)
    }
}

#[cfg(test)]
mod tests {
    use slotmap::KeyData;

    use super::*;
    use crate::sys::app::WindowInfo;
    use crate::sys::screen::ScreenId;

    fn test_window(idx: u32, frame: CGRect, is_floating: bool) -> RuntimeWindowData {
        RuntimeWindowData {
            layout_frame: (!is_floating).then_some(frame),
            id: WindowId::new(42, idx),
            is_floating,
            externally_managed: false,
            is_focused: false,
            layout_position: None,
            app_name: Some("App".into()),
            info: WindowInfo {
                has_native_tabs: false,
                is_standard: false,
                is_root: true,
                is_minimized: false,
                is_resizable: true,
                title: String::new(),
                frame,
                min_size: None,
                max_size: None,
                // Admission alone controls membership, even before a native ID arrives.
                sys_id: None,
                bundle_id: None,
                path: None,
                ax_role: None,
                ax_subrole: None,
                ignores_mouse_events: false,
            },
        }
    }

    fn test_workspace(
        index: usize,
        layout_mode: &str,
        display_frame: CGRect,
        windows: Vec<RuntimeWindowData>,
    ) -> RuntimeWorkspaceData {
        RuntimeWorkspaceData {
            workspace_id: KeyData::from_ffi(index as u64 + 1).into(),
            focused_window: windows.first().map(|w| w.id),
            display_frame,
            space: SpaceId::new(1),
            id: format!("ws{index}"),
            index,
            name: index.to_string(),
            layout_mode: layout_mode.into(),
            is_active: index == 0,
            display_uuid: Some("display-1".into()),
            is_focused: index == 0,
            window_count: windows.len(),
            windows,
        }
    }

    /// Lays `ws` out as `reconcile` does for a workspace whose row starts at `y`.
    fn world_frames(
        ws: &RuntimeWorkspaceData,
        layout: OverviewWindowLayout,
        y: f64,
    ) -> Vec<CGRect> {
        let size = ws.display_frame.size;
        let origin = window_origin(ws, CGPoint::new(0., y), size.height);
        layout_workspace_windows(ws, layout, origin, y, size).collect()
    }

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
        let aligned = align_exit_preview(&preview, world, planned, still_parked, false);
        assert!(!aligned);
        assert_eq!(preview.frame(), resized);
    }

    #[test]
    fn desktop_background_appearance_change_invalidates_every_display() {
        for (before, after) in [
            ("NSAppearanceNameAqua", "NSAppearanceNameDarkAqua"),
            ("NSAppearanceNameDarkAqua", "NSAppearanceNameAqua"),
        ] {
            let entry = |display_id| DesktopBackground {
                display_id,
                size: CGSize::new(1920., 1080.),
                scale: 1.,
                wallpaper: None,
                generation: u64::from(display_id),
                snapshot: None,
                image: None,
            };
            let mut backgrounds = DesktopBackgrounds {
                appearance: Some(NSString::from_str(before)),
                generation: 2,
                entries: vec![entry(1), entry(2)],
                ..DesktopBackgrounds::default()
            };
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
        let camera = Camera::desktop(CGPoint::ZERO);
        let motion = Motion::new(camera, camera, Instant::now(), 0.18, MotionCurve::ENTER);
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
        let delegate = CameraCompletion::new(completed.clone(), wake);
        let animation = CAAnimation::animation();
        for finished in [false, true, false] {
            let _: () =
                unsafe { msg_send![&*delegate, animationDidStop: &*animation, finished: finished] };
        }
        assert!(completed.load(Ordering::Acquire));
        assert!(matches!(events.try_recv().unwrap().1, Event::PumpPreviews));
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn zoom_keeps_pointer_world_position_and_picking_consistent() {
        for (world, (width, height), expected_zoom) in [
            (rect(-600., 200., 2400., 1600.), (1200., 900.), 1088. / 2400.),
            (rect(100., -200., 1160., 3000.), (1920., 1080.), 920. / 3000.),
        ] {
            let viewport = CGSize::new(width, height);
            let camera = Camera::fit(world, viewport);
            let fitted = camera.frame(world);
            assert!((camera.zoom - expected_zoom).abs() < 1e-9);
            assert!(fitted.min().x >= 55.999 && fitted.max().x <= viewport.width - 55.999);
            assert!(fitted.min().y >= 47.999 && fitted.max().y <= viewport.height - 79.999);
        }
        let from = Camera {
            position: CGPoint::new(-100., 50.),
            zoom: 0.5,
        };
        let pivot = CGPoint::new(200., 100.);
        let mut c = from;
        c.zoom_at(2., pivot);
        assert_eq!(c, Camera::desktop(CGPoint::new(100., 150.)));
        assert_eq!(c.unproject(pivot), CGPoint::new(300., 250.));
        assert!(contains(rect(280., 230., 40., 40.), c.unproject(pivot)));
        let motion = Motion::new(from, c, Instant::now(), 0.3, MotionCurve::ENTER);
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
        c.zoom_at(0.5, pivot);
        assert_eq!(c, from);
    }

    #[test]
    fn interrupted_motion_starts_from_current_camera_without_overshoot() {
        let start = Instant::now();
        let to = Camera {
            position: CGPoint::new(800., 400.),
            zoom: 0.2,
        };
        let from = Camera::desktop(CGPoint::ZERO);
        let first = Motion::new(from, to, start, 0.3, MotionCurve::ENTER);
        let quarter = first.sample(start + Duration::from_millis(75)).0;
        let progress = (quarter.zoom - first.from.zoom) / (first.to.zoom - first.from.zoom);
        assert!(
            (0.4..0.65).contains(&progress),
            "entry must ease out without an initial lurch"
        );
        let (middle, done) = first.sample(start + Duration::from_millis(120));
        assert!(!done && middle.zoom > 0.2 && middle.zoom < 1.);
        let start = start + Duration::from_millis(120);
        let mut reverse = Motion::new(middle, first.from, start, 0.3, MotionCurve::SMOOTH);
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
            reverse.curve = MotionCurve(slope);
            let mut previous = 0.;
            for step in 0..=300 {
                let camera = reverse.sample(start + Duration::from_millis(step)).0;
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
        assert!(scrub.camera(desktop, camera(OVERVIEW_MIN_ZOOM, 40., 80.)).zoom > 0.);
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
        for (scroll_shift, focused_idx) in [(0., 0), (-720., 1), (-1600., 2), (450., 0)] {
            let x = display_frame.origin.x + scroll_shift;
            let windows = [(x, 700.), (x + 720., 700.), (x + 1440., 900.)];
            let windows = (1..)
                .zip(windows)
                .map(|(idx, (x, width))| test_window(idx, rect(x, 25., width, 875.), false))
                .collect();
            let mut ws = test_workspace(0, "scrolling", display_frame, windows);
            let spread = workspace_offset(&ws, &info, OverviewWindowLayout::Spread);
            assert_eq!(spread, 0., "a spread row never follows native scrolling");
            ws.focused_window = Some(ws.windows[focused_idx].id);
            let origin_x = workspace_offset(&ws, &info, OverviewWindowLayout::Actual)
                - ws.display_frame.origin.x;
            let focused_native = ws.windows[focused_idx].layout_frame.unwrap();
            let focused_world_mid = focused_native.mid().x + origin_x;
            assert!(
                (focused_world_mid - info.frame.size.width / 2.).abs() < 1e-9,
                "shift={scroll_shift}, focused={focused_idx}: expected centered at {}, got {focused_world_mid}",
                info.frame.size.width / 2.,
            );
            // Relative strip spacing stays invariant across native scroll offsets.
            let x = [0, 1, 2].map(|i| ws.windows[i].layout_frame.unwrap().origin.x + origin_x);
            assert!((x[1] - x[0] - 720.).abs() < 1e-9);
            assert!((x[2] - x[1] - 720.).abs() < 1e-9);
            ws.focused_window = None;
            let first_mid = ws.windows[0].info.frame.mid().x
                + workspace_offset(&ws, &info, OverviewWindowLayout::Actual);
            assert!((first_mid - display_frame.origin.x - 800.).abs() < 1e-9);
        }
    }

    #[test]
    fn spread_lines_windows_up_and_actual_keeps_real_positions() {
        let display = rect(1440., 25., 1600., 875.);
        let full = |idx| test_window(idx, display, true);
        let ws = test_workspace(0, "floating", display, vec![full(1), full(2), full(3)]);
        let frames = world_frames(&ws, OverviewWindowLayout::Spread, 995.);
        assert_eq!(frames[1], rect(0., 995., 1600., 875.));
        for pair in frames.windows(2) {
            assert_eq!(pair[1].min().x - pair[0].max().x, SPREAD_GAP);
        }
        let actual = world_frames(&ws, OverviewWindowLayout::Actual, 995.);
        assert_eq!(actual, [rect(0., 995., 1600., 875.); 3]);

        let small = test_window(2, rect(1500., 60., 400., 300.), true);
        let ws = test_workspace(0, "floating", display, vec![full(1), small]);
        let frames = world_frames(&ws, OverviewWindowLayout::Spread, 0.);
        assert!(frames.iter().map(|f| f.size.width).eq([1600., 400.]));
        assert!(frames.iter().all(|f| f.mid().y == 437.5));
        assert_eq!(frames.into_iter().reduce(union).unwrap().mid().x, 800.);
        let actual = world_frames(&ws, OverviewWindowLayout::Actual, 0.);
        assert_eq!(actual[1], rect(60., 35., 400., 300.));

        let ws = test_workspace(0, "floating", display, Vec::new());
        assert!(world_frames(&ws, OverviewWindowLayout::Spread, 0.).is_empty());
    }

    #[test]
    fn spread_desktop_shows_real_positions_and_no_neighboring_row() {
        let (display, bounds) = (rect(0., 25., 1512., 957.), rect(0., 0., 1512., 982.));
        let focused = rect(80., 60., 500., 300.);
        let ws = test_workspace(0, "floating", display, vec![test_window(1, focused, true)]);
        let camera = workspace_desktop_camera(&ws, CGPoint::ZERO, 957., bounds.origin);
        let real = camera.world_frame(focused, bounds.origin);
        assert_eq!(camera.frame(real), focused);
        let next = camera.frame(rect(0., 957. + 120., 1512., 957.));
        assert_eq!(next.min().y, 1102.);
        assert!(!intersects(next, bounds));

        let row = world_frames(&ws, OverviewWindowLayout::Spread, 0.)[0];
        assert_eq!([0., 1.].map(|t| mix_rect(real, row, t)), [real, row]);
        let middle = mix_rect(real, row, 0.5);
        assert_eq!(middle.mid().x, (real.mid().x + row.mid().x) / 2.);
        assert_eq!(middle.mid().y, (real.mid().y + row.mid().y) / 2.);
        assert_eq!(middle.size, focused.size);

        // Rebuilding the scene's geometry keeps a window's place in a transition.
        let _tx = LayerTransaction::disabled();
        let mut w = SceneWindow::new(ws.windows[0].clone(), &ws, row, 1.);
        for exit in [Some(real), None] {
            w.place(exit);
            w.apply_geometry();
            assert_eq!(w.shadow.frame(), exit.unwrap_or(row));
        }
    }

    #[test]
    fn spread_rows_center_on_focus_without_showing_past_their_ends() {
        let row = rect(-1660., 0., 4920., 875.);
        for (focus, view_width, expected) in [
            // The whole row fits, so focus does not pull it off center.
            (Some(-860.), 5000., 800.),
            (Some(-860.), 4920., 800.),
            (Some(900.), 2000., 900.),
            (Some(-860.), 2000., -660.),
            (Some(2460.), 2000., 2260.),
            (None, 2000., 800.),
        ] {
            let center = row_center_x(row, focus, view_width);
            assert_eq!(center, expected, "{focus:?} in {view_width}");
            assert!(
                view_width >= row.size.width
                    || center - view_width / 2. >= row.min().x
                        && center + view_width / 2. <= row.max().x
            );
        }
    }

    #[test]
    fn only_an_exit_raises_the_chosen_floating_window() {
        let ranks = |raise| {
            [(true, true), (true, false), (false, true), (false, false)]
                .map(|(floating, focused)| stacking_rank(floating, focused, raise))
        };
        assert_eq!([false, true].map(ranks), [[3, 3, 2, 1], [4, 3, 2, 1]]);

        let _tx = LayerTransaction::disabled();
        let ws = test_workspace(0, "floating", rect(0., 0., 1600., 900.), Vec::new());
        let frames = [rect(0., 0., 1200., 800.), rect(100., 100., 300., 200.)];
        let mut windows: Vec<_> = (1..)
            .zip(frames)
            .map(|(idx, f)| SceneWindow::new(test_window(idx, f, true), &ws, f, 1.))
            .collect();
        for (raise, expected) in [(false, 2), (true, 1)] {
            for w in &mut windows {
                w.rank = stacking_rank(true, w.data.id.idx.get() == 1, raise);
            }
            let hit = window_at(&windows, CGPoint::new(200., 200.)).unwrap();
            assert_eq!(hit.data.id.idx.get(), expected, "raise={raise}");
        }
        windows[0].rank = stacking_rank(true, true, false);
        windows[1].exit = Some(rect(900., 100., 300., 200.));
        assert_eq!(
            window_at(&windows, CGPoint::new(200., 200.)).unwrap().data.id.idx.get(),
            1
        );
        assert_eq!(
            window_at(&windows, CGPoint::new(1000., 200.)).unwrap().data.id.idx.get(),
            2
        );
    }

    #[test]
    fn spread_floating_drops_keep_the_real_frame_on_the_destination_display() {
        let display = rect(0., 25., 1600., 875.);
        let native = rect(200., 125., 640., 480.);
        let w = test_window(1, native, true);
        let source = test_workspace(0, "floating", display, vec![w.clone()]);
        let sibling = test_workspace(1, "floating", display, Vec::new());
        let drop = |to, dropped| floating_drop_frame(&w, &source, to, dropped);
        assert_eq!(drop(&source, None), None);
        assert_eq!(drop(&sibling, None), Some(native));
        // Actual positions are real, so the pointer decides even within one workspace.
        let dropped = rect(10., 40., 640., 480.);
        assert_eq!(drop(&source, Some(dropped)), Some(dropped));

        // Another display keeps the size and scales the position to stay fully inside.
        let corner = test_window(1, rect(1900., 1000., 600., 400.), true);
        let source = test_workspace(0, "floating", rect(0., 0., 2560., 1440.), Vec::new());
        let remote = test_workspace(2, "floating", rect(2560., 0., 1440., 900.), Vec::new());
        let landed = floating_drop_frame(&corner, &source, &remote, None).unwrap();
        assert_eq!(landed, rect(3400., 500., 600., 400.));
        assert!(remote.display_frame.contains_rect(landed));
    }
}
