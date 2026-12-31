//! Reserve floor primitives for the recipe framework's slot 6.
//!
//! A floor stack is an ordered list of minimum-reserve checks applied via
//! `max()` against the prospective reserve. Each floor reports its bound
//! value to the audit trail so examiners can see which one bound when
//! several are configured.
//!
//! Phase 3 ships:
//!
//! - **`Zero`** — `max(reserve, 0.0)`. The existing engine's
//!   `floor_at_zero = true` rule expressed in the new schema.
//! - **`CashSurrenderValue`** — `max(reserve, account_value − surrender_charge)`.
//!   Required by UL-CRVM Stage 7c: the reserve must be at least the cash
//!   value. The policy loan is not netted (it is a separately admitted
//!   asset on the statutory basis; see `csv_floor`).
//! - **`TabularCost { factor }`** — `factor × Cx[v] × specified_amount / l[v]`
//!   where `v` is the valuation month index. UL-CRVM Stage 7d uses
//!   `factor = 1/24` (half a month of expected mortality cost).
//!
//! Future phases extend with `Unitary` (AG38 §7) and `ShadowAccountFunded`
//! (AG38 §8D).

use crate::commutation::CommutationPath;
use crate::reserve_recipe::{FloorKind, FloorsSpec};

/// Per-policy context required to evaluate the floor stack at a given
/// valuation date. Decoupled from `FloorKind` itself so the floor stack
/// is data-only and the engine fills in the runtime values when it
/// dispatches the reserve.
#[derive(Debug, Clone, Copy)]
pub struct FloorContext<'a> {
    /// Current account value at the valuation date.
    pub account_value: f64,
    /// Surrender charge (positive number) deducted from AV in the CSV
    /// floor calculation.
    pub surrender_charge: f64,
    /// Specified amount (face) of the policy — used in the tabular cost
    /// floor to scale the per-$1 mortality cost up to the full DB.
    pub specified_amount: f64,
    /// Index into `commutation.cx` and `commutation.l` for the current
    /// valuation month. Typically `(policy_month - 1) as usize`.
    pub valuation_month_index: usize,
    /// Optional commutation path. Required when `FloorKind::TabularCost`
    /// is in the stack; ignored by other floors. Borrowed so the floor
    /// stack evaluator stays cheap.
    pub commutation: Option<&'a CommutationPath>,
    /// **Phase 8** — Unitary reserve value, supplied by the dispatcher
    /// when `FloorKind::Unitary` is in the stack. `None` collapses the
    /// floor to zero (defensive).
    pub unitary_reserve: Option<f64>,
    /// **Phase 8** — Shadow-fund projection terminal value at valuation
    /// date, looked up by name from the projection map by the dispatcher
    /// when `FloorKind::ShadowAccountFunded { shadow_path }` is in the
    /// stack. `None` collapses the floor to zero (defensive).
    pub shadow_fund_value: Option<f64>,
    /// **Phase 11** — VM-20 NPR value computed by the dispatcher when
    /// `FloorKind::NetPremiumReserve` is in the stack (via the `npr`
    /// primitive against the caller-supplied prescribed_assumptions).
    /// `None` collapses the floor to zero (defensive — the dispatcher's
    /// missing-prescribed-assumptions error catches this earlier).
    pub npr_value: Option<f64>,
}

