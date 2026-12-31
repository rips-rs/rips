//! Cash flow aggregation from per-policy `MonthlyPeriod` results.
//!
//! Sums premium income, death claims, surrender benefits, maturity
//! benefits, and expenses across all policy results for one block-month.

use actuarial_math::product::ProjectionItem;
use flexible_engine::MonthlyPeriod;

use crate::alm::types::BlockCashFlows;

/// Aggregate per-policy monthly results into block-level cash flows.
///
/// Cash flows represent flows *into* and *out of* the asset portfolio:
/// - Premiums are received (positive inflow)
/// - Death claims, surrender benefits, maturity benefits, and projected
///   company expenses (`acquisition_expense` + `maintenance_expense`) are
///   paid (outflows)
/// - Product-specific cash items also enter `net_cash_flow`: ISWL
///   `PremiumFromFund` (non-cash offset removed from gross premiums), Par WL
///   cash dividends and deposit payouts, and whole-life policy-loan cash flows
/// - `policy_charges_deducted` is an internal account-value deduction (not a
///   cash outflow from the asset portfolio) and is **not** subtracted from
///   `net_cash_flow`
///
/// Every item reaches `BlockCashFlows.items`; the named fields are a view over
/// it. Before 2026-09-13 this function summed those fields and threw the other
/// twelve away — `coi_charge` among them, the largest single revenue item on a
/// UL contract. Nothing downstream changes shape: the named fields hold the
/// same values they always did (see `spec/transaction-account-mapping` D-4,
/// T-301).
///
/// `expenses_paid` is **not** set here. It carries company overhead, which is
/// a block-level adjustment the orchestrator adds, not something a per-policy
/// march produces. What the march produces is `expense_charges` (the UL
/// deduction, landing in `policy_charges_deducted`) and projected company
/// expenses (`acquisition_expense` and `maintenance_expense`, which drain
/// `net_cash_flow` directly).
pub fn aggregate_cash_flows(periods: &[MonthlyPeriod]) -> BlockCashFlows {
    aggregate_cash_flows_from(periods)
}

/// The same aggregation over any sequence of periods.
///
/// Exists so a caller holding periods paired with something else — their
/// product, in `run_block_month` — can aggregate a subset without first copying
/// it into a `Vec`. One implementation, two entry points: a second copy of this
/// arithmetic is exactly how the named fields and the item map came to disagree
/// before they were derived from one another.
pub fn aggregate_cash_flows_from<'a>(
    periods: impl IntoIterator<Item = &'a MonthlyPeriod>,
) -> BlockCashFlows {
    // Accumulate in a fixed stack array indexed by `ProjectionItem::ALL`
    // position (0..36) rather than probing a `BTreeMap` 36 times per period.
    // Order of floating-point additions per item is identical to the previous
    // loop, so every sum is bit-identical.
    let mut sums = [0.0f64; ProjectionItem::ALL.len()];
    let mut any = false;
    for p in periods {
        any = true;
        for (idx, item) in ProjectionItem::ALL.iter().enumerate() {
            sums[idx] += p.item_amount(*item);
        }
    }
    build_block_cash_flows_from_sums(&sums, any)
}

/// Aggregate block-level and per-product cash flows in a **single pass** over
/// `(product_idx, MonthlyPeriod)` pairs. For single-product blocks, clones the
/// block aggregate directly instead of re-scanning all periods a second time.
pub fn aggregate_block_and_by_product(
    periods: &[(usize, MonthlyPeriod)],
    product_ids: &[String],
) -> (
    BlockCashFlows,
    std::collections::BTreeMap<String, BlockCashFlows>,
) {
    let mut block_sums = [0.0f64; ProjectionItem::ALL.len()];
    let mut block_any = false;

    if product_ids.len() <= 1 {
        for (_, p) in periods {
            block_any = true;
            for (idx, item) in ProjectionItem::ALL.iter().enumerate() {
                block_sums[idx] += p.item_amount(*item);
            }
        }
        let block_flows = build_block_cash_flows_from_sums(&block_sums, block_any);
        let mut by_product = std::collections::BTreeMap::new();
        if block_any && let Some(pid) = product_ids.first() {
            by_product.insert(pid.clone(), block_flows.clone());
        }
        return (block_flows, by_product);
    }

    let mut prod_sums = vec![[0.0f64; ProjectionItem::ALL.len()]; product_ids.len()];
    let mut prod_any = vec![false; product_ids.len()];
    for (pidx, p) in periods {
        block_any = true;
        prod_any[*pidx] = true;
        let ps = &mut prod_sums[*pidx];
        for (idx, item) in ProjectionItem::ALL.iter().enumerate() {
            let amt = p.item_amount(*item);
            block_sums[idx] += amt;
            ps[idx] += amt;
        }
    }
    let block_flows = build_block_cash_flows_from_sums(&block_sums, block_any);
    let mut by_product = std::collections::BTreeMap::new();
    for ((pid, sums), any) in product_ids.iter().zip(&prod_sums).zip(prod_any) {
        if any {
            by_product.insert(pid.clone(), build_block_cash_flows_from_sums(sums, true));
        }
    }
    (block_flows, by_product)
}

