use std::collections::HashSet as StdHashSet;

use cgs::screencapture::cover::{CoverPainter, OpaqueCover};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use crate::actor::app::WindowId;
use crate::common::collections::{HashMap, HashSet};
use crate::model::WindowStore;
use crate::model::hidden_window_placement::{HideCorner, ParkingLocation};
use crate::sys::geometry::{CGRectExt, SameAs};
use crate::sys::screen::{ScreenId, ScreenInfo, SpaceId};
use crate::sys::window_server::{self, WindowServerId};

const MAX_PARKED_OFFSET: f64 = 3.0;

struct ParkedWindow {
    location: ParkingLocation,
    target: CGRect,
    observed: Option<CGRect>,
    /// The app left this target visible once and it was written again.
    retried: bool,
}

impl ParkedWindow {
    fn cover_frame(&self, usable_bottom: f64, physical: CGRect, scale: f64) -> Option<CGRect> {
        let mut target = self.target;
        if self.location.bottom {
            // Anticipate the usual upward clamp while the AX write is in flight.
            target.origin.y = target.origin.y.min(usable_bottom - 64.0);
            target.size.height = self.target.max().y - target.origin.y;
        }
        let corner = self.location.corner;
        let planned = strip(corner, target, physical, scale);
        match self.observed.and_then(|frame| strip(corner, frame, physical, scale)) {
            Some(observed) => Some(planned.map_or(observed, |p| rect_union(p, observed))),
            None => planned,
        }
    }
}

#[derive(Default)]
struct DisplayParking {
    windows: HashMap<WindowId, ParkedWindow>,
    covers: [Option<OpaqueCover>; 4],
}

#[derive(Default)]
pub(super) struct ParkingOccluders {
    physical: HashMap<ScreenId, CGRect>,
    displays: HashMap<(ScreenId, SpaceId), DisplayParking>,
    painter: CoverPainter,
}

impl ParkingOccluders {
    pub(super) fn update_displays(&mut self, screens: &[ScreenInfo], active: &HashSet<SpaceId>) {
        if !cfg!(test) {
            self.physical = screens
                .iter()
                .map(|s| (s.id, objc2_core_graphics::CGDisplayBounds(s.id.as_u32())))
                .collect();
        }
        self.retire(screens, active);
    }

    pub(super) fn retire(&mut self, screens: &[ScreenInfo], active: &HashSet<SpaceId>) {
        self.displays.retain(|&(id, space), _| {
            active.contains(&space) && screens.iter().any(|s| s.id == id && s.space == Some(space))
        });
        if self.displays.is_empty() {
            self.painter.cancel();
        }
    }

    pub(super) fn clear(&mut self) {
        self.displays.clear();
        self.painter.cancel();
    }

    pub(super) fn hide(&mut self) {
        for display in self.displays.values_mut() {
            display.covers = [const { None }; 4];
        }
        self.painter.cancel();
    }

    pub(super) fn physical_bounds(&self, screen: &ScreenInfo) -> CGRect {
        self.physical.get(&screen.id).copied().unwrap_or(screen.frame)
    }

    pub(super) fn known_physical_bounds(&self, id: ScreenId) -> Option<CGRect> {
        self.physical.get(&id).copied()
    }

    pub(super) fn is_parked(
        &self,
        screen: &ScreenInfo,
        space: SpaceId,
        id: WindowId,
        frame: CGRect,
    ) -> bool {
        self.displays
            .get(&(screen.id, space))
            .and_then(|display| display.windows.get(&id))
            .is_some_and(|window| {
                at_edge(window.location.corner, frame, self.physical_bounds(screen))
            })
    }

    pub(super) fn refresh_backgrounds(&mut self, windows: &WindowStore) {
        if cfg!(test) || self.displays.is_empty() {
            return;
        }
        let mut covers = Vec::new();
        let mut parked = StdHashSet::new();
        for (&(id, _), display) in &self.displays {
            parked.extend(
                display.windows.keys().filter_map(|wid| {
                    windows.window(*wid)?.info.sys_id.map(WindowServerId::as_u32)
                }),
            );
            covers.extend(display.covers.iter().flatten().map(|cover| (id.as_u32(), cover)));
        }
        let managed = windows
            .iter_windows()
            .filter_map(|(_, w)| w.info.sys_id.map(WindowServerId::as_u32))
            .collect();
        self.painter.schedule(covers, parked, managed);
    }

    pub(super) fn reorder(&mut self, id: WindowServerId) { self.painter.reorder(id.as_u32()); }

    pub(super) fn desktop_changed(&mut self) { self.painter.desktop_changed(); }

    pub(super) fn reconcile(
        &mut self,
        screen: &ScreenInfo,
        space: SpaceId,
        windows: Vec<(WindowId, ParkingLocation, CGRect)>,
        store: &WindowStore,
    ) {
        let key = (screen.id, space);
        if windows.is_empty() {
            if self.displays.remove(&key).is_some() {
                if self.displays.is_empty() {
                    self.painter.cancel();
                } else {
                    self.refresh_backgrounds(store);
                }
            }
            return;
        }
        let physical = self.physical_bounds(screen);
        let display = self.displays.entry(key).or_default();
        let previous = std::mem::take(&mut display.windows);
        display.windows = windows
            .into_iter()
            .map(|(id, location, target)| {
                let old = previous.get(&id);
                let observed = old
                    .filter(|old| old.location.corner == location.corner)
                    .and_then(|old| old.observed);
                // A new target earns its own retry.
                let retried = old.is_some_and(|old| old.retried && old.target.same_as(target));
                (id, ParkedWindow {
                    location,
                    target,
                    observed,
                    retried,
                })
            })
            .collect();
        display.update_covers(screen, physical);
        self.refresh_backgrounds(store);
    }

