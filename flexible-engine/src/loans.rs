//! Policy loan and withdrawal types.

use serde::{Deserialize, Serialize};

use super::product_config;

// ============================================================================
// Withdrawal / Partial Surrender
// ============================================================================

/// Runtime withdrawal specification (resolved from TOML config).
#[derive(Debug, Clone)]
pub struct WithdrawalSpec {
    /// Free withdrawal pct of (AV - loans) per policy year, no surrender charge.
    pub free_withdrawal_pct: f64,
    /// Fee per withdrawal transaction (flat dollar).
    pub fee_per_withdrawal: f64,
    /// Policy year after which withdrawals are available.
    pub available_after_year: u32,
    /// Minimum face amount that must remain after withdrawal.
    pub min_remaining_face: f64,
}

/// Withdrawal state tracked during projection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WithdrawalState {
    /// Free withdrawal amount remaining for the current policy year.
    pub free_remaining_this_year: f64,
    /// Cumulative withdrawals taken over the life of the policy.
    pub cumulative_withdrawals: f64,
    /// Cumulative Option-A face reductions from partial withdrawals.
    #[serde(default)]
    pub cumulative_face_reduction: f64,
}

// ============================================================================
// Policy Loan
// ============================================================================

/// Runtime policy loan specification (resolved from TOML config).
#[derive(Debug, Clone)]
pub struct PolicyLoanSpec {
    /// Monthly interest rate charged on loan balance (pre-converted from annual).
    pub loan_interest_rate_monthly: f64,
    /// Monthly interest rate credited to loaned portion of AV.
    pub loan_credited_rate_monthly: f64,
    /// Interest convention (advance or arrears).
    pub interest_convention: product_config::LoanInterestConvention,
    /// Policy year after which preferred loans are available (0 = never).
    pub preferred_loan_after_year: u32,
    /// Monthly interest rate on preferred loans.
    pub preferred_interest_rate_monthly: f64,
    /// Monthly interest rate credited on AV backing preferred loans.
    pub preferred_credited_rate_monthly: f64,
}

/// Policy loan state during projection.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LoanState {
    /// Outstanding loan balance (principal + accrued interest).
    pub loan_balance: f64,
    /// Portion of AV designated as loan collateral (earns loan credited rate).
    pub loaned_av: f64,
    /// Accumulated loan interest for the current policy year (arrears convention).
    pub accrued_interest: f64,
    /// Whether the policy is in overloan (loan balance > cash value).
    pub overloan: bool,
}

impl LoanState {
    /// Unloaned AV = total AV - loaned AV.
    pub fn unloaned_av(&self, total_av: f64) -> f64 {
        (total_av - self.loaned_av).max(0.0)
    }

    /// What the policyholder owes: the balance plus the interest accrued since
    /// the anniversary (`spec/ul-loans` O-4). The accrued interest is always
    /// zero under the advance convention, so there this is the balance, to
    /// the bit. Every read of the loan as owed goes through here (REQ-101).
    pub fn owed(&self) -> f64 {
        self.loan_balance + self.accrued_interest
    }
}

/// Settle a loan of `owed` against a benefit of `benefit`, per policy:
/// `(released, loss)`, as whole life does (`spec/policy-loans` REQ-304,
/// REQ-301a; `spec/ul-loans` REQ-304, Q-3).
///
/// The whole loan is released: it leaves the asset (CR the loan) and comes
/// back in cash beside the gross benefit, so the cash paid is the benefit less
/// the loan. Where the loan is larger than the benefit that would pay the
/// policyholder a negative amount, so the excess is a loss (DR the loss / CR
/// cash), which restores the cash. A policy leaving the books holds no loan,
/// whatever its benefit.
pub fn settle(owed: f64, benefit: f64) -> (f64, f64) {
    (owed, (owed - benefit.max(0.0)).max(0.0))
}

/// Pay the survivors' maturity benefit on `period`: the account value, gross,
/// and beside it the loan it settles, released, with any excess a loss
/// (`spec/ul-loans` REQ-303). Both march loops call this, the standalone one
/// and the block's, so they cannot disagree on units (defect 1). The policy's
/// loan is gone afterwards.
pub fn mature(state: &mut super::state::PolicyState, period: &mut super::output::MonthlyPeriod) {
    let n = state.inforce;
    period.maturity_benefit = (state.account_value * n).max(0.0);
    if let Some(loan) = state.loan_state.as_mut() {
        let (released, loss) = settle(loan.owed(), state.account_value);
        period.loan_released_at_maturity += n * released;
        period.loan_loss += n * loss;
        period.loan_balance = 0.0;
        *loan = LoanState::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loan(balance: f64, accrued: f64) -> LoanState {
        LoanState {
            loan_balance: balance,
            accrued_interest: accrued,
            ..Default::default()
        }
    }

    /// REQ-101: the loan is read as owed in one place. A closure reading
    /// `loan_balance` off a `LoanState`, the shape every netting site used,
    /// would net the balance without its accrued interest (gap 8). The step
    /// itself accrues and capitalises on the fields, and the checkpoint
    /// snapshot copies them, so neither is a read as owed.
    #[test]
    fn no_loan_balance_read_outside_loans() {
        use std::path::Path;
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let dirs = ["flexible-engine/src", "insurance-core/src", "src"];
        // `(file, line)` pairs allowed to read the field: a state copy, not
        // the loan as owed.
        let allowed = [(
            "flexible-engine/src/state.rs",
            ".map(|ls| (ls.loan_balance, ls.loaned_av))",
        )];
        let mut found = Vec::new();
        let mut stack: Vec<_> = dirs.iter().map(|d| root.join(d)).collect();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path
                    .strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if path.extension().is_none_or(|e| e != "rs")
                    || rel.ends_with("tests.rs")
                    || rel == "flexible-engine/src/loans.rs"
                {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for line in text.lines() {
                    let t = line.trim();
                    let reads =
                        t.contains("|l| l.loan_balance") || t.contains("|ls| ls.loan_balance");
                    if reads && !allowed.iter().any(|(f, l)| rel == *f && t == *l) {
                        found.push(format!("{rel}: {t}"));
                    }
                }
            }
        }
        assert!(found.is_empty(), "read the loan through owed(): {found:#?}");
    }

    #[test]
    fn owed_is_the_balance_under_advance_to_the_bit() {
        for b in [0.0, 1.0 / 3.0, 12_345.678_9, 1e-300] {
            assert_eq!(loan(b, 0.0).owed().to_bits(), b.to_bits());
        }
    }

    #[test]
    fn owed_adds_the_accrued_interest_under_arrears() {
        assert_eq!(loan(1_000.0, 45.5).owed(), 1_045.5);
    }

    #[test]
    fn settle_releases_the_whole_loan() {
        // The whole loan is always released; the loss is what the benefit
        // could not cover, restored to cash.
        assert_eq!(settle(100.0, 250.0), (100.0, 0.0), "benefit above");
        assert_eq!(settle(100.0, 100.0), (100.0, 0.0), "benefit equal");
        assert_eq!(settle(100.0, 60.0), (100.0, 40.0), "benefit below: a loss");
        assert_eq!(settle(100.0, 0.0), (100.0, 100.0), "no benefit");
        assert_eq!(
            settle(100.0, -5.0),
            (100.0, 100.0),
            "a negative benefit covers nothing"
        );
        assert_eq!(settle(0.0, 50.0), (0.0, 0.0), "no loan");
    }
}