fn build_block_cash_flows_from_sums(
    sums: &[f64; ProjectionItem::ALL.len()],
    any: bool,
) -> BlockCashFlows {
    let mut result = BlockCashFlows::default();
    if any {
        for (idx, item) in ProjectionItem::ALL.iter().enumerate() {
            result.items.insert(*item, sums[idx]);
        }
    }

    // The named fields are a VIEW of the map, not a second sum. Two
    // accumulations of the same quantity is how they come to disagree.
    let of = |item: ProjectionItem| result.items.get(&item).copied().unwrap_or(0.0);
    // Premium is partitioned by duration, so the named field is the SUM of the
    // two halves. It is still one accumulation — the halves are disjoint by
    // construction and every policy-month lands in exactly one of them.
    result.premiums_received =
        of(ProjectionItem::FirstYearPremium) + of(ProjectionItem::RenewalPremium);
    result.death_claims_paid = of(ProjectionItem::DeathClaims);
    result.surrender_benefits_paid = of(ProjectionItem::SurrenderBenefits);
    result.maturity_benefits_paid = of(ProjectionItem::MaturityBenefit);
    result.policy_charges_deducted = of(ProjectionItem::ExpenseCharges);
    result.acquisition_expense = of(ProjectionItem::AcquisitionExpense);
    result.maintenance_expense = of(ProjectionItem::MaintenanceExpense);

    // COMPANY expense leaves the portfolio; a policy CHARGE does not.
    //
    // Until 2026-09-14 this subtracted `policy_charges_deducted` as a stand-in
    // for company expense, because the real expense was not projected. It is
    // now, and the stand-in has to go with it or the drain is counted twice.
    //
    // The charge was never an outflow in the first place. Under deposit
    // accounting a charge deducted from account value moves money from the
    // policyholder's balance to the company's — an internal transfer. The cash
    // stays invested. What actually goes out the door is the company's own
    // expense, and it goes out whether or not there is cash to hand: it reduces
    // what can be invested and can force an asset sale.
    //
    // `value_capture.md` step 3, and not a rounding change — the proxy was
    // measured at 4.9x the thing it stood for.
    //
    // Premium an ISWL fund paid under the premium offset (`spec/iswl`
    // REQ-204) is a premium paid, so `premiums_received` stays gross, but it
    // came out of the fund, not in the door: it is not cash. Zero for every
    // other product.
    //
    // Par WL's cash dividends and the deposits it pays out with terminating
    // lives (`spec/par-wl` D-11) leave the assets: the deposit is paid on top
    // of the claim, unlike UL's account value, which the claim contains.
    // Zero for every other product, so subtracting them moves nothing.
    //
    // A whole-life loan (`spec/policy-loans` REQ-505) is settled in cash: an
    // advance goes out, a repayment comes in. A benefit is reported gross and
    // pays the gross less the loan it settles, so the loan released comes
    // back in beside it, and a loan the benefit could not settle is a loss
    // the floored payout did not pay. Interest is capitalised, not cash. All
    // zero for every other product; UL's loan items have no cash leg.
    result.net_cash_flow = result.premiums_received
        - of(ProjectionItem::PremiumFromFund)
        - result.death_claims_paid
        - result.surrender_benefits_paid
        - result.maturity_benefits_paid
        - result.acquisition_expense
        - result.maintenance_expense
        - of(ProjectionItem::DividendPaidCash)
        - of(ProjectionItem::DepositPaid)
        - of(ProjectionItem::LoanAdvanced)
        + of(ProjectionItem::LoanRepaid)
        + of(ProjectionItem::LoanReleasedAtDeath)
        + of(ProjectionItem::LoanReleasedAtSurrender)
        + of(ProjectionItem::LoanReleasedAtMaturity)
        - of(ProjectionItem::LoanLoss);

    // An item that did not occur carries no information, and the generator
    // skips a zero amount anyway. Pruned after the derivation above, so a
    // named field still reads 0.0 rather than going missing.
    result.items.retain(|_, amount| *amount != 0.0);

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_period(
        premium: f64,
        death_claims: f64,
        surrenders: f64,
        expenses: f64,
    ) -> MonthlyPeriod {
        MonthlyPeriod {
            month: 1,
            bom_account_value: 100_000.0,
            bom_inforce: 1.0,
            premium,
            coi_charge: 0.0,
            expense_charges: expenses,
            interest_credited: 0.0,
            death_benefit: 500_000.0,
            death_claims,
            surrender_value: 95_000.0,
            surrender_benefits: surrenders,
            eom_account_value: 100_000.0,
            eom_inforce: 1.0,
            mortality_rate: 0.001,
            lapse_rate: 0.01,
            av_released_at_death: 0.0,
            av_released_at_lapse: 0.0,
            present_value: 0.0,
            reserves: std::collections::HashMap::new(),
            ..Default::default()
        }
    }

    #[test]
    fn single_policy_aggregation() {
        let periods = vec![make_period(5000.0, 500.0, 1000.0, 100.0)];
        let cf = aggregate_cash_flows(&periods);
        assert!((cf.premiums_received - 5000.0).abs() < 1e-6);
        assert!((cf.death_claims_paid - 500.0).abs() < 1e-6);
        assert!((cf.surrender_benefits_paid - 1000.0).abs() < 1e-6);
        // The march produces charges, not company expense: the 100 lands in
        // policy_charges_deducted and expenses_paid stays empty until the
        // orchestrator adds block overhead. The charge does NOT leave the
        // portfolio — it moves value between two balances inside the company —
        // so net is 5000 - 500 - 1000, with no expense term at all here.
        assert!((cf.policy_charges_deducted - 100.0).abs() < 1e-6);
        assert_eq!(cf.expenses_paid, 0.0);
        assert!((cf.net_cash_flow - 3500.0).abs() < 1e-6);
    }

    #[test]
    fn multiple_policies_sum() {
        let periods = vec![
            make_period(5000.0, 500.0, 0.0, 100.0),
            make_period(3000.0, 0.0, 2000.0, 50.0),
        ];
        let cf = aggregate_cash_flows(&periods);
        assert!((cf.premiums_received - 8000.0).abs() < 1e-6);
        assert!((cf.death_claims_paid - 500.0).abs() < 1e-6);
        assert!((cf.surrender_benefits_paid - 2000.0).abs() < 1e-6);
        assert!((cf.policy_charges_deducted - 150.0).abs() < 1e-6);
        assert_eq!(cf.expenses_paid, 0.0);
        // 8000 - 500 - 2000; the 150 of charges stays invested.
        assert!((cf.net_cash_flow - 5500.0).abs() < 1e-6);
    }

    /// The map and the named fields cannot disagree, because the fields are
    /// read from the map.
    #[test]
    fn the_named_fields_are_a_view_of_the_item_map() {
        let periods = vec![
            make_period(5000.0, 500.0, 0.0, 100.0),
            make_period(3000.0, 0.0, 2000.0, 50.0),
        ];
        let cf = aggregate_cash_flows(&periods);
        let of = |i: ProjectionItem| cf.items.get(&i).copied().unwrap_or(0.0);

        assert_eq!(
            cf.premiums_received,
            of(ProjectionItem::FirstYearPremium) + of(ProjectionItem::RenewalPremium)
        );
        assert_eq!(cf.death_claims_paid, of(ProjectionItem::DeathClaims));
        assert_eq!(
            cf.surrender_benefits_paid,
            of(ProjectionItem::SurrenderBenefits)
        );
        assert_eq!(
            cf.maturity_benefits_paid,
            of(ProjectionItem::MaturityBenefit)
        );
        assert_eq!(
            cf.policy_charges_deducted,
            of(ProjectionItem::ExpenseCharges)
        );
        assert_eq!(
            cf.acquisition_expense,
            of(ProjectionItem::AcquisitionExpense)
        );
        assert_eq!(
            cf.maintenance_expense,
            of(ProjectionItem::MaintenanceExpense)
        );
    }

    /// The defect, named. `coi_charge` reached this function and stopped here;
    /// now it is carried with the right amount.
    #[test]
    fn coi_charge_survives_aggregation() {
        let mut a = make_period(5000.0, 0.0, 0.0, 100.0);
        let mut b = make_period(3000.0, 0.0, 0.0, 50.0);
        a.coi_charge = 42.0;
        b.coi_charge = 17.5;

        let cf = aggregate_cash_flows(&[a, b]);
        assert_eq!(
            cf.items.get(&ProjectionItem::CoiCharge).copied(),
            Some(59.5),
            "coi_charge must survive the aggregator"
        );
    }

    /// An item nobody thought about is carried too — that is what makes this
    /// structural rather than a fix for one field.
    #[test]
    fn every_nonzero_item_is_carried() {
        let mut p = make_period(1000.0, 0.0, 0.0, 0.0);
        p.loan_interest = 3.0;
        p.withdrawal_fee = 25.0;
        p.av_released_at_death = 900.0;
        p.interest_credited = 60.0;

        let cf = aggregate_cash_flows(&[p]);
        for (item, expected) in [
            (ProjectionItem::LoanInterest, 3.0),
            (ProjectionItem::WithdrawalFee, 25.0),
            (ProjectionItem::AvReleasedAtDeath, 900.0),
            (ProjectionItem::InterestCredited, 60.0),
        ] {
            assert_eq!(
                cf.items.get(&item).copied(),
                Some(expected),
                "{item} was dropped"
            );
        }
    }

    /// Zeros are pruned, so the map carries what happened rather than the
    /// whole vocabulary on every block-month.
    #[test]
    fn zero_items_are_not_carried() {
        let cf = aggregate_cash_flows(&[make_period(1000.0, 0.0, 0.0, 0.0)]);
        assert!(!cf.items.contains_key(&ProjectionItem::CoiCharge));
        assert_eq!(cf.premiums_received, 1000.0);
        // Pruned from the map, still 0.0 on the named field.
        assert_eq!(cf.death_claims_paid, 0.0);
    }

    #[test]
    fn empty_periods() {
        let cf = aggregate_cash_flows(&[]);
        assert!((cf.net_cash_flow).abs() < 1e-12);
    }

    #[test]
    fn net_negative_when_claims_exceed_premiums() {
        let periods = vec![make_period(1000.0, 5000.0, 3000.0, 200.0)];
        let cf = aggregate_cash_flows(&periods);
        assert!(cf.net_cash_flow < 0.0);
        // 1000 - 5000 - 3000; the 200 of charges is not an outflow.
        assert!((cf.net_cash_flow - (-7000.0)).abs() < 1e-6);
    }

    #[test]
    fn maturity_benefit_is_an_outflow() {
        let mut p = make_period(100.0, 0.0, 0.0, 10.0);
        p.maturity_benefit = 5_000.0;
        let cf = aggregate_cash_flows(&[p]);
        assert!((cf.maturity_benefits_paid - 5_000.0).abs() < 1e-9);
        assert!((cf.net_cash_flow - (100.0 - 5_000.0)).abs() < 1e-9);
    }
}