    /// Claims the one retry of a park the app left visible. Only the current
    /// target qualifies, so a superseded write is never retried.
    pub(super) fn claim_retry(
        &mut self,
        screen: &ScreenInfo,
        space: SpaceId,
        id: WindowId,
        target: CGRect,
    ) -> bool {
        let Some(window) = self
            .displays
            .get_mut(&(screen.id, space))
            .and_then(|display| display.windows.get_mut(&id))
            .filter(|window| !window.retried && window.target.same_as(target))
        else {
            return false;
        };
        window.retried = true;
        true
    }

    pub(super) fn observe(
        &mut self,
        screen: &ScreenInfo,
        space: SpaceId,
        id: WindowId,
        server_id: WindowServerId,
        ax_frame: CGRect,
        store: &WindowStore,
    ) -> bool {
        let physical = self.physical_bounds(screen);
        let Some(display) = self.displays.get_mut(&(screen.id, space)) else {
            return false;
        };
        let Some(window) = display.windows.get_mut(&id) else {
            return false;
        };
        // AppKit and WindowServer can disagree after AX moves a window beyond a display edge.
        let frame = window_server::get_window_frame(server_id).unwrap_or(ax_frame);
        let corner = window.location.corner;
        let is_parked = |f| {
            at_edge(corner, f, physical)
                && self
                    .physical
                    .values()
                    .all(|other| *other == physical || f.intersection(other).area() == 0.0)
        };
        let native_parked = is_parked(frame);
        let accept = native_parked && is_parked(ax_frame);
        let observed = native_parked.then_some(frame);
        if window.observed != observed {
            let (scale, bottom) = (screen.backing_scale.max(1.0), screen.frame.max().y);
            let old = window.cover_frame(bottom, physical, scale);
            window.observed = observed;
            if old != window.cover_frame(bottom, physical, scale) {
                display.update_covers(screen, physical);
                self.refresh_backgrounds(store);
            } else {
                // The planned strip may already have the right size even
                // though the window only just reached its parking position.
                self.reorder(server_id);
            }
        }
        accept
    }
}

impl DisplayParking {
    fn cover_frames(
        &self,
        usable_bottom: f64,
        physical: CGRect,
        scale: f64,
    ) -> [Option<CGRect>; 4] {
        let mut strips = [None; 4];
        for window in self.windows.values() {
            if let Some(frame) = window.cover_frame(usable_bottom, physical, scale) {
                let slot = &mut strips[window.location.index()];
                *slot = Some(slot.map_or(frame, |old| rect_union(old, frame)));
            }
        }
        strips
    }

    fn update_covers(&mut self, screen: &ScreenInfo, physical: CGRect) {
        if cfg!(test) {
            return;
        }
        let scale = screen.backing_scale.max(1.0);
        let strips = self.cover_frames(screen.frame.max().y, physical, scale);
        for (slot, frame) in self.covers.iter_mut().zip(strips) {
            *slot = frame.map(|frame| {
                slot.take()
                    .filter(|cover| cover.matches(frame, physical, scale))
                    .unwrap_or_else(|| OpaqueCover::new(frame, physical, scale))
            });
        }
    }
}

fn at_edge(corner: HideCorner, frame: CGRect, physical: CGRect) -> bool {
    let offset = match corner {
        HideCorner::BottomLeft => frame.max().x - physical.min().x,
        HideCorner::BottomRight => physical.max().x - frame.min().x,
    };
    offset.abs() <= MAX_PARKED_OFFSET
        && frame.max().y > physical.min().y
        && frame.min().y < physical.max().y + MAX_PARKED_OFFSET
}

fn rect_union(a: CGRect, b: CGRect) -> CGRect {
    let min = CGPoint::new(a.min().x.min(b.min().x), a.min().y.min(b.min().y));
    let max = CGPoint::new(a.max().x.max(b.max().x), a.max().y.max(b.max().y));
    CGRect::new(min, CGSize::new(max.x - min.x, max.y - min.y))
}

fn strip(corner: HideCorner, frame: CGRect, physical: CGRect, scale: f64) -> Option<CGRect> {
    let exposed = frame.intersection(&physical);
    if exposed.area() == 0.0 || !at_edge(corner, frame, physical) {
        return None;
    }
    let origin = physical.min();
    // Round outwards so even a partial backing pixel is fully covered.
    let x = origin.x + ((exposed.min().x - origin.x) * scale).floor() / scale;
    let end_x = origin.x + ((exposed.max().x - origin.x) * scale).ceil() / scale;
    let y = origin.y + ((exposed.min().y - origin.y) * scale).floor() / scale;
    let end_y = origin.y + ((exposed.max().y - origin.y) * scale).ceil() / scale;
    Some(CGRect::new(CGPoint::new(x, y), CGSize::new(end_x - x, end_y - y)).intersection(&physical))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_includes_the_widest_and_highest_corrections_at_the_same_corner() {
        let rect = |x, y, w, h| CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));
        let physical = rect(-1000., -800., 1000., 800.);
        let corner = ParkingLocation {
            corner: HideCorner::BottomRight,
            bottom: true,
        };
        let target = rect(-1., -1., 400., 500.);
        let mut display = DisplayParking::default();
        for (index, observed) in [
            (1, rect(-1., -92.25, 400., 500.)),
            (2, rect(-2.25, -40., 400., 500.)),
        ] {
            display.windows.insert(WindowId::new(1, index), ParkedWindow {
                location: corner,
                target,
                observed: Some(observed),
                retried: false,
            });
        }

        let covers: Vec<_> = display.cover_frames(0., physical, 2.).into_iter().flatten().collect();
        assert_eq!(covers, [rect(-2.5, -92.5, 2.5, 92.5)]);
    }
}
