//! Size constraints for split children.
//!
//! Each child slot of a split carries a [`SizeWeight`]: how the solver sizes
//! that slot along the split axis. The tree stores these relative
//! constraints and no solved cell rectangles. Every constraint solves to
//! whole cells.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A relative share of leftover space, used by [`SizeConstraint::Flex`].
///
/// Two flex children with weights 2 and 1 receive two thirds and one third of
/// the space remaining after fixed and percent children are placed.
pub type FlexWeight = u32;

/// How a split child claims cells along the split axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SizeConstraint {
    /// A weighted share of the space left over after `Fixed` and `Percent`
    /// children are placed.
    Flex(FlexWeight),
    /// A percentage (1–100) of the parent's axis, floored to whole cells.
    Percent(u8),
    /// An exact number of cells.
    Fixed(u16),
    /// A floor: behaves like `Flex(1)` but never solves below this many cells.
    Minimum(u16),
    /// A target honored when slack allows: behaves like `Flex(1)` that aims
    /// for this many cells.
    Preferred(u16),
}

/// A constraint value the validated constructors reject.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ConstraintError {
    /// The flex weight is `0`.
    #[error("flex weight must be at least 1")]
    ZeroFlexWeight,
    /// The percentage is outside 1–100; `received_percent` is the rejected value.
    #[error("percent must be between 1 and 100, got {received_percent}")]
    PercentOutOfRange { received_percent: u8 },
    /// The fixed size is `0` cells.
    #[error("fixed size must be at least one cell")]
    ZeroFixedCellCount,
}

impl SizeConstraint {
    /// A validated weighted share. Weights start at 1.
    ///
    /// # Errors
    ///
    /// [`ConstraintError::ZeroFlexWeight`] when `flex_weight` is zero.
    pub fn from_flex_weight(flex_weight: FlexWeight) -> Result<Self, ConstraintError> {
        if flex_weight == 0 {
            Err(ConstraintError::ZeroFlexWeight)
        } else {
            Ok(Self::Flex(flex_weight))
        }
    }

    /// A validated percentage of the parent axis (1–100).
    ///
    /// # Errors
    ///
    /// [`ConstraintError::PercentOutOfRange`] when outside 1–100.
    pub fn from_percent(percent_value: u8) -> Result<Self, ConstraintError> {
        if (1..=100).contains(&percent_value) {
            Ok(Self::Percent(percent_value))
        } else {
            Err(ConstraintError::PercentOutOfRange {
                received_percent: percent_value,
            })
        }
    }

    /// A validated exact size in cells (at least one).
    ///
    /// # Errors
    ///
    /// [`ConstraintError::ZeroFixedCellCount`] when `cell_count` is zero.
    pub fn from_fixed_cell_count(cell_count: u16) -> Result<Self, ConstraintError> {
        if cell_count == 0 {
            Err(ConstraintError::ZeroFixedCellCount)
        } else {
            Ok(Self::Fixed(cell_count))
        }
    }
}

/// The complete sizing instruction for one split child.
///
/// `primary_constraint` picks the distribution strategy; `minimum_cell_count` and
/// `preferred_cell_count` overlay a
/// floor and a target on top of any primary; `resize_offset_parts_per_million` is
/// the accumulated user resize, applied after the primary distribution and the
/// target on every solve, at any terminal size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SizeWeight {
    /// The distribution strategy for this child.
    pub primary_constraint: SizeConstraint,
    /// Floor in cells along the split axis: a guaranteed minimum applied
    /// after the primary distribution, whatever the primary is. Combinable
    /// with `preferred_cell_count` — both overlays may be set at once.
    pub minimum_cell_count: Option<u16>,
    /// Target in cells along the split axis, honored only with slack that
    /// flexible siblings can give after the primary distribution and
    /// without pushing anyone below a floor. Combinable with
    /// `minimum_cell_count`.
    pub preferred_cell_count: Option<u16>,
    /// Accumulated user-resize offset in parts per million of the cells the
    /// split distributes among its children, applied after
    /// `primary_constraint` and the `preferred_cell_count` target: a pane at
    /// `preferred 20` with a share of `250000` grows by a quarter of its
    /// split's cells when its sibling has the room.
    pub resize_offset_parts_per_million: i32,
}

impl SizeWeight {
    /// A weight using `primary_constraint` with no overlays and no resize offset.
    #[must_use]
    pub fn from_primary_constraint(primary_constraint: SizeConstraint) -> Self {
        Self {
            primary_constraint,
            minimum_cell_count: None,
            preferred_cell_count: None,
            resize_offset_parts_per_million: 0,
        }
    }
}

/// The whole-cell resize offset `resize_offset_parts_per_million` names of
/// `available_cell_count` cells, rounded half away from zero.
///
/// `250000` of 80 cells → 20. `31250` of 80 cells → 3. `-31250` of 80 cells →
/// -3.
#[must_use]
pub fn compute_resize_offset_cell_count(
    resize_offset_parts_per_million: i32,
    available_cell_count: u16,
) -> i64 {
    let scaled_offset =
        i64::from(resize_offset_parts_per_million) * i64::from(available_cell_count);
    if scaled_offset >= 0 {
        (scaled_offset + 500_000) / 1_000_000
    } else {
        -((-scaled_offset + 500_000) / 1_000_000)
    }
}

/// The share of `available_cell_count` cells `resize_offset_cell_count`
/// stands for, in parts per million, rounded half away from zero and clamped
/// to the `i32` range. Zero cells, or zero available cells, → 0.
///
/// 20 of 80 cells → `250000`. -2 of 80 cells → `-25000`.
#[must_use]
pub fn compute_resize_offset_parts_per_million(
    resize_offset_cell_count: i64,
    available_cell_count: u16,
) -> i32 {
    if available_cell_count == 0 {
        return 0;
    }
    let scaled_offset = i128::from(resize_offset_cell_count) * 1_000_000;
    let available_cell_count = i128::from(available_cell_count);
    let rounded_offset = if scaled_offset >= 0 {
        (scaled_offset + available_cell_count / 2) / available_cell_count
    } else {
        -((-scaled_offset + available_cell_count / 2) / available_cell_count)
    };
    rounded_offset.clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32
}

impl Default for SizeWeight {
    /// An equal share: `Flex(1)` with no overlays and no resize offset.
    fn default() -> Self {
        Self::from_primary_constraint(SizeConstraint::Flex(1))
    }
}

#[cfg(test)]
mod tests;
