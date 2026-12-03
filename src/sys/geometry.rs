//! converting between different binding's geometry types

use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use serde::{Deserialize, Deserializer, Serialize};
use serde_with::{DeserializeAs, SerializeAs};

pub trait Round {
    fn round(&self) -> Self;
}

impl Round for CGRect {
    fn round(&self) -> Self {
        let min_rounded = self.min().round();
        let max_rounded = self.max().round();
        CGRect {
            origin: min_rounded,
            size: CGSize {
                width: max_rounded.x - min_rounded.x,
                height: max_rounded.y - min_rounded.y,
            },
        }
    }
}

impl Round for CGPoint {
    fn round(&self) -> Self {
        CGPoint {
            x: self.x.round(),
            y: self.y.round(),
        }
    }
}

impl Round for CGSize {
    fn round(&self) -> Self {
        CGSize {
            width: self.width.round(),
            height: self.height.round(),
        }
    }
}

pub trait IsWithin {
    fn is_within(&self, how_much: f64, other: Self) -> bool;
}

impl IsWithin for CGRect {
    fn is_within(&self, how_much: f64, other: Self) -> bool {
        self.origin.is_within(how_much, other.origin) && self.size.is_within(how_much, other.size)
    }
}

impl IsWithin for CGPoint {
    fn is_within(&self, how_much: f64, other: Self) -> bool {
        self.x.is_within(how_much, other.x) && self.y.is_within(how_much, other.y)
    }
}

impl IsWithin for CGSize {
    fn is_within(&self, how_much: f64, other: Self) -> bool {
        self.width.is_within(how_much, other.width) && self.height.is_within(how_much, other.height)
    }
}

impl IsWithin for f64 {
    fn is_within(&self, how_much: f64, other: Self) -> bool { (self - other).abs() < how_much }
}

pub trait SameAs: IsWithin + Sized {
    fn same_as(&self, other: Self) -> bool { self.is_within(0.1, other) }
}

impl SameAs for CGRect {}
impl SameAs for CGPoint {}
impl SameAs for CGSize {}

pub trait CGRectExt {
    fn intersection(&self, other: &Self) -> Self;
    fn contains(&self, point: CGPoint) -> bool;
    fn contains_rect(&self, other: Self) -> bool;
    fn area(&self) -> f64;
}

impl CGRectExt for CGRect {
    fn intersection(&self, other: &Self) -> Self {
        let min_x = f64::max(self.min().x, other.min().x);
        let max_x = f64::min(self.max().x, other.max().x);
        let min_y = f64::max(self.min().y, other.min().y);
        let max_y = f64::min(self.max().y, other.max().y);
        CGRect {
            origin: CGPoint::new(min_x, min_y),
            size: CGSize::new(f64::max(max_x - min_x, 0.), f64::max(max_y - min_y, 0.)),
        }
    }

    fn contains(&self, point: CGPoint) -> bool {
        (self.min().x..=self.max().x).contains(&point.x)
            && (self.min().y..=self.max().y).contains(&point.y)
    }

    fn contains_rect(&self, other: Self) -> bool {
        self.min().x <= other.min().x
            && self.min().y <= other.min().y
            && self.max().x >= other.max().x
            && self.max().y >= other.max().y
    }

    fn area(&self) -> f64 { self.size.width * self.size.height }
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CGRect")]
pub struct CGRectDef {
    #[serde(with = "CGPointDef")]
    pub origin: CGPoint,
    #[serde(with = "CGSizeDef")]
    pub size: CGSize,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CGPoint")]
pub struct CGPointDef {
    pub x: f64,
    pub y: f64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CGSize")]
pub struct CGSizeDef {
    pub width: f64,
    pub height: f64,
}

impl SerializeAs<CGRect> for CGRectDef {
    fn serialize_as<S>(value: &CGRect, serializer: S) -> Result<S::Ok, S::Error>
    where S: serde::Serializer {
        CGRectDef::serialize(value, serializer)
    }
}

impl<'de> DeserializeAs<'de, CGRect> for CGRectDef {
    fn deserialize_as<D>(deserializer: D) -> Result<CGRect, D::Error>
    where D: Deserializer<'de> {
        CGRectDef::deserialize(deserializer)
    }
}

/// Project an intended floating frame into a display, keeping the title bar
/// reachable even when application minimum dimensions exceed the viewport.
pub(crate) fn frame_on_display(
    mut frame: CGRect,
    source: Option<CGRect>,
    target: CGRect,
    minimum: CGSize,
) -> CGRect {
    frame.size.width = frame.size.width.min(target.size.width).max(minimum.width);
    frame.size.height = frame.size.height.min(target.size.height).max(minimum.height);
    if let Some(source) = source.filter(|s| s.size.width > 0. && s.size.height > 0.) {
        frame.origin.x = target.origin.x
            + (frame.origin.x - source.origin.x) * target.size.width / source.size.width;
        frame.origin.y = target.origin.y
            + (frame.origin.y - source.origin.y) * target.size.height / source.size.height;
    } else {
        frame.origin.x = target.mid().x - frame.size.width / 2.;
        frame.origin.y = target.mid().y - frame.size.height / 2.;
    }
    frame.origin.x = frame.origin.x.clamp(
        target.origin.x,
        (target.max().x - frame.size.width).max(target.origin.x),
    );
    frame.origin.y = frame.origin.y.clamp(
        target.origin.y,
        (target.max().y - frame.size.height).max(target.origin.y),
    );
    frame
}
