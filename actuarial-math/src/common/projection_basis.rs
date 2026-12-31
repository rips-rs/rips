//! Valuation basis for a projection.
//!
//! Lifted out of `flexible` by `spec/separate-flexible-crate` Task 1. It is not
//! UL machinery — `trace` names it to label what a recorded value was computed
//! under, and the audit surfaces read it. Leaving it in the UL engine is what
//! made `trace` import `flexible`, which is one of the arrows that has to
//! reverse before `flexible` can become its own crate.

use serde::{Deserialize, Serialize};

/// Selects whether the projection uses current (non-guaranteed) or guaranteed
/// assumptions for charges, COI rates, and credited interest.
///
/// UL contracts have both guaranteed maximum charges and current (typically
/// lower) charges. The projection basis determines which set is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ProjectionBasis {
    /// Use current (non-guaranteed) charges, COI rates, and credited rates.
    #[default]
    Current,
    /// Use guaranteed maximum charges, COI rates, and the guaranteed
    /// minimum credited rate.
    Guaranteed,
}

impl ProjectionBasis {
    /// Static variant name matching `Debug` / ClickHouse `basis` column values
    /// without heap formatting.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "Current",
            Self::Guaranteed => "Guaranteed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ProjectionBasis;

    /// The default is load-bearing: a value deserialized without an explicit
    /// basis is treated as current, not guaranteed. Reversing that would
    /// silently switch every such projection onto guaranteed charges.
    #[test]
    fn default_is_current() {
        assert_eq!(ProjectionBasis::default(), ProjectionBasis::Current);
    }

    /// Serde representation is part of the on-disk and on-wire format —
    /// tracestore rows and audit payloads carry it.
    #[test]
    fn serialises_by_variant_name() {
        let json = serde_json::to_string(&ProjectionBasis::Guaranteed).unwrap();
        assert_eq!(json, "\"Guaranteed\"");
        let back: ProjectionBasis = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ProjectionBasis::Guaranteed);
    }
}
