use objc2_core_foundation::{CGPoint, CGRect, CGSize};

use crate::common::config::ScrollingOrientation;
use crate::sys::geometry::{CGRectExt, Round};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HideCorner {
    BottomLeft,
    #[default]
    BottomRight,
}

impl HideCorner {
    pub fn opposite(self) -> Self {
        match self {
            Self::BottomLeft => Self::BottomRight,
            Self::BottomRight => Self::BottomLeft,
        }
    }
}

/// Physical scrolling constraint, prepared once from the display topology.
/// Free edges retain one point; edges facing another display contain the window.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScrollingDisplayBounds {
    screen: CGRect,
    orientation: ScrollingOrientation,
    start: bool,
    end: bool,
}

impl ScrollingDisplayBounds {
    pub(crate) fn for_screen(
        screen: CGRect,
        screens: impl IntoIterator<Item = CGRect>,
        orientation: ScrollingOrientation,
    ) -> Option<Self> {
        let horizontal = orientation == ScrollingOrientation::Horizontal;
        let mut bounds = Self {
            screen,
            orientation,
            start: false,
            end: false,
        };
        for other in screens.into_iter().filter(|other| *other != screen) {
            if horizontal {
                if other.max().y <= screen.origin.y || other.origin.y >= screen.max().y {
                    continue;
                }
                bounds.start |= other.origin.x < screen.origin.x;
                bounds.end |= other.max().x > screen.max().x;
            } else {
                if other.max().x <= screen.origin.x || other.origin.x >= screen.max().x {
                    continue;
                }
                bounds.start |= other.origin.y < screen.origin.y;
                bounds.end |= other.max().y > screen.max().y;
            }
        }
        Some(bounds)
    }

    pub(crate) fn pre_resize_origin(
        self,
        current: CGRect,
        target: CGRect,
    ) -> Option<Option<CGPoint>> {
        let horizontal = self.orientation == ScrollingOrientation::Horizontal;
        let primary_origin = |frame: CGRect| {
            if horizontal {
                frame.origin.x
            } else {
                frame.origin.y
            }
        };
        let primary_max = |frame: CGRect| {
            if horizontal {
                frame.max().x
            } else {
                frame.max().y
            }
        };
        let primary_size = |frame: CGRect| {
            if horizontal {
                frame.size.width
            } else {
                frame.size.height
            }
        };
        let screen_start = primary_origin(self.screen);
        let screen_end = primary_max(self.screen);
        let w = primary_size(current).max(primary_size(target));
        let safe =
            |x: f64| x >= screen_start && x < screen_end && (!self.end || x + w <= screen_end);
        match (safe(primary_origin(current)), safe(primary_origin(target))) {
            (true, true) => None,
            (false, true) => Some(Some(target.origin)),
            (true, false) => Some(None),
            (false, false) => Some(Some(if self.end {
                self.screen.origin
            } else if primary_max(current) <= screen_start + HiddenWindowPlacement::REVEAL_PX + 1.0
            {
                if horizontal {
                    CGPoint::new(
                        screen_end - HiddenWindowPlacement::REVEAL_PX,
                        self.screen.origin.y,
                    )
                } else {
                    CGPoint::new(
                        self.screen.origin.x,
                        screen_end - HiddenWindowPlacement::REVEAL_PX,
                    )
                }
            } else if horizontal {
                let y = current.origin.y.clamp(
                    self.screen.origin.y,
                    (self.screen.max().y - current.size.height).max(self.screen.origin.y),
                );
                CGPoint::new(screen_start, y)
            } else {
                let x = current.origin.x.clamp(
                    self.screen.origin.x,
                    (self.screen.max().x - current.size.width).max(self.screen.origin.x),
                );
                CGPoint::new(x, screen_start)
            })),
        }
    }