/// Compute the dollar value of a single floor.
///
/// Returns the floor's evaluated minimum-reserve threshold. Callers apply
/// `max(reserve, floor)` to enforce; this function only computes the
/// floor itself so the dispatch layer can record it in the audit trace.
pub fn evaluate_floor(floor: &FloorKind, ctx: &FloorContext<'_>) -> f64 {
    match floor {
        FloorKind::Zero => 0.0,
        FloorKind::CashSurrenderValue => csv_floor(ctx.account_value, ctx.surrender_charge),
        FloorKind::TabularCost { factor } => match ctx.commutation {
            Some(c) => {
                tabular_cost_floor(c, ctx.valuation_month_index, ctx.specified_amount, *factor)
            }
            // Without commutation data the tabular cost can't be
            // computed — return 0 (which collapses to no floor) and let
            // the audit record reflect the missing input. The caller
            // (engine dispatch) is responsible for ensuring commutation
            // is present when this floor is in the stack.
            None => 0.0,
        },
        // Phase 8: Unitary floor reads pre-computed unitary reserve from
        // context. Without it (defensive), collapses to zero.
        FloorKind::Unitary => ctx.unitary_reserve.unwrap_or(0.0),
        // Phase 8: ShadowAccountFunded reads the shadow-fund projection's
        // terminal value supplied by the dispatcher. The shadow_path field
        // is documentation/audit (the dispatcher resolves it before calling
        // evaluate_floor and passes the resolved value via FloorContext).
        FloorKind::ShadowAccountFunded { shadow_path: _ } => ctx.shadow_fund_value.unwrap_or(0.0),
        // Phase 11: NPR floor reads pre-computed NPR value from
        // context (dispatcher computed it via the npr primitive
        // against the prescribed basis). Without it, collapses to
        // zero — the dispatcher catches the missing-context case and
        // errors before we get here.
        FloorKind::NetPremiumReserve { config: _ } => ctx.npr_value.unwrap_or(0.0),
        FloorKind::FixedAmount { amount } => *amount,
    }
}

/// Cash surrender value floor (statutory reserve basis).
///
/// `csv = max(0, account_value − surrender_charge)`
///
/// The policy loan is **not** netted here: for statutory reserving the
/// loan is a separately admitted asset that offsets at all times (whether
/// or not this floor binds), so the reserve liability is held gross of the
/// loan. Netting it here would double-count the loan against the asset side.
///
/// Floors are nonnegative by convention; a negative result (surrender
/// charge exceeds AV) is clamped to zero.
pub fn csv_floor(account_value: f64, surrender_charge: f64) -> f64 {
    (account_value - surrender_charge).max(0.0)
}

/// Tabular cost floor at the given valuation month.
///
/// `floor = factor × Cx[v] × specified_amount / l[v]`
///
/// Where `v` is the 0-indexed valuation month within the at-issue
/// commutation path. UL-CRVM uses `factor = 1/24` (half a month of
/// expected mortality cost). The division by `l[v]` re-expresses the
/// commutation function into a per-policy-still-alive value.
///
/// Returns `0.0` if `valuation_month_index` is past the path or if
/// `l[v] <= 0` (degenerate; survivorship has decayed below floating-point
/// precision).
pub fn tabular_cost_floor(
    commutation: &CommutationPath,
    valuation_month_index: usize,
    specified_amount: f64,
    factor: f64,
) -> f64 {
    if valuation_month_index >= commutation.n {
        return 0.0;
    }
    let l_v = commutation.unit.l[valuation_month_index];
    if l_v <= 0.0 {
        return 0.0;
    }
    factor * commutation.unit.cx[valuation_month_index] * specified_amount / l_v
}

/// Result of applying a full floor stack to a prospective reserve.
#[derive(Debug, Clone)]
pub struct FlooredReserve {
    /// Final reserve after applying the floor stack.
    pub reserve: f64,
    /// Index of the floor that bound (in stack order), or `None` if the
    /// prospective reserve was at or above every floor and none bound.
    pub binding_floor_index: Option<usize>,
    /// Stable `snake_case` name ([`FloorKind::slug`]) of the floor that bound,
    /// or `None` when no floor bound (`#639` `VAL-02`).
    pub binding_floor_name: Option<String>,
    /// Per-floor evaluated values, in stack order. Captures the "what
    /// would each floor have been?" snapshot for audit, even for floors
    /// that didn't bind.
    pub floor_values: Vec<f64>,
}

