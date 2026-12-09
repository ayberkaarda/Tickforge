//! Core value types shared by the book, the matcher and the gateway.

use core::ops::{Sub, SubAssign};

use serde::{Deserialize, Serialize};

/// Price in integer ticks.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Price(pub i64);

/// Quantity in integer lots.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct Qty(pub i64);

impl Qty {
    /// The zero quantity; a level reported with this quantity has been removed.
    pub const ZERO: Qty = Qty(0);

    /// True when the quantity is strictly positive.
    #[must_use]
    pub const fn is_positive(self) -> bool {
        self.0 > 0
    }

    /// Sum that reports overflow instead of wrapping. Quantities are only ever
    /// added through this, so a level total can never wrap negative.
    #[must_use]
    pub const fn checked_add(self, rhs: Qty) -> Option<Qty> {
        match self.0.checked_add(rhs.0) {
            Some(v) => Some(Qty(v)),
            None => None,
        }
    }
}

impl Sub for Qty {
    type Output = Qty;
    fn sub(self, rhs: Qty) -> Qty {
        Qty(self.0 - rhs.0)
    }
}

impl SubAssign for Qty {
    fn sub_assign(&mut self, rhs: Qty) {
        self.0 -= rhs.0;
    }
}

/// Client-supplied order identifier, unique among live orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OrderId(pub u64);

/// Trading account that owns an order. Self-trade prevention compares these;
/// the engine attaches no other meaning to them.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct AccountId(pub u32);

/// What happens when an incoming order would trade against a resting order of
/// the same [`AccountId`] (ADR 0004). Chosen per incoming order; for an amend
/// that crosses, the amended order's own mode applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StpMode {
    /// No prevention: same-account orders trade like any others.
    #[default]
    None,
    /// Cancel the incoming order's remainder; the resting order stays.
    CancelNewest,
    /// Cancel the resting order and keep matching.
    CancelOldest,
    /// Cancel the resting order and the incoming order's remainder.
    CancelBoth,
}

/// Side of the book an order rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    /// The side an incoming order of this side matches against.
    #[must_use]
    pub const fn opposite(self) -> Self {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }
}

/// How an incoming order is priced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OrderKind {
    /// Matches up to `price`; any remainder rests on the book.
    Limit { price: Price },
    /// Matches at any price; any remainder is cancelled, never rests.
    Market,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opposite_side_round_trips() {
        assert_eq!(Side::Buy.opposite(), Side::Sell);
        assert_eq!(Side::Sell.opposite().opposite(), Side::Sell);
    }

    #[test]
    fn prices_order_by_tick() {
        assert!(Price(100) < Price(101));
        assert_eq!(Qty::default(), Qty(0));
    }

    #[test]
    fn qty_arithmetic_is_integer() {
        let mut q = Qty(5).checked_add(Qty(3)).unwrap() - Qty(2);
        q -= Qty(6);
        assert_eq!(q, Qty::ZERO);
        assert!(!q.is_positive());
        assert_eq!(Qty(i64::MAX).checked_add(Qty(1)), None);
    }
}