#[cfg(test)]
mod projected_expense_tests {
    use super::*;

    fn period_with(acquisition: f64, maintenance: f64, premium: f64) -> MonthlyPeriod {
        MonthlyPeriod {
            premium,
            acquisition_expense: acquisition,
            maintenance_expense: maintenance,
            ..Default::default()
        }
    }

    /// Company expense is money out the door: it cannot be invested, and a
    /// large enough one forces an asset sale. So it is in the identity.
    ///
    /// This test asserted the opposite until 2026-09-14 — the projected expense
    /// was reported but not spent, because the policy charges stood in for it.
    /// Both drains cannot be in the march at once (value_capture.md step 3),
    /// and the charge was never the right one: it is an internal transfer from
    /// the policyholder's balance to the company's, and the cash stays invested.
    #[test]
    fn projected_expense_leaves_the_portfolio() {
        let periods = vec![
            period_with(100.0, 5.0, 1_000.0),
            period_with(0.0, 7.0, 1_000.0),
        ];
        let cf = aggregate_cash_flows(&periods);

        assert!((cf.acquisition_expense - 100.0).abs() < 1e-9);
        assert!((cf.maintenance_expense - 12.0).abs() < 1e-9);

        // 2,000 premium less 100 acquisition less 12 maintenance.
        assert!((cf.net_cash_flow - 1_888.0).abs() < 1e-9);
    }

