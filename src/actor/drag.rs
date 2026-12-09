//! Single-owner drag interaction primitives.
//!
//! The event tap only publishes the latest pointer value. Geometry and drag
//! semantics are consumed by the drag actor/reactor bridge, never in the tap.

use std::cmp::Ordering as Side;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use crate::actor::app::WindowId;
use crate::common::config::{DragDropSettings, HapticPattern, MouseDropAction};
use crate::layout_engine::{Direction, WindowDropAction};
pub use crate::model::drag::{
    DragCancel, DragCommit, DragKind, DragScene, DragSceneTarget, DragSource, DropIntent,
    DropTarget, DropZone,
};
use crate::sys::screen::SpaceId;

const HYSTERESIS_POINTS: f64 = 8.0;
const RESIZE_HAPTIC_REARM_POINTS: f64 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MouseButton {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy)]
pub struct DragMotion {
    pub point: CGPoint,
}

pub enum ModifierDrag {
    Move(DragScene),
    Resize {
        min: CGSize,
        max: CGSize,
        screen_midpoint: Option<CGPoint>,
    },
}

#[derive(Default)]
pub struct DragMotionOutcome {
    pub preview_changed: bool,
    pub haptic: Option<HapticPattern>,
}

/// Latest-value transport with at most one outstanding actor wake.
#[derive(Debug, Default)]
struct DragMotionState {
    latest: Mutex<Option<DragMotion>>,
    wake_queued: AtomicBool,
}

#[derive(Clone, Debug, Default)]
pub struct DragMotionPublisher(Arc<DragMotionState>);

impl DragMotionPublisher {
    /// Publish a sample. Returns true exactly when the caller must enqueue a wake.
    pub fn publish(&self, motion: DragMotion) -> bool {
        let mut latest = self.0.latest.lock().expect("drag motion mutex poisoned");
        *latest = Some(motion);
        !self.0.wake_queued.swap(true, Ordering::AcqRel)
    }

    /// Consume the newest sample and re-arm publication atomically with respect
    /// to the value mutex, so a concurrent publication cannot be stranded.
    pub fn take_latest(&self) -> Option<DragMotion> {
        let mut latest = self.0.latest.lock().expect("drag motion mutex poisoned");
        let motion = latest.take();
        self.0.wake_queued.store(false, Ordering::Release);
        motion
    }

    pub fn wake_queued(&self) -> bool { self.0.wake_queued.load(Ordering::Acquire) }
}

#[derive(Debug, Clone)]
pub struct Session {
    pub source: DragSource,
    button: MouseButton,
    pub pointer: CGPoint,
    pub anchor_point: CGPoint,
    pub scene: DragScene,
    target: TargetState,
    unavailable: Vec<(WindowId, DropZone, WindowDropAction)>,
    pub kind: DragKind,
    resize: Option<[ResizeAxis; 2]>,
}

#[derive(Debug, Clone, Copy, Default)]
enum TargetState {
    #[default]
    None,
    Candidate(DropIntent),
    Validated(DropTarget),
}

impl TargetState {
    fn intent(self) -> Option<DropIntent> {
        match self {
            Self::Candidate(intent) => Some(intent),
            Self::Validated(target) => Some(target.intent),
            Self::None => None,
        }
    }

    fn validated(self) -> Option<DropTarget> {
        match self {
            Self::Validated(target) => Some(target),
            Self::None | Self::Candidate(_) => None,
        }
    }
}

impl Session {
    fn new(
        source: DragSource,
        button: MouseButton,
        pointer: CGPoint,
        scene: DragScene,
        kind: DragKind,
    ) -> Self {
        Self {
            source,
            button,
            pointer,
            anchor_point: pointer,
            scene,
            target: TargetState::None,
            unavailable: Vec::new(),
            kind,
            resize: None,
        }
    }

    fn invalidate_drop(&mut self) {
        self.target = TargetState::None;
        self.unavailable.clear();
    }
}

#[derive(Debug, Clone)]
pub struct DragActor {
    session: Option<Session>,
    settings: DragDropSettings,
}

impl DragActor {
    pub fn new(settings: DragDropSettings) -> Self { Self { session: None, settings } }

    pub fn is_active(&self) -> bool { self.session.is_some() }

    pub fn drop_enabled(&self) -> bool { self.settings.enabled }

    fn session(&self) -> Option<&Session> { self.session.as_ref() }

    pub fn source(&self) -> Option<DragSource> { self.session().map(|session| session.source) }

    pub fn target(&self) -> Option<DropTarget> { self.session()?.target.validated() }

    pub fn preview_target(&self) -> Option<DropTarget> {
        let session = self.session()?;
        if !session.kind.is_move() {
            return None;
        }
        if let Some(target) = session.target.validated() {
            return (session.source.tiled || target.intent.action == WindowDropAction::Stack)
                .then_some(target);
        }
        if !session.source.tiled
            || !matches!(session.target, TargetState::None)
            || !contains(session.source.origin_frame, session.pointer, 0.0)
        {
            return None;
        }
        Some(DropTarget {
            intent: DropIntent {
                window: session.source.window,
                space: session.source.current_space?,
                frame: session.source.origin_frame,
                zone: DropZone::Center,
                action: WindowDropAction::Swap,
            },
            preview_area: session.source.origin_frame,
        })
    }