    pub(crate) fn apply(self, mut frame: CGRect) -> CGRect {
        if self.orientation == ScrollingOrientation::Horizontal {
            let left = if self.start {
                self.screen.origin.x
            } else {
                self.screen.origin.x - frame.size.width + HiddenWindowPlacement::REVEAL_PX
            };
            let right = if self.end {
                (self.screen.max().x - frame.size.width).max(self.screen.origin.x)
            } else {
                self.screen.max().x - HiddenWindowPlacement::REVEAL_PX
            };
            frame.origin.x = frame.origin.x.clamp(left.min(right), right);
            frame.origin.y = frame.origin.y.clamp(
                self.screen.origin.y,
                (self.screen.max().y - frame.size.height).max(self.screen.origin.y),
            );
        } else {
            let top = if self.start {
                self.screen.origin.y
            } else {
                self.screen.origin.y - frame.size.height + HiddenWindowPlacement::REVEAL_PX
            };
            let bottom = if self.end {
                (self.screen.max().y - frame.size.height).max(self.screen.origin.y)
            } else {
                self.screen.max().y - HiddenWindowPlacement::REVEAL_PX
            };
            frame.origin.y = frame.origin.y.clamp(top.min(bottom), bottom);
            frame.origin.x = frame.origin.x.clamp(
                self.screen.origin.x,
                (self.screen.max().x - frame.size.width).max(self.screen.origin.x),
            );
        }
        frame
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ParkingLocation {
    pub corner: HideCorner,
    pub bottom: bool,
}

impl ParkingLocation {
    pub(crate) fn index(self) -> usize {
        2 * usize::from(self.bottom) + usize::from(self.corner == HideCorner::BottomRight)
    }
}

/// Pure geometry used to place inactive-workspace windows just offscreen.
pub struct HiddenWindowPlacement;

impl HiddenWindowPlacement {
    pub(crate) const REVEAL_PX: f64 = 1.0;
    const VISIBLE_THRESHOLD_PX: f64 = 3.0;

    fn rect_for_corner(screen: CGRect, window: CGRect, corner: HideCorner) -> CGRect {
        let x = match corner {
            HideCorner::BottomLeft => screen.origin.x - window.size.width + Self::REVEAL_PX,
            HideCorner::BottomRight => screen.max().x - Self::REVEAL_PX,
        };
        CGRect::new(CGPoint::new(x, screen.max().y - Self::REVEAL_PX), window.size)
    }

    fn intersection_area(a: CGRect, b: CGRect) -> f64 {
        let width = (a.max().x.min(b.max().x) - a.origin.x.max(b.origin.x)).max(0.0);
        let height = (a.max().y.min(b.max().y) - a.origin.y.max(b.origin.y)).max(0.0);
        width * height
    }

    /// Physical x bounds (so a side Dock never pushes slivers inward) with usable y bounds.
    pub(crate) fn parking_bounds(physical: CGRect, usable: CGRect) -> CGRect {
        CGRect::new(
            CGPoint::new(physical.origin.x, usable.origin.y),
            CGSize::new(physical.size.width, usable.size.height),
        )
        .intersection(&physical)
    }

    pub(crate) fn calculate(
        screen: CGRect,
        window: CGRect,
        preferred_corner: HideCorner,
        other_screens: &[CGRect],
    ) -> (CGRect, ParkingLocation) {
        let overlap = |candidate: &CGRect| {
            other_screens
                .iter()
                .filter(|other| !other.contains_rect(screen))
                .map(|other| Self::intersection_area(*candidate, *other))
                .sum::<f64>()
        };
        // A bottom corner lands on any display stacked below; parking just past the
        // side edge, top-aligned and no taller than the display, avoids that.
        let corners = [preferred_corner, preferred_corner.opposite()];
        [true, false]
            .into_iter()
            .flat_map(|bottom| {
                corners.map(|corner| {
                    let mut frame = Self::rect_for_corner(screen, window, corner);
                    if !bottom {
                        frame.origin.y = screen.origin.y;
                        frame.size.height = window.size.height.min(screen.size.height);
                    }
                    (frame, ParkingLocation { corner, bottom })
                })
            })
            // Score each candidate once; a comparator otherwise rescans all
            // displays for the current best candidate on every comparison.
            .map(|candidate| (candidate, overlap(&candidate.0)))
            .min_by(|(_, a), (_, b)| a.total_cmp(b))
            .map(|(candidate, _)| candidate)
            .expect("four parking candidates")
    }

    pub(crate) fn calculate_resized(
        screen: CGRect,
        original: CGRect,
        size: CGSize,
        screens: &[CGRect],
    ) -> Option<(CGRect, ParkingLocation)> {
        let (target, location) = Self::calculate(
            screen,
            CGRect::new(original.origin, size),
            HideCorner::BottomRight,
            screens,
        );
        // AX may move before resizing, or retain the original size if a setter
        // fails. Leave the resize for activation if either footprint could show.
        let footprint = CGRect::new(
            target.origin,
            CGSize::new(
                size.width.max(original.size.width),
                size.height.max(original.size.height),
            ),
        )
        .round();
        let exposed = screen.intersection(&footprint);
        (target.size == size
            && (exposed.size.width <= Self::REVEAL_PX || exposed.size.height == 0.0)
            && screens.iter().all(|display| {
                display.contains_rect(screen) || Self::intersection_area(*display, footprint) == 0.0
            }))
        .then_some((target, location))
    }

    pub fn is_hidden(screen: CGRect, window: CGRect, other_screens: &[CGRect]) -> bool {
        // Most parked windows expose at most a pixel. Check that inexpensive
        // case before evaluating parking candidates against every other display.
        let visible_width =
            (window.max().x.min(screen.max().x) - window.origin.x.max(screen.origin.x)).max(0.0);
        let visible_height =
            (window.max().y.min(screen.max().y) - window.origin.y.max(screen.origin.y)).max(0.0);
        visible_width <= Self::VISIBLE_THRESHOLD_PX
            || visible_height <= Self::VISIBLE_THRESHOLD_PX
            || [HideCorner::BottomLeft, HideCorner::BottomRight]
                .into_iter()
                .any(|corner| Self::calculate(screen, window, corner, other_screens).0 == window)
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CGPoint, CGSize};

    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CGRect {
        CGRect::new(CGPoint::new(x, y), CGSize::new(width, height))
    }

    #[test]
    fn vertical_scrolling_bounds_follow_vertical_edges() {
        let screen = rect(0.0, 0.0, 1000.0, 800.0);
        let below = rect(0.0, 800.0, 1000.0, 800.0);
        let bounds =
            ScrollingDisplayBounds::for_screen(screen, [below], ScrollingOrientation::Vertical)
                .unwrap();
        let frame = bounds.apply(rect(100.0, 900.0, 200.0, 100.0));
        assert_eq!(frame.origin.y, 700.0);
        let frame = bounds.apply(rect(-500.0, 100.0, 200.0, 100.0));
        assert_eq!(frame.origin.x, 0.0);

        let bounds =
            ScrollingDisplayBounds::for_screen(screen, [], ScrollingOrientation::Vertical).unwrap();
        let frame = bounds.apply(rect(100.0, 900.0, 200.0, 100.0));
        assert_eq!(frame.origin.y, 799.0);
        let frame = bounds.apply(rect(100.0, -900.0, 200.0, 100.0));
        assert_eq!(frame.origin.y, -99.0);
    }

    #[test]
    fn scrolling_retains_its_display_across_topologies_and_rounding() {
        let screen = rect(-1200.5, -900.5, 1000.0, 800.0);
        for neighbor in [
            rect(-1200.5, -1900.5, 1500.0, 1000.0),
            rect(-1200.5, -100.5, 1500.0, 1000.0),
            rect(-2200.5, -900.5, 1000.0, 800.0),
            rect(-200.5, -900.5, 1000.0, 800.0),
            rect(-250.5, -150.5, 1000.0, 800.0),
        ] {
            let bounds = ScrollingDisplayBounds::for_screen(
                screen,
                [neighbor],
                ScrollingOrientation::Horizontal,
            )
            .unwrap();
            for scale in [1.0_f64, 2.0] {
                for x in [-3000.25, -1250.25, -200.25, 1000.25] {
                    let frame =
                        bounds.apply(rect((x * scale).round() / scale, -900.5, 499.5, 700.0));
                    let own = HiddenWindowPlacement::intersection_area(screen, frame);
                    assert!(own > 0.0);
                    assert!(HiddenWindowPlacement::intersection_area(neighbor, frame) <= own);
                }
            }
        }
    }

    #[test]
    fn anchors_to_requested_corner() {
        let (hidden, _) = HiddenWindowPlacement::calculate(
            rect(0.0, 0.0, 1000.0, 800.0),
            rect(10.0, 20.0, 200.0, 100.0),
            HideCorner::BottomRight,
            &[],
        );
        assert_eq!(hidden, rect(999.0, 799.0, 200.0, 100.0));
    }

    #[test]
    fn avoids_an_adjacent_monitor() {
        let screen = rect(0.0, 0.0, 1000.0, 800.0);
        let (hidden, _) = HiddenWindowPlacement::calculate(
            screen,
            rect(0.0, 0.0, 200.0, 100.0),
            HideCorner::BottomRight,
            &[rect(1000.0, 0.0, 1000.0, 800.0)],
        );
        assert_eq!(hidden.origin.x, -199.0);
    }

    #[test]
    fn parking_resize_requires_room_for_both_sizes() {
        let screen = rect(0., 0., 1000., 800.);
        let right = rect(1000., 0., 900., 800.);
        let window = rect(10., 20., 600., 300.);
        let bigger = CGSize::new(700., 400.);
        let (parked, _) =
            HiddenWindowPlacement::calculate_resized(screen, window, bigger, &[right]).unwrap();
        assert_eq!(parked, rect(-699., 799., 700., 400.));
        let smaller = CGSize::new(500., 200.);
        assert!(
            HiddenWindowPlacement::calculate_resized(screen, window, smaller, &[right]).is_none()
        );
    }

    #[test]
    fn parks_beside_the_display_when_another_display_sits_below() {
        let upper = rect(81.0, -1049.0, 1920.0, 1049.0);
        let usable = rect(81.0, -1017.0, 1860.0, 1017.0);
        let lower = rect(0.0, 0.0, 2056.0, 1289.0);
        let window = rect(16.0, 100.0, 1007.0, 1219.0);
        let parking = HiddenWindowPlacement::parking_bounds(upper, usable);
        let (hidden, _) =
            HiddenWindowPlacement::calculate(parking, window, HideCorner::BottomRight, &[
                upper, lower,
            ]);
        assert_eq!(hidden, rect(2000.0, -1017.0, 1007.0, 1017.0));
        assert!(HiddenWindowPlacement::is_hidden(parking, hidden, &[
            upper, lower
        ]));
    }
}