/// Apply an ordered floor stack to a prospective reserve. The result is
/// `max(reserve, floor_1, ..., floor_n)` and the binding floor's index
/// is captured for the audit trail.
///
/// When two or more floors tie for the maximum, the *first* in stack
/// order is reported as binding — gives recipe authors a deterministic
/// ordering convention (canonically: `[Zero, CashSurrenderValue,
/// TabularCost]` per the guide's Stage 7).
pub fn apply_floor_stack(
    prospective_reserve: f64,
    spec: &FloorsSpec,
    ctx: &FloorContext<'_>,
) -> FlooredReserve {
    let mut floor_values = Vec::with_capacity(spec.stack.len());
    let mut current = prospective_reserve;
    let mut binding: Option<usize> = None;

    for (i, floor) in spec.stack.iter().enumerate() {
        let v = evaluate_floor(floor, ctx);
        floor_values.push(v);
        if v > current {
            current = v;
            binding = Some(i);
        }
    }

    let binding_floor_name = binding.map(|i| spec.stack[i].slug().to_string());

    FlooredReserve {
        reserve: current,
        binding_floor_index: binding,
        binding_floor_name,
        floor_values,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FlexibleAssumptions;
    use crate::commutation::{ImmediateClaimsAdjustment, derive_commutation_path};
    use crate::output::MonthlyPeriod;
    use actuarial_math::mortality::{
        MortalityAssumptionSet, MortalityTable, PrecomputedMortalityTable,
    };

    fn flat_mortality(q_annual: f64) -> MortalityAssumptionSet {
        let mut rates = Vec::new();
        for _issue_age in 20..=85 {
            for _policy_year in 1..=50 {
                rates.push(q_annual);
            }
        }
        let table = MortalityTable::new(rates, 20, 85, 50, 0);
        let pre = PrecomputedMortalityTable::from_base_and_adjustments(&table, &[]);
        MortalityAssumptionSet::new(pre)
    }

    fn synthetic_path(face: f64, months: usize) -> Vec<MonthlyPeriod> {
        let mut path = Vec::with_capacity(months);
        for m in 1..=months {
            let mut p = MonthlyPeriod::new(m as u32, 0.0, 1.0);
            p.death_benefit = face;
            path.push(p);
        }
        path
    }

    fn no_commutation_ctx() -> FloorContext<'static> {
        FloorContext {
            account_value: 0.0,
            surrender_charge: 0.0,
            specified_amount: 0.0,
            valuation_month_index: 0,
            commutation: None,
            unitary_reserve: None,
            shadow_fund_value: None,
            npr_value: None,
        }
    }

    // ── CSV floor ─────────────────────────────────────────────────────

    #[test]
    fn csv_floor_basic() {
        // AV 50k, surrender charge 5k → CSV = 45k.
        assert_eq!(csv_floor(50_000.0, 5_000.0), 45_000.0);
    }

    #[test]
    fn csv_floor_ignores_loan() {
        // The statutory CSV floor is AV − surrender charge, gross of any
        // policy loan (the loan is a separately admitted asset). AV 50k,
        // charge 2k → 48k regardless of outstanding loan.
        assert_eq!(csv_floor(50_000.0, 2_000.0), 48_000.0);
    }

    #[test]
    fn csv_floor_clamped_to_zero_when_charge_exceeds_av() {
        assert_eq!(csv_floor(1_000.0, 5_000.0), 0.0);
    }

    // ── Tabular cost floor ────────────────────────────────────────────

    #[test]
    fn tabular_cost_floor_at_issue_uses_cx0() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 24);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        let factor = 1.0 / 24.0;
        let floor = tabular_cost_floor(&comm, 0, 100_000.0, factor);
        // l[0] = 1.0 → expected = factor × Cx[0] × 100k.
        let expected = factor * comm.unit.cx[0] * 100_000.0;
        assert!((floor - expected).abs() < 1e-9);
        assert!(floor > 0.0); // sanity: positive q × positive DB → positive floor
    }

    #[test]
    fn tabular_cost_floor_zero_past_horizon() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 24);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();
        // Index past horizon → zero floor (defensive).
        assert_eq!(tabular_cost_floor(&comm, 9999, 100_000.0, 1.0 / 24.0), 0.0);
    }

    // ── Floor stack ───────────────────────────────────────────────────

    #[test]
    fn floor_stack_zero_only_does_not_bind_for_positive_reserve() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::Zero],
        };
        let ctx = no_commutation_ctx();
        let result = apply_floor_stack(100.0, &spec, &ctx);
        assert_eq!(result.reserve, 100.0);
        assert_eq!(result.binding_floor_index, None);
        assert_eq!(result.floor_values, vec![0.0]);
    }

    #[test]
    fn floor_stack_zero_floors_negative_reserve() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::Zero],
        };
        let ctx = no_commutation_ctx();
        let result = apply_floor_stack(-50.0, &spec, &ctx);
        assert_eq!(result.reserve, 0.0);
        assert_eq!(result.binding_floor_index, Some(0));
    }

    #[test]
    fn floor_stack_csv_binds_when_higher_than_prospective() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::Zero, FloorKind::CashSurrenderValue],
        };
        let ctx = FloorContext {
            account_value: 12_000.0,
            surrender_charge: 0.0,
            specified_amount: 100_000.0,
            valuation_month_index: 0,
            commutation: None,
            unitary_reserve: None,
            shadow_fund_value: None,
            npr_value: None,
        };
        // Prospective 175 (the guide's example with PV(B)=175).
        let result = apply_floor_stack(175.0, &spec, &ctx);
        assert_eq!(result.reserve, 12_000.0);
        assert_eq!(result.binding_floor_index, Some(1)); // CSV
        assert_eq!(result.floor_values, vec![0.0, 12_000.0]);
    }

    #[test]
    fn floor_stack_no_binding_when_prospective_above_all_floors() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::Zero, FloorKind::CashSurrenderValue],
        };
        let ctx = FloorContext {
            account_value: 12_000.0,
            surrender_charge: 0.0,
            specified_amount: 100_000.0,
            valuation_month_index: 0,
            commutation: None,
            unitary_reserve: None,
            shadow_fund_value: None,
            npr_value: None,
        };
        // Prospective 13k > both floors.
        let result = apply_floor_stack(13_000.0, &spec, &ctx);
        assert_eq!(result.reserve, 13_000.0);
        assert_eq!(result.binding_floor_index, None);
    }

    #[test]
    fn floor_stack_three_floors_picks_max_and_records_binding() {
        let mort = flat_mortality(0.005);
        let assumptions = FlexibleAssumptions::new(&mort, 0.04);
        let path = synthetic_path(100_000.0, 24);
        let comm = derive_commutation_path(
            &path,
            &assumptions,
            35,
            None,
            ImmediateClaimsAdjustment::HalfMonth,
        )
        .unwrap();

        let spec = FloorsSpec {
            stack: vec![
                FloorKind::Zero,
                FloorKind::CashSurrenderValue,
                FloorKind::TabularCost { factor: 1.0 / 24.0 },
            ],
        };
        let ctx = FloorContext {
            account_value: 50_000.0,
            surrender_charge: 0.0,
            specified_amount: 100_000.0,
            valuation_month_index: 0,
            commutation: Some(&comm),
            unitary_reserve: None,
            shadow_fund_value: None,
            npr_value: None,
        };
        // Prospective 1k → CSV (50k) binds, since CSV >> tabular cost on
        // this 0.5% mortality / 4% interest setup (the small Cx makes the
        // tabular floor a tiny number, much less than CSV).
        let result = apply_floor_stack(1_000.0, &spec, &ctx);
        assert_eq!(result.reserve, 50_000.0);
        assert_eq!(result.binding_floor_index, Some(1)); // CSV beats both Zero and TabularCost

        // The tabular cost floor was still evaluated and recorded.
        assert_eq!(result.floor_values.len(), 3);
        assert_eq!(result.floor_values[0], 0.0);
        assert_eq!(result.floor_values[1], 50_000.0);
        assert!(result.floor_values[2] > 0.0);
        assert!(result.floor_values[2] < 100.0); // tiny relative to CSV
    }

    #[test]
    fn floor_stack_first_floor_wins_on_tie() {
        // Two floors tied at the same value — the earlier one in stack
        // order is reported as binding. Deterministic ordering.
        let spec = FloorsSpec {
            stack: vec![FloorKind::Zero, FloorKind::CashSurrenderValue],
        };
        let ctx = FloorContext {
            account_value: 0.0, // CSV = 0 too
            surrender_charge: 0.0,
            specified_amount: 0.0,
            valuation_month_index: 0,
            commutation: None,
            unitary_reserve: None,
            shadow_fund_value: None,
            npr_value: None,
        };
        let result = apply_floor_stack(-100.0, &spec, &ctx);
        assert_eq!(result.reserve, 0.0);
        // Both Zero and CSV evaluate to 0 — Zero is first in stack, so it
        // wins. (CSV doesn't strictly *exceed* Zero, just ties.)
        assert_eq!(result.binding_floor_index, Some(0));
    }

    #[test]
    fn floor_stack_empty_returns_prospective_unchanged() {
        let spec = FloorsSpec::default();
        let ctx = no_commutation_ctx();
        let result = apply_floor_stack(-50.0, &spec, &ctx);
        assert_eq!(result.reserve, -50.0); // no flooring
        assert_eq!(result.binding_floor_index, None);
        assert!(result.floor_values.is_empty());
    }

    // ── Phase 8: Unitary + ShadowAccountFunded floors ────────────────

    #[test]
    fn unitary_floor_evaluates_to_supplied_value() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::Unitary],
        };
        let mut ctx = no_commutation_ctx();
        ctx.unitary_reserve = Some(5_000.0);
        let result = apply_floor_stack(1_000.0, &spec, &ctx);
        assert_eq!(result.reserve, 5_000.0);
        assert_eq!(result.binding_floor_index, Some(0));
    }

    #[test]
    fn unitary_floor_collapses_to_zero_when_value_missing() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::Unitary],
        };
        let ctx = no_commutation_ctx(); // unitary_reserve = None
        let result = apply_floor_stack(100.0, &spec, &ctx);
        assert_eq!(result.reserve, 100.0);
        assert_eq!(result.binding_floor_index, None);
    }

    #[test]
    fn shadow_account_funded_floor_uses_supplied_value() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::ShadowAccountFunded {
                shadow_path: "shadow_fund".into(),
            }],
        };
        let mut ctx = no_commutation_ctx();
        ctx.shadow_fund_value = Some(8_500.0);
        let result = apply_floor_stack(2_000.0, &spec, &ctx);
        assert_eq!(result.reserve, 8_500.0);
        assert_eq!(result.binding_floor_index, Some(0));
    }

    #[test]
    fn shadow_account_funded_does_not_bind_when_below_prospective() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::ShadowAccountFunded {
                shadow_path: "shadow_fund".into(),
            }],
        };
        let mut ctx = no_commutation_ctx();
        ctx.shadow_fund_value = Some(500.0);
        let result = apply_floor_stack(2_000.0, &spec, &ctx);
        assert_eq!(result.reserve, 2_000.0);
        assert_eq!(result.binding_floor_index, None);
    }

    #[test]
    fn shadow_account_funded_collapses_to_zero_when_value_missing() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::ShadowAccountFunded {
                shadow_path: "shadow_fund".into(),
            }],
        };
        let ctx = no_commutation_ctx(); // shadow_fund_value = None
        let result = apply_floor_stack(100.0, &spec, &ctx);
        assert_eq!(result.reserve, 100.0);
        assert_eq!(result.binding_floor_index, None);
    }

    // ── Phase 11: NetPremiumReserve floor ─────────────────────────────

    #[test]
    fn npr_floor_evaluates_to_supplied_value() {
        use crate::npr::NprConfig;
        let spec = FloorsSpec {
            stack: vec![FloorKind::NetPremiumReserve {
                config: NprConfig {
                    prescribed_basis: "vm20_npr_2017_cso".into(),
                },
            }],
        };
        let mut ctx = no_commutation_ctx();
        ctx.npr_value = Some(8_000.0);
        let result = apply_floor_stack(2_000.0, &spec, &ctx);
        assert_eq!(result.reserve, 8_000.0);
        assert_eq!(result.binding_floor_index, Some(0));
    }

    #[test]
    fn npr_floor_collapses_to_zero_when_value_missing() {
        use crate::npr::NprConfig;
        let spec = FloorsSpec {
            stack: vec![FloorKind::NetPremiumReserve {
                config: NprConfig {
                    prescribed_basis: "vm20_npr_2017_cso".into(),
                },
            }],
        };
        let ctx = no_commutation_ctx(); // npr_value = None
        let result = apply_floor_stack(100.0, &spec, &ctx);
        assert_eq!(result.reserve, 100.0);
        assert_eq!(result.binding_floor_index, None);
    }

    #[test]
    fn vm20_dr_floor_stack_picks_max_across_zero_csv_npr() {
        // Realistic VM-20 DR floor stack: Zero + CSV + NPR. NPR is the
        // typical binding floor for DR (CSV often lower; Zero rarely
        // binds when prospective is positive).
        use crate::npr::NprConfig;
        let spec = FloorsSpec {
            stack: vec![
                FloorKind::Zero,
                FloorKind::CashSurrenderValue,
                FloorKind::NetPremiumReserve {
                    config: NprConfig {
                        prescribed_basis: "vm20_npr_2017_cso".into(),
                    },
                },
            ],
        };
        let mut ctx = no_commutation_ctx();
        ctx.account_value = 3_000.0; // CSV = 3000
        ctx.npr_value = Some(7_500.0);
        let result = apply_floor_stack(2_000.0, &spec, &ctx);
        assert_eq!(result.reserve, 7_500.0);
        assert_eq!(result.binding_floor_index, Some(2)); // NPR
        assert_eq!(result.floor_values, vec![0.0, 3_000.0, 7_500.0]);
    }

    #[test]
    fn ag38_full_floor_stack_picks_max_across_zero_csv_unitary_shadow() {
        // Realistic AG38 floor stack: Zero + CSV + Unitary + ShadowAccountFunded.
        // Each floor is supplied a different value; max wins.
        let spec = FloorsSpec {
            stack: vec![
                FloorKind::Zero,
                FloorKind::CashSurrenderValue,
                FloorKind::Unitary,
                FloorKind::ShadowAccountFunded {
                    shadow_path: "shadow_fund".into(),
                },
            ],
        };
        let mut ctx = no_commutation_ctx();
        ctx.account_value = 4_000.0; // CSV = 4000
        ctx.unitary_reserve = Some(7_000.0);
        ctx.shadow_fund_value = Some(9_500.0);
        let result = apply_floor_stack(2_000.0, &spec, &ctx);
        assert_eq!(result.reserve, 9_500.0);
        assert_eq!(result.binding_floor_index, Some(3)); // ShadowAccountFunded
        assert_eq!(result.floor_values, vec![0.0, 4_000.0, 7_000.0, 9_500.0]);
    }

    #[test]
    fn tabular_cost_returns_zero_when_commutation_missing() {
        let spec = FloorsSpec {
            stack: vec![FloorKind::TabularCost { factor: 1.0 / 24.0 }],
        };
        // No commutation supplied — defensive: tabular cost = 0, no bind.
        let ctx = no_commutation_ctx();
        let result = apply_floor_stack(100.0, &spec, &ctx);
        assert_eq!(result.reserve, 100.0);
        assert_eq!(result.binding_floor_index, None);
        assert_eq!(result.binding_floor_name, None);
        assert_eq!(result.floor_values, vec![0.0]);
    }

    // ── #639 VAL-02 / Acceptance #1: binding floor identification & unfloored negative reserves ──

    #[test]
    fn val02_raw_reserve_95_with_binding_floor_100_identifies_floor_and_negative_unfloored_remains_negative()
     {
        // #639 Acceptance #1(a): raw reserve 95 with binding floor 100 yields 100
        // and identifies the binding floor by both index and slug name.
        let fixed_spec = FloorsSpec {
            stack: vec![FloorKind::Zero, FloorKind::FixedAmount { amount: 100.0 }],
        };
        let ctx = no_commutation_ctx();
        let floored_fixed = apply_floor_stack(95.0, &fixed_spec, &ctx);
        assert_eq!(floored_fixed.reserve, 100.0);
        assert_eq!(floored_fixed.binding_floor_index, Some(1));
        assert_eq!(
            floored_fixed.binding_floor_name.as_deref(),
            Some("fixed_amount")
        );
        assert_eq!(floored_fixed.floor_values, vec![0.0, 100.0]);

        // Equivalent check with CashSurrenderValue = 100.0.
        let csv_spec = FloorsSpec {
            stack: vec![FloorKind::Zero, FloorKind::CashSurrenderValue],
        };
        let mut csv_ctx = no_commutation_ctx();
        csv_ctx.account_value = 100.0;
        let floored_csv = apply_floor_stack(95.0, &csv_spec, &csv_ctx);
        assert_eq!(floored_csv.reserve, 100.0);
        assert_eq!(floored_csv.binding_floor_index, Some(1));
        assert_eq!(
            floored_csv.binding_floor_name.as_deref(),
            Some("cash_surrender_value")
        );

        // #639 Acceptance #1(b): negative raw reserve remains negative when no floor is declared.
        let unfloored_spec = FloorsSpec::default();
        let unfloored = apply_floor_stack(-42.5, &unfloored_spec, &ctx);
        assert_eq!(unfloored.reserve, -42.5);
        assert_eq!(unfloored.binding_floor_index, None);
        assert_eq!(unfloored.binding_floor_name, None);
    }
}