    pub fn intent(&self) -> Option<DropIntent> { self.session()?.target.intent() }

    pub fn kind(&self) -> Option<DragKind> { self.session().map(|session| session.kind) }

    /// Update reactor-resolved space membership, with that space's scene, and invalidate
    /// destination state.
    pub fn update_current_space(&mut self, current_space: Option<SpaceId>, scene: DragScene) {
        let Some(session) = &mut self.session else {
            return;
        };
        session.source.current_space = current_space;
        session.scene = scene;
        session.invalidate_drop();
    }

    pub fn replace_scene(&mut self, scene: DragScene) {
        let Some(session) = &mut self.session else {
            return;
        };
        let previous = session.target.intent();
        session.scene = scene;
        session.invalidate_drop();
        if self.settings.enabled && session.source.tiled && session.kind.is_move() {
            let next = hit_test_available(
                &session.scene,
                session.pointer,
                self.settings.drop_zone_fraction,
                self.settings.drop_action,
                previous,
                &session.unavailable,
                Some(session.source),
                None,
            );
            session.target = next.map_or(TargetState::None, TargetState::Candidate);
        }
    }

    pub fn set_preview(&mut self, intent: DropIntent, preview_area: Option<CGRect>) -> bool {
        let Some(session) = &mut self.session else {
            return false;
        };
        if !session
            .target
            .intent()
            .is_some_and(|current| current.window == intent.window && current.zone == intent.zone)
        {
            return false;
        }
        if intent.window == session.source.window
            && !matches!(intent.action, WindowDropAction::Move(_))
        {
            return false;
        }
        if let Some(preview_area) = preview_area {
            session.target = TargetState::Validated(DropTarget { intent, preview_area });
            return false;
        }
        session.unavailable.push((intent.window, intent.zone, intent.action));
        let next = hit_test_available(
            &session.scene,
            session.pointer,
            self.settings.drop_zone_fraction,
            self.settings.drop_action,
            None,
            &session.unavailable,
            Some(session.source),
            None,
        );
        session.target = next.map_or(TargetState::None, TargetState::Candidate);
        !matches!(session.target, TargetState::None)
    }

    pub fn update_config(&mut self, settings: DragDropSettings) {
        let semantics_changed = self.settings.drop_action != settings.drop_action
            || self.settings.drop_zone_fraction != settings.drop_zone_fraction;
        self.settings = settings;
        if (semantics_changed || !settings.enabled)
            && let Some(session) = &mut self.session
        {
            session.invalidate_drop();
        }
    }

    pub fn begin_native(&mut self, source: DragSource, scene: DragScene) {
        if self.is_active() {
            return;
        }
        let kind = DragKind::native(source.origin_frame, source.last_frame);
        let pointer = CGPoint::new(
            source.last_frame.origin.x + source.last_frame.size.width / 2.0,
            source.last_frame.origin.y + source.last_frame.size.height / 2.0,
        );
        self.session = Some(Session::new(source, MouseButton::Left, pointer, scene, kind));
    }

    /// Updates an existing native drag's frame. The pointer, not the frame, decides which
    /// display the drag is on (`update_current_space`).
    ///
    /// Returns `true` when `window` owns the active native drag session.
    pub fn update_native(&mut self, window: WindowId, frame: CGRect) -> bool {
        let Some(session) = &mut self.session else {
            return false;
        };
        if session.source.window != window || session.kind.is_modifier() {
            return false;
        }
        session.source.last_frame = frame;
        session.kind = DragKind::native(session.source.origin_frame, frame);
        true
    }

    pub fn begin_modifier(
        &mut self,
        source: DragSource,
        button: MouseButton,
        point: CGPoint,
        action: ModifierDrag,
    ) {
        if self.is_active() {
            return;
        }
        let session = match action {
            ModifierDrag::Move(scene) => {
                Session::new(source, button, point, scene, DragKind::ModifierMove)
            }
            ModifierDrag::Resize { min, max, screen_midpoint } => {
                let mut session = Session::new(
                    source,
                    button,
                    point,
                    DragScene::default(),
                    DragKind::ModifierResize,
                );
                let frame = source.origin_frame;
                session.resize = Some([
                    ResizeAxis::new(
                        frame.origin.x,
                        frame.size.width,
                        point.x,
                        min.width,
                        max.width,
                        screen_midpoint.map(|midpoint| midpoint.x),
                    ),
                    ResizeAxis::new(
                        frame.origin.y,
                        frame.size.height,
                        point.y,
                        min.height,
                        max.height,
                        screen_midpoint.map(|midpoint| midpoint.y),
                    ),
                ]);
                session
            }
        };
        self.session = Some(session);
    }

