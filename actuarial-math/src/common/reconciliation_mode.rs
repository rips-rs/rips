//! Explicit reconciliation execution mode (`InlineInvariants` vs `FullAudit`).
//!
//! Tracks requested and effective per-family verification modes on `RunManifest`,
//! `RunCompleted`, and `FamilyAssuranceTiming` so routine production runs can
//! migrate off `O(P × M)` raw observation retention without silent degradation.
//!
//! Distinct from [`crate::common::ControlTier::InlineInvariants`] (the six-tier
//! operational schedule in `operations_governance.rs`).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

fn is_false(b: &bool) -> bool {
    !*b
}

/// Requested reconciliation execution mode for a projection run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationMode {
    /// Zero-allocation inline invariant checks with lossless failure capture
    /// and compact per-month diagnostic counters (default; families without an
    /// inline checker yet run batch `FullAudit` and disclose `inline_unavailable`).
    #[default]
    InlineInvariants,
    /// Full `#629` per-policy-month observation capture and batch reconciliation
    /// (required for `verify-equivalence`, `verify-reference`, and deep audits).
    FullAudit,
}

impl ReconciliationMode {
    /// Canonical `snake_case` wire label.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InlineInvariants => "inline_invariants",
            Self::FullAudit => "full_audit",
        }
    }
}

impl fmt::Display for ReconciliationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ReconciliationMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "inline_invariants" => Ok(Self::InlineInvariants),
            "full_audit" => Ok(Self::FullAudit),
            other => Err(format!(
                "invalid reconciliation_mode '{other}': expected 'inline_invariants' or 'full_audit'"
            )),
        }
    }
}

/// Effective reconciliation mode actually executed by one verification family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyReconciliationMode {
    /// Mode that actually ran for this family.
    pub effective: ReconciliationMode,
    /// True when `InlineInvariants` was requested but this family does not yet
    /// have an inline checker and ran batch `FullAudit` instead (zero silent fallback).
    #[serde(default, skip_serializing_if = "is_false")]
    pub inline_unavailable: bool,
    /// True when merged scenarios recorded contradictory effective modes.
    #[serde(default, skip_serializing_if = "is_false")]
    pub mode_conflict: bool,
}

impl FamilyReconciliationMode {
    /// Effective mode for a family that executes inline invariants (`#782a`).
    pub const fn inline() -> Self {
        Self {
            effective: ReconciliationMode::InlineInvariants,
            inline_unavailable: false,
            mode_conflict: false,
        }
    }

    /// Effective mode for a family that currently only implements batch `FullAudit`.
    pub const fn batch_only(requested: ReconciliationMode) -> Self {
        Self {
            effective: ReconciliationMode::FullAudit,
            inline_unavailable: matches!(requested, ReconciliationMode::InlineInvariants),
            mode_conflict: false,
        }
    }

    /// Merge two per-scenario modes deterministically without losing conflicts.
    pub const fn merge(self, other: Self) -> Self {
        if self.effective as u8 == other.effective as u8
            && self.inline_unavailable == other.inline_unavailable
            && self.mode_conflict == other.mode_conflict
        {
            return self;
        }
        Self {
            effective: ReconciliationMode::FullAudit,
            inline_unavailable: self.inline_unavailable || other.inline_unavailable,
            mode_conflict: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconciliation_mode_defaults_to_inline_invariants() {
        assert_eq!(
            ReconciliationMode::default(),
            ReconciliationMode::InlineInvariants
        );
    }

    #[test]
    fn reconciliation_mode_serde_snake_case_roundtrip() {
        for (mode, wire) in [
            (
                ReconciliationMode::InlineInvariants,
                "\"inline_invariants\"",
            ),
            (ReconciliationMode::FullAudit, "\"full_audit\""),
        ] {
            assert_eq!(serde_json::to_string(&mode).unwrap(), wire);
            assert_eq!(
                serde_json::from_str::<ReconciliationMode>(wire).unwrap(),
                mode
            );
            assert_eq!(
                mode.to_string().parse::<ReconciliationMode>().unwrap(),
                mode
            );
        }
    }

    #[test]
    fn reconciliation_mode_from_str_rejects_unknown() {
        let err = "streaming".parse::<ReconciliationMode>().unwrap_err();
        assert!(err.contains("invalid reconciliation_mode"));
        assert!(err.contains("inline_invariants"));
        assert!(err.contains("full_audit"));
    }

    #[test]
    fn family_mode_batch_only_and_merge_conflict() {
        let req_inline = FamilyReconciliationMode::batch_only(ReconciliationMode::InlineInvariants);
        assert_eq!(req_inline.effective, ReconciliationMode::FullAudit);
        assert!(req_inline.inline_unavailable);
        assert!(!req_inline.mode_conflict);
        assert_eq!(req_inline.merge(req_inline), req_inline);

        let req_full = FamilyReconciliationMode::batch_only(ReconciliationMode::FullAudit);
        assert_eq!(req_full.effective, ReconciliationMode::FullAudit);
        assert!(!req_full.inline_unavailable);
        assert!(!req_full.mode_conflict);

        let conflict = req_inline.merge(req_full);
        assert_eq!(conflict.effective, ReconciliationMode::FullAudit);
        assert!(conflict.inline_unavailable);
        assert!(conflict.mode_conflict);
    }

    #[test]
    fn family_mode_inline_and_merge_with_full_audit_conflicts() {
        let inl = FamilyReconciliationMode::inline();
        assert_eq!(inl.effective, ReconciliationMode::InlineInvariants);
        assert!(!inl.inline_unavailable);
        assert!(!inl.mode_conflict);
        assert_eq!(inl.merge(inl), inl);

        let full = FamilyReconciliationMode::batch_only(ReconciliationMode::FullAudit);
        let conflict = inl.merge(full);
        assert_eq!(conflict.effective, ReconciliationMode::FullAudit);
        assert!(conflict.mode_conflict);
    }
}