    /// And a policy CHARGE does not leave it. The charge moves value between
    /// two parties' balances inside the company; nothing is paid out.
    #[test]
    fn a_policy_charge_does_not_leave_the_portfolio() {
        let mut p = period_with(0.0, 0.0, 1_000.0);
        p.expense_charges = 250.0;
        let cf = aggregate_cash_flows(&[p]);

        assert!((cf.policy_charges_deducted - 250.0).abs() < 1e-9);
        assert!(
            (cf.net_cash_flow - 1_000.0).abs() < 1e-9,
            "the charge is reported, and the cash stays invested"
        );
    }

    /// The two components are summed separately and never merged, so a caller
    /// asking the DAC question of the acquisition half can still do so.
    #[test]
    fn the_two_components_are_never_merged() {
        let cf = aggregate_cash_flows(&[period_with(3.0, 4.0, 0.0)]);
        assert!((cf.acquisition_expense - 3.0).abs() < 1e-9);
        assert!((cf.maintenance_expense - 4.0).abs() < 1e-9);
        assert_ne!(cf.acquisition_expense, cf.maintenance_expense);
    }
}

#[cfg(test)]
mod by_product_tests {
    use super::*;
    use flexible_engine::output::MonthlyPeriod;

    fn period(premium: f64, death: f64) -> MonthlyPeriod {
        MonthlyPeriod {
            premium,
            death_claims: death,
            eom_inforce: 1.0,
            ..Default::default()
        }
    }