    pub fn motion(&mut self, motion: DragMotion) -> DragMotionOutcome {
        let Some(session) = &mut self.session else {
            return DragMotionOutcome::default();
        };
        if let Some([x, y]) = &mut session.resize {
            session.pointer = motion.point;
            let (left, width, x_haptic) = x.resize(motion.point.x);
            let (top, height, y_haptic) = y.resize(motion.point.y);
            session.source.last_frame =
                CGRect::new(CGPoint::new(left, top), CGSize::new(width, height));
            // Coalesce both axes into one tap, preferring a size limit.
            let haptic = x_haptic.max(y_haptic).map(|haptic| match haptic {
                ResizeHaptic::Limit => HapticPattern::Generic,
                ResizeHaptic::Midpoint => HapticPattern::LevelChange,
            });
            return DragMotionOutcome { preview_changed: false, haptic };
        }
        let home_preview_changed = contains(session.source.origin_frame, session.pointer, 0.0)
            != contains(session.source.origin_frame, motion.point, 0.0);
        session.pointer = motion.point;
        if session.kind == DragKind::ModifierMove {
            let dx = motion.point.x - session.anchor_point.x;
            let dy = motion.point.y - session.anchor_point.y;
            session.source.last_frame = CGRect::new(
                CGPoint::new(
                    session.source.origin_frame.origin.x + dx,
                    session.source.origin_frame.origin.y + dy,
                ),
                session.source.origin_frame.size,
            );
        }
        let next = if !self.settings.enabled || !session.kind.is_move() || !session.source.tiled {
            None
        } else {
            hit_test_available(
                &session.scene,
                motion.point,
                self.settings.drop_zone_fraction,
                self.settings.drop_action,
                session.target.intent(),
                &session.unavailable,
                Some(session.source),
                None,
            )
        };
        let changed = next != session.target.intent();
        if changed {
            session.target = next.map_or(TargetState::None, TargetState::Candidate);
        }
        DragMotionOutcome {
            preview_changed: changed || home_preview_changed,
            haptic: None,
        }
    }

    pub fn interactive_update(&self) -> Option<(WindowId, CGRect)> {
        let session = self.session()?;
        session
            .kind
            .is_modifier()
            .then_some((session.source.window, session.source.last_frame))
    }

    pub fn owns_button(&self, button: MouseButton) -> bool {
        self.session().is_some_and(|session| session.button == button)
    }

    pub fn finish(&mut self, button: MouseButton) -> Option<DragCommit> {
        if !self.owns_button(button) {
            return None;
        }
        let session = self.session.take()?;
        Some(DragCommit {
            source: session.source,
            target: session.target.validated(),
        })
    }

    pub fn cancel(&mut self) -> Option<DragCancel> {
        let session = self.session.take()?;
        Some(DragCancel {
            source: session.source,
            kind: session.kind,
        })
    }

