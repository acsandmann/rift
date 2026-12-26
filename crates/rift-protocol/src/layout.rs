use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Orientation {
    #[default]
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

/// Directional distance in screen coordinates, where Y increases downward.
pub trait DirectionalDistance {
    fn distance_in_direction(self, target: Self, direction: Direction) -> Option<f64>;
}

impl DirectionalDistance for (f64, f64) {
    fn distance_in_direction(self, target: Self, direction: Direction) -> Option<f64> {
        let distance = match direction {
            Direction::Left => self.0 - target.0,
            Direction::Right => target.0 - self.0,
            Direction::Up => self.1 - target.1,
            Direction::Down => target.1 - self.1,
        };
        (distance >= 0.0).then_some(distance)
    }
}

impl Direction {
    pub fn orientation(self) -> Orientation {
        match self {
            Self::Left | Self::Right => Orientation::Horizontal,
            Self::Up | Self::Down => Orientation::Vertical,
        }
    }

    pub const fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Up => Self::Down,
            Self::Down => Self::Up,
        }
    }
}

impl std::str::FromStr for Direction {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let value = value.trim().to_ascii_lowercase();
        Self::deserialize(serde::de::value::StrDeserializer::<serde::de::value::Error>::new(&value))
            .map_err(|err| err.to_string())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResizeOrientation {
    #[default]
    Horizontal,
    Vertical,
    Smart,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayoutKind {
    #[default]
    Horizontal,
    Vertical,
    HorizontalStack,
    VerticalStack,
}

impl LayoutKind {
    pub const fn from(orientation: Orientation) -> Self {
        match orientation {
            Orientation::Horizontal => Self::Horizontal,
            Orientation::Vertical => Self::Vertical,
        }
    }

    pub const fn stack_with_offset(orientation: Orientation) -> Self {
        match orientation {
            Orientation::Horizontal => Self::HorizontalStack,
            Orientation::Vertical => Self::VerticalStack,
        }
    }

    pub const fn is_stacked(self) -> bool {
        matches!(self, Self::HorizontalStack | Self::VerticalStack)
    }

    pub const fn orientation(self) -> Orientation {
        match self {
            Self::Horizontal | Self::HorizontalStack => Orientation::Horizontal,
            Self::Vertical | Self::VerticalStack => Orientation::Vertical,
        }
    }

    pub const fn is_group(self) -> bool { self.is_stacked() }
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Eq,
    PartialEq,
    Serialize,
    Deserialize,
    rift_config_derive::ConfigEnum,
)]
#[serde(rename_all = "snake_case")]
pub enum LayoutMode {
    #[default]
    /// Arrange windows in adjustable rows and columns.
    Traditional,
    /// Split available space as windows are added.
    #[setting(label = "BSP")]
    Bsp,
    /// Overlap windows while keeping each one visible.
    Stack,
    /// Keep primary windows large with the rest beside them.
    MasterStack,
    /// Arrange windows in a horizontally scrolling strip.
    Scrolling,
    /// Move and resize windows without automatic tiling.
    Floating,
}

impl fmt::Display for LayoutMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Traditional => "traditional",
            Self::Bsp => "bsp",
            Self::Stack => "stack",
            Self::MasterStack => "master_stack",
            Self::Scrolling => "scrolling",
            Self::Floating => "floating",
        })
    }
}

impl std::str::FromStr for LayoutMode {
    type Err = serde::de::value::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::deserialize(serde::de::value::BorrowedStrDeserializer::new(value))
    }
}