    /// The parts sum to the whole.
    ///
    /// `MonthlyBlockResult` carries the block total AND the per-product split
    /// (issue #101 phase 3), and the two are aggregated separately from the same
    /// periods. Separately is how they come to disagree, so the property is
    /// asserted rather than assumed: a reader taking the total and a reader
    /// taking the breakdown must not reach different numbers.
    #[test]
    fn the_per_product_parts_sum_to_the_block_total() {
        let a = [period(100.0, 10.0), period(200.0, 20.0)];
        let b = [period(50.0, 5.0)];

        let whole = aggregate_cash_flows_from(a.iter().chain(b.iter()));
        let part_a = aggregate_cash_flows_from(a.iter());
        let part_b = aggregate_cash_flows_from(b.iter());

        assert!(
            (part_a.premiums_received + part_b.premiums_received - whole.premiums_received).abs()
                < 1e-9,
            "premiums: {} + {} != {}",
            part_a.premiums_received,
            part_b.premiums_received,
            whole.premiums_received
        );
        assert!(
            (part_a.death_claims_paid + part_b.death_claims_paid - whole.death_claims_paid).abs()
                < 1e-9
        );

        // The item map too, which is what the generator actually posts from.
        for (item, amount) in &whole.items {
            let split = part_a.items.get(item).copied().unwrap_or(0.0)
                + part_b.items.get(item).copied().unwrap_or(0.0);
            assert!(
                (split - amount).abs() < 1e-9,
                "item {item:?}: parts {split} != whole {amount}"
            );
        }
    }

    /// The two entry points agree TO THE BIT, not merely to a tolerance.
    ///
    /// `aggregate_cash_flows` (a slice) and `aggregate_cash_flows_from` (any
    /// sequence) are one implementation with two doors, and this is what says
    /// so. It is also what makes the per-product split neutral while a block
    /// holds one product: the block total goes through the slice door, the
    /// single product's split through the other, and a last-bit difference
    /// between them would be a re-baseline nobody asked for.
    #[test]
    fn both_entry_points_agree_to_the_bit() {
        let periods = [period(100.0, 10.0), period(200.0, 20.0), period(7.5, 0.25)];

        let via_slice = aggregate_cash_flows(&periods);
        let via_iter = aggregate_cash_flows_from(periods.iter());

        assert_eq!(
            via_slice.premiums_received.to_bits(),
            via_iter.premiums_received.to_bits()
        );
        assert_eq!(
            via_slice.death_claims_paid.to_bits(),
            via_iter.death_claims_paid.to_bits()
        );
        assert_eq!(via_slice.items, via_iter.items);
    }
}