    pub fn window_removed(&mut self, window: WindowId) {
        let Some(session) = &mut self.session else {
            return;
        };
        if session.source.window == window {
            self.cancel();
            return;
        }
        session.scene.targets.retain(|target| target.window != window);
        if session.target.intent().is_some_and(|intent| intent.window == window) {
            session.target = TargetState::None;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SizeLimit {
    Min,
    Max,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum ResizeHaptic {
    Midpoint,
    Limit,
}

#[derive(Debug, Clone)]
struct ResizeAxis {
    origin: f64,
    size: f64,
    anchor: f64,
    leading: bool,
    min: f64,
    max: f64,
    limit: Option<SizeLimit>,
    midpoint: Option<f64>,
    midpoint_side: Side,
}

impl ResizeAxis {
    fn new(origin: f64, size: f64, anchor: f64, min: f64, max: f64, midpoint: Option<f64>) -> Self {
        // The starting size stays reachable even if it falls outside the app's limits.
        let min = min.min(size).max(1.0);
        let max = if max > 0.0 {
            max.max(size).max(min)
        } else {
            f64::INFINITY
        };
        let leading = anchor < origin + size / 2.0;
        let edge = if leading { origin } else { origin + size };
        let mut axis = Self {
            origin,
            size,
            anchor,
            leading,
            min,
            max,
            limit: None,
            midpoint,
            midpoint_side: Side::Equal,
        };
        axis.crossed_midpoint(edge);
        axis
    }

    fn resize(&mut self, point: f64) -> (f64, f64, Option<ResizeHaptic>) {
        let delta = point - self.anchor;
        let requested = if self.leading {
            self.size - delta
        } else {
            self.size + delta
        };
        let (origin, size) = if delta == 0.0 {
            (self.origin, self.size)
        } else {
            let size = requested.clamp(self.min, self.max);
            let origin = if self.leading {
                self.origin + self.size - size
            } else {
                self.origin
            };
            (origin, size)
        };
        let edge = if self.leading { origin } else { origin + size };
        let hit_limit = self.hit_limit(requested, delta != 0.0);
        let crossed_midpoint = self.crossed_midpoint(edge);
        let haptic = if hit_limit {
            Some(ResizeHaptic::Limit)
        } else {
            crossed_midpoint.then_some(ResizeHaptic::Midpoint)
        };
        (origin, size, haptic)
    }

    fn hit_limit(&mut self, requested: f64, moved: bool) -> bool {
        // A fixed dimension has one stop, even if the pointer reverses direction.
        let limit = if moved && (requested <= self.min || self.min == self.max) {
            Some(SizeLimit::Min)
        } else if moved && requested >= self.max {
            Some(SizeLimit::Max)
        } else {
            None
        };
        let hit = limit.is_some() && limit != self.limit;
        let rearm = RESIZE_HAPTIC_REARM_POINTS.min((self.max - self.min) / 2.0);
        if hit
            || self.limit.is_some_and(|limit| match limit {
                SizeLimit::Min => requested > self.min && requested - self.min >= rearm,
                SizeLimit::Max => requested < self.max && self.max - requested >= rearm,
            })
        {
            self.limit = limit;
        }
        hit
    }

    fn crossed_midpoint(&mut self, edge: f64) -> bool {
        let Some(midpoint) = self.midpoint else { return false };
        let offset = edge - midpoint;
        let crossed = match self.midpoint_side {
            Side::Less => offset >= 0.0,
            Side::Greater => offset <= 0.0,
            Side::Equal => false,
        };
        // Remember the side outside the deadband so jitter near the line is silent.
        if offset <= -RESIZE_HAPTIC_REARM_POINTS {
            self.midpoint_side = Side::Less;
        } else if offset >= RESIZE_HAPTIC_REARM_POINTS {
            self.midpoint_side = Side::Greater;
        } else if crossed {
            self.midpoint_side = Side::Equal;
        }
        crossed
    }
}

impl PartialEq for DropTarget {
    fn eq(&self, other: &Self) -> bool {
        self.intent.window == other.intent.window
            && self.intent.space == other.intent.space
            && self.intent.zone == other.intent.zone
    }
}

impl PartialEq for DropIntent {
    fn eq(&self, other: &Self) -> bool {
        self.window == other.window && self.space == other.space && self.action == other.action
    }
}

pub(super) fn contains(rect: CGRect, point: CGPoint, margin: f64) -> bool {
    point.x >= rect.origin.x - margin
        && point.x <= rect.origin.x + rect.size.width + margin
        && point.y >= rect.origin.y - margin
        && point.y <= rect.origin.y + rect.size.height + margin
}

pub fn classify_zone(frame: CGRect, point: CGPoint, fraction: f64) -> Option<DropZone> {
    if frame.size.width <= 0.0 || frame.size.height <= 0.0 || !contains(frame, point, 0.0) {
        return None;
    }
    let left = (point.x - frame.origin.x) / frame.size.width;
    let right = 1.0 - left;
    let top = (point.y - frame.origin.y) / frame.size.height;
    let bottom = 1.0 - top;
    if left >= fraction && right >= fraction && top >= fraction && bottom >= fraction {
        return Some(DropZone::Center);
    }
    let mut nearest = (left, DropZone::West);
    for candidate in [
        (right, DropZone::East),
        (top, DropZone::North),
        (bottom, DropZone::South),
    ] {
        if candidate.0 < nearest.0 {
            nearest = candidate;
        }
    }
    Some(nearest.1)
}

fn zone_frame(frame: CGRect, zone: DropZone, fraction: f64) -> CGRect {
    let (x, y, width, height) = match zone {
        DropZone::Center => (fraction, fraction, 1.0 - 2.0 * fraction, 1.0 - 2.0 * fraction),
        DropZone::West => (0.0, 0.0, fraction, 1.0),
        DropZone::East => (1.0 - fraction, 0.0, fraction, 1.0),
        DropZone::North => (0.0, 0.0, 1.0, fraction),
        DropZone::South => (0.0, 1.0 - fraction, 1.0, fraction),
    };
    CGRect::new(
        CGPoint::new(
            frame.origin.x + frame.size.width * x,
            frame.origin.y + frame.size.height * y,
        ),
        objc2_core_foundation::CGSize::new(frame.size.width * width, frame.size.height * height),
    )
}

pub fn resolve_action(zone: DropZone, center: MouseDropAction) -> WindowDropAction {
    match zone {
        DropZone::Center => center.into(),
        DropZone::West => WindowDropAction::Insert(Direction::Left),
        DropZone::East => WindowDropAction::Insert(Direction::Right),
        DropZone::North => WindowDropAction::Insert(Direction::Up),
        DropZone::South => WindowDropAction::Insert(Direction::Down),
    }
}

/// Hit-test a cached immutable scene without allocating or sorting.
pub fn hit_test(
    scene: &DragScene,
    point: CGPoint,
    fraction: f64,
    center: MouseDropAction,
    previous: Option<DropIntent>,
) -> Option<DropIntent> {
    hit_test_available(scene, point, fraction, center, previous, &[], None, None)
}

/// Projected scenes include the source for presentation; it is not a relative drop target.
pub fn hit_test_projected(
    scene: &DragScene,
    source: WindowId,
    point: CGPoint,
) -> Option<DropIntent> {
    if scene
        .targets
        .iter()
        .find(|target| target.window == source)
        .and_then(|target| classify_zone(target.frame, point, 0.25))
        == Some(DropZone::Center)
    {
        return None;
    }
    hit_test_available(
        scene,
        point,
        0.25,
        MouseDropAction::Stack,
        None,
        &[],
        None,
        Some(source),
    )
}

fn hit_test_available(
    scene: &DragScene,
    point: CGPoint,
    fraction: f64,
    center: MouseDropAction,
    previous: Option<DropIntent>,
    unavailable: &[(WindowId, DropZone, WindowDropAction)],
    source: Option<DragSource>,
    excluded: Option<WindowId>,
) -> Option<DropIntent> {
    if !source.is_some_and(|source| contains(source.origin_frame, point, 0.0))
        && let Some(previous) = previous
        && let Some(target) = scene
            .targets
            .iter()
            .find(|target| target.window == previous.window && Some(target.window) != excluded)
    {
        let retained = zone_frame(target.frame, previous.zone, fraction);
        if contains(retained, point, HYSTERESIS_POINTS) {
            let intent = DropIntent {
                frame: target.frame,
                action: previous.action,
                ..previous
            };
            if !unavailable.contains(&(intent.window, intent.zone, intent.action)) {
                return Some(intent);
            }
        }
    }
    let intent_for = |target: &DragSceneTarget, point: CGPoint| {
        let zone = classify_zone(target.frame, point, fraction)?;
        Some(DropIntent {
            window: target.window,
            space: target.space,
            frame: target.frame,
            zone,
            action: scene.action_override.unwrap_or_else(|| resolve_action(zone, center)),
        })
    };

    for target in scene.targets.iter().filter(|target| Some(target.window) != excluded) {
        if contains(target.frame, point, 0.0)
            && let Some(intent) = intent_for(target, point)
            && !unavailable.contains(&(intent.window, intent.zone, intent.action))
        {
            return Some(intent);
        }
    }

    if let Some(source) = source
        && let Some(space) = source.current_space
        && let Some(zone) = classify_zone(source.origin_frame, point, fraction)
    {
        if let (None, WindowDropAction::Insert(direction)) =
            (scene.action_override, resolve_action(zone, center))
            && !scene.source_neighbors[match direction {
                Direction::Left => 0,
                Direction::Right => 1,
                Direction::Up => 2,
                Direction::Down => 3,
            }]
            && !unavailable.contains(&(source.window, zone, WindowDropAction::Move(direction)))
        {
            return Some(DropIntent {
                window: source.window,
                space,
                frame: source.origin_frame,
                zone,
                action: WindowDropAction::Move(direction),
            });
        }
        return None;
    }

    let nearest = scene.targets.iter().enumerate().filter(|(_, target)| {
        Some(target.window) != excluded
            && target.frame.size.width > 0.0
            && target.frame.size.height > 0.0
    });
    if unavailable.is_empty() {
        let (_, target) = nearest.min_by(|(a_order, a), (b_order, b)| {
            distance_to_rect_squared(a.frame, point)
                .total_cmp(&distance_to_rect_squared(b.frame, point))
                .then_with(|| a_order.cmp(b_order))
        })?;
        let clamped = CGPoint::new(
            point.x.clamp(
                target.frame.origin.x,
                target.frame.origin.x + target.frame.size.width,
            ),
            point.y.clamp(
                target.frame.origin.y,
                target.frame.origin.y + target.frame.size.height,
            ),
        );
        return intent_for(target, clamped);
    }
    nearest
        .filter_map(|(order, target)| {
            let clamped = CGPoint::new(
                point.x.clamp(
                    target.frame.origin.x,
                    target.frame.origin.x + target.frame.size.width,
                ),
                point.y.clamp(
                    target.frame.origin.y,
                    target.frame.origin.y + target.frame.size.height,
                ),
            );
            let intent = intent_for(target, clamped)?;
            (!unavailable.contains(&(intent.window, intent.zone, intent.action))).then_some((
                distance_to_rect_squared(target.frame, point),
                order,
                intent,
            ))
        })
        .min_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
        .map(|(_, _, intent)| intent)
}

fn distance_to_rect_squared(frame: CGRect, point: CGPoint) -> f64 {
    let dx = (frame.origin.x - point.x)
        .max(0.0)
        .max(point.x - (frame.origin.x + frame.size.width));
    let dy = (frame.origin.y - point.y)
        .max(0.0)
        .max(point.y - (frame.origin.y + frame.size.height));
    dx * dx + dy * dy
}

pub fn preview_frame(target: DropTarget) -> CGRect {
    let mut frame = target.preview_area;
    frame.origin.x += 4.0;
    frame.origin.y += 4.0;
    frame.size.width = (frame.size.width - 8.0).max(0.0);
    frame.size.height = (frame.size.height - 8.0).max(0.0);
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }
    fn point(x: f64, y: f64) -> CGPoint { CGPoint::new(x, y) }
    fn rect() -> CGRect { frame(0.0, 0.0, 200.0, 100.0) }
    fn w(idx: u32) -> WindowId { WindowId::new(1, idx) }
    fn space() -> SpaceId { SpaceId::new(1) }
    fn target(idx: u32, frame: CGRect) -> DragSceneTarget {
        DragSceneTarget {
            window: w(idx),
            space: space(),
            frame,
        }
    }
    fn source(tiled: bool) -> DragSource {
        DragSource {
            window: w(1),
            origin_frame: rect(),
            last_frame: rect(),
            origin_space: Some(space()),
            current_space: Some(space()),
            tiled,
        }
    }
    fn scene(frame: CGRect) -> DragScene {
        DragScene {
            action_override: None,
            source_neighbors: [false; 4],
            targets: vec![target(2, frame)],
        }
    }
    fn scene_with(targets: Vec<DragSceneTarget>) -> DragScene {
        DragScene {
            action_override: None,
            source_neighbors: [false; 4],
            targets,
        }
    }
    fn motion(actor: &mut DragActor, x: f64, y: f64) -> bool {
        actor.motion(DragMotion { point: point(x, y) }).preview_changed
    }
    fn native(tiled: bool, last_frame: CGRect, scene: DragScene) -> DragActor {
        let mut source = source(tiled);
        source.last_frame = last_frame;
        let mut actor = DragActor::new(DragDropSettings::default());
        actor.begin_native(source, scene);
        actor
    }
    fn modifier_move(tiled: bool) -> DragActor {
        let mut actor = DragActor::new(DragDropSettings::default());
        actor.begin_modifier(
            source(tiled),
            MouseButton::Left,
            point(100.0, 50.0),
            ModifierDrag::Move(scene(rect())),
        );
        actor
    }

    #[test]
    fn modifier_resize_taps_at_centerlines_and_size_limits_with_drop_haptics_off() {
        let mut actor = DragActor::new(DragDropSettings {
            haptics_enabled: false,
            ..Default::default()
        });
        actor.begin_modifier(
            source(false),
            MouseButton::Right,
            point(170.0, 75.0),
            ModifierDrag::Resize {
                min: CGSize::ZERO,
                max: CGSize::new(270.0, 0.0),
                screen_midpoint: Some(point(240.0, 160.0)),
            },
        );

        for (x, haptic, width) in [
            (208.0, None, 238.0),
            (211.0, Some(HapticPattern::LevelChange), 241.0),
            (209.0, None, 239.0),
            (245.0, Some(HapticPattern::Generic), 270.0),
            (250.0, None, 270.0),
        ] {
            assert_eq!(actor.motion(DragMotion { point: point(x, 75.0) }).haptic, haptic);
            assert_eq!(
                actor.interactive_update(),
                Some((w(1), frame(0.0, 0.0, width, 100.0)))
            );
        }
    }

    #[test]
    fn classifies_target_local_center_and_edges() {
        for (coords, zone) in [
            ((100., 50.), DropZone::Center),
            ((1., 50.), DropZone::West),
            ((199., 50.), DropZone::East),
            ((100., 1.), DropZone::North),
            ((100., 99.), DropZone::South),
            ((0., 0.), DropZone::West),
            ((200., 0.), DropZone::East),
            ((0., 100.), DropZone::West),
            ((200., 100.), DropZone::East),
        ] {
            assert_eq!(
                classify_zone(rect(), point(coords.0, coords.1), 0.25),
                Some(zone)
            );
        }
        assert_eq!(
            resolve_action(DropZone::South, MouseDropAction::Swap),
            WindowDropAction::Insert(Direction::Down),
        );
        assert_eq!(classify_zone(rect(), point(-1.0, 50.0), 0.25), None);
    }

    #[test]
    fn target_zones_keep_their_local_frames() {
        let target = frame(10.0, 20.0, 200.0, 100.0);
        for (zone, expected) in [
            (DropZone::Center, frame(60.0, 45.0, 100.0, 50.0)),
            (DropZone::West, frame(10.0, 20.0, 50.0, 100.0)),
            (DropZone::East, frame(160.0, 20.0, 50.0, 100.0)),
            (DropZone::North, frame(10.0, 20.0, 200.0, 25.0)),
            (DropZone::South, frame(10.0, 95.0, 200.0, 25.0)),
        ] {
            assert_eq!(zone_frame(target, zone, 0.25), expected);
        }
    }

    #[test]
    fn preview_inset_clamps_small_tiles() {
        let intent = hit_test(
            &scene(rect()),
            point(100.0, 50.0),
            0.25,
            MouseDropAction::Swap,
            None,
        )
        .unwrap();
        for (area, expected) in [
            (rect(), frame(4.0, 4.0, 192.0, 92.0)),
            (frame(10.0, 20.0, 6.0, 6.0), frame(14.0, 24.0, 0.0, 0.0)),
        ] {
            assert_eq!(
                preview_frame(DropTarget { intent, preview_area: area }),
                expected
            );
        }
    }

    #[test]
    fn publisher_coalesces_to_newest_motion() {
        let publisher = DragMotionPublisher::default();
        for x in 0..1_000 {
            assert_eq!(
                publisher.publish(DragMotion {
                    point: CGPoint::new(x as f64, 0.0),
                }),
                x == 0
            );
        }
        assert!(publisher.wake_queued());
        assert_eq!(publisher.take_latest().unwrap().point.x, 999.0);
        assert!(!publisher.wake_queued());
        assert!(publisher.publish(DragMotion {
            point: CGPoint::new(1_000.0, 0.0),
        }));
    }

    #[test]
    fn native_tiled_move_targets_pointer_zone_and_commits_once() {
        let target_frame = frame(200.0, 0.0, 100.0, 100.0);
        let moved = frame(10.0, 0.0, 200.0, 100.0);
        let mut actor = native(true, moved, scene(target_frame));
        assert!(motion(&mut actor, 201.0, 50.0));
        let intent = actor.intent().unwrap();
        assert_eq!(intent.action, WindowDropAction::Insert(Direction::Left));
        actor.set_preview(intent, Some(target_frame));
        let preview = preview_frame(actor.target().unwrap());
        assert_eq!(preview.origin, CGPoint::new(204.0, 4.0));
        assert_eq!(preview.size, CGSize::new(92.0, 92.0));
        let commit = actor.finish(MouseButton::Left).unwrap();
        assert_eq!(commit.source.window, w(1));
        assert_eq!(commit.target.unwrap().intent.window, w(2));
        assert!(actor.finish(MouseButton::Left).is_none());
    }

    #[test]
    fn original_tile_edges_offer_keyboard_equivalent_moves() {
        // Diagonal, so no window lies straight past any edge of the source's tile.
        let scene = scene(frame(220.0, 120.0, 200.0, 100.0));
        for ((x, y), direction) in [
            ((1.0, 50.0), Direction::Left),
            ((199.0, 50.0), Direction::Right),
            ((100.0, 1.0), Direction::Up),
            ((100.0, 99.0), Direction::Down),
        ] {
            let mut actor = native(true, rect(), scene.clone());
            motion(&mut actor, x, y);
            let intent = actor.intent().unwrap();
            assert_eq!(intent.window, w(1));
            assert_eq!(intent.action, WindowDropAction::Move(direction));
            actor.set_preview(intent, Some(rect()));
            assert_eq!(
                actor.finish(MouseButton::Left).unwrap().target.unwrap().intent.action,
                WindowDropAction::Move(direction)
            );
        }
    }

    #[test]
    fn floating_moves_do_not_preview_the_starting_position() {
        let mut native_drag = native(false, rect(), DragScene::default());
        motion(&mut native_drag, 100.0, 50.0);
        assert!(native_drag.preview_target().is_none());

        let mut modifier_drag = DragActor::new(DragDropSettings::default());
        modifier_drag.begin_modifier(
            source(false),
            MouseButton::Left,
            point(100.0, 50.0),
            ModifierDrag::Move(DragScene::default()),
        );
        assert!(modifier_drag.preview_target().is_none());
        motion(&mut modifier_drag, 110.0, 50.0);
        assert!(modifier_drag.preview_target().is_none());
    }

    #[test]
    fn source_tile_edge_is_preview_only_until_pointer_enters_neighbor() {
        let mut drag_scene = scene(frame(200.0, 0.0, 200.0, 100.0));
        drag_scene.source_neighbors[1] = true;
        let mut actor = native(true, rect(), drag_scene.clone());
        // Home is preview-only; mouse-up has no validated operation to commit.
        motion(&mut actor, 199.0, 50.0);
        assert!(actor.intent().is_none());
        assert!(actor.preview_target().is_some());
        assert!(actor.target().is_none());
        assert!(actor.finish(MouseButton::Left).unwrap().target.is_none());

        let mut actor = native(true, rect(), drag_scene);
        motion(&mut actor, 201.0, 50.0);
        assert_eq!(
            actor.intent().unwrap().action,
            WindowDropAction::Insert(Direction::Left)
        );
        let intent = actor.intent().unwrap();
        actor.set_preview(intent, Some(rect()));
        assert!(!motion(&mut actor, 225.0, 50.0));
        assert_eq!(
            actor.intent().unwrap().action,
            WindowDropAction::Insert(Direction::Left)
        );
        assert!(motion(&mut actor, 199.0, 50.0));
        assert!(actor.intent().is_none());
        assert_eq!(actor.preview_target().unwrap().preview_area, rect());
        assert!(actor.finish(MouseButton::Left).unwrap().target.is_none());
    }

    #[test]
    fn unavailable_source_tile_edge_does_not_retry_the_same_move() {
        for ((x, y), direction) in [
            ((1.0, 50.0), Direction::Left),
            ((199.0, 50.0), Direction::Right),
            ((100.0, 1.0), Direction::Up),
            ((100.0, 99.0), Direction::Down),
        ] {
            let mut actor = native(true, rect(), scene_with(vec![]));
            motion(&mut actor, x, y);
            let intent = actor.intent().unwrap();
            assert_eq!(intent.window, w(1));
            assert_eq!(intent.action, WindowDropAction::Move(direction));

            // A rejected preview must terminate the reactor's resolution loop.
            assert!(
                !actor.set_preview(intent, None),
                "retries rejected {direction:?} move"
            );
            assert!(actor.intent().is_none());
            assert!(actor.finish(MouseButton::Left).unwrap().target.is_none());
        }
    }

    #[test]
    fn unavailable_preview_does_not_expose_a_target() {
        let mut actor = native(true, rect(), scene(rect()));
        motion(&mut actor, 1.0, 50.0);
        let intent = actor.intent().unwrap();
        actor.set_preview(intent, None);
        assert!(actor.target().is_none());
        assert!(actor.finish(MouseButton::Left).unwrap().target.is_none());
    }

    #[test]
    fn unavailable_nearest_target_falls_back_to_the_next_target() {
        let nearest = w(2);
        let fallback = w(3);
        let scene = scene_with(vec![
            target(2, frame(220.0, 0.0, 200.0, 100.0)),
            target(3, frame(440.0, 0.0, 200.0, 100.0)),
        ]);
        let mut actor = native(true, rect(), scene);
        motion(&mut actor, 230.0, 50.0);
        let intent = actor.intent().unwrap();
        assert_eq!(intent.window, nearest);
        assert!(actor.set_preview(intent, None));
        assert_eq!(actor.intent().unwrap().window, fallback);
    }

    #[test]
    fn equidistant_outside_targets_keep_scene_order() {
        let scene = scene_with(vec![
            target(2, frame(0.0, 0.0, 100.0, 100.0)),
            target(3, frame(200.0, 0.0, 100.0, 100.0)),
        ]);
        let point = point(150.0, 50.0);
        assert_eq!(
            hit_test(&scene, point, 0.25, MouseDropAction::Swap, None).unwrap().window,
            w(2)
        );
    }

    #[test]
    fn overlapping_targets_prefer_scene_order() {
        let visible = w(2);
        let scene = scene_with(vec![target(2, rect()), target(3, rect())]);
        let intent =
            hit_test(&scene, point(100.0, 50.0), 0.25, MouseDropAction::Swap, None).unwrap();
        assert_eq!(intent.window, visible);
    }

    #[test]
    fn replacing_scene_invalidates_a_validated_preview() {
        let mut actor = native(true, rect(), scene(frame(200.0, 0.0, 200.0, 100.0)));
        motion(&mut actor, 201.0, 50.0);
        let intent = actor.intent().unwrap();
        actor.set_preview(intent, Some(rect()));
        assert!(actor.target().is_some());

        let moved = frame(300.0, 0.0, 200.0, 100.0);
        actor.replace_scene(scene(moved));
        assert!(actor.target().is_none());
        let moved_intent = actor.intent().unwrap();
        assert_eq!(moved_intent.frame, moved);
        actor.set_preview(moved_intent, Some(moved));
        let mut settings = DragDropSettings::default();
        settings.drop_action = MouseDropAction::Stack;
        actor.update_config(settings);
        assert!(actor.intent().is_none());
        assert!(actor.target().is_none());
    }

    #[test]
    fn floating_move_never_builds_a_drop_target() {
        let moved = frame(10.0, 0.0, 200.0, 100.0);
        let mut actor = native(false, moved, scene(rect()));
        motion(&mut actor, 100.0, 50.0);
        assert!(actor.target().is_none());
    }

    #[test]
    fn entering_another_space_targets_that_spaces_scene() {
        let destination = SpaceId::new(2);
        let mut actor = modifier_move(true);
        motion(&mut actor, 100.0, 50.0);
        let intent = actor.intent().unwrap();
        actor.set_preview(intent, Some(rect()));
        assert!(actor.target().is_some());

        let there = frame(1000.0, 0.0, 200.0, 100.0);
        let scene = scene_with(vec![DragSceneTarget {
            window: w(3),
            space: destination,
            frame: there,
        }]);
        actor.update_current_space(Some(destination), scene);
        assert_eq!(actor.source().unwrap().current_space, Some(destination));
        assert!(actor.intent().is_none());
        assert!(actor.target().is_none());

        // The origin space's tile is no longer a target; the destination's is.
        motion(&mut actor, 100.0, 50.0);
        assert!(actor.intent().is_none());
        motion(&mut actor, 1100.0, 50.0);
        let intent = actor.intent().unwrap();
        assert_eq!((intent.window, intent.space), (w(3), destination));
        actor.set_preview(intent, Some(there));
        let target = actor.finish(MouseButton::Left).unwrap().target.unwrap();
        assert_eq!((target.intent.window, target.intent.space), (w(3), destination));
    }

    #[test]
    fn stack_scene_resolves_every_zone_to_swap() {
        let mut scene = scene(rect());
        scene.action_override = Some(WindowDropAction::Swap);
        for point in [point(1.0, 50.0), point(100.0, 50.0)] {
            let intent = hit_test(&scene, point, 0.25, MouseDropAction::Stack, None).unwrap();
            assert_eq!(intent.action, WindowDropAction::Swap);
        }
    }

    #[test]
    fn cancellation_identifies_native_and_modifier_sessions() {
        let mut moved = source(false);
        moved.last_frame = frame(20.0, 20.0, 200.0, 100.0);
        let mut actor = native(false, moved.last_frame, DragScene::default());
        assert_eq!(actor.cancel().unwrap().kind, DragKind::NativeMove);

        actor.begin_modifier(
            moved,
            MouseButton::Left,
            point(10.0, 10.0),
            ModifierDrag::Move(DragScene::default()),
        );
        assert_eq!(actor.cancel().unwrap().kind, DragKind::ModifierMove);
    }

    #[test]
    fn only_the_owning_button_finishes_a_modifier_drag() {
        let mut actor = DragActor::new(DragDropSettings::default());
        actor.begin_modifier(
            source(true),
            MouseButton::Left,
            point(10.0, 10.0),
            ModifierDrag::Move(DragScene::default()),
        );

        assert!(actor.finish(MouseButton::Right).is_none());
        assert!(actor.is_active());
        assert!(actor.finish(MouseButton::Left).is_some());
        assert!(!actor.is_active());
    }
}
