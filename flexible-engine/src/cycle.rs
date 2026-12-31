//! UL's named cycles (`spec/ul-driver` REQ-202, REQ-203, D-8).
//!
//! UL's free `cycle_steps` list must be one of four named cycles, each with
//! three optional steps (`CycleOptions`), so a month's order, its decrements'
//! order included, is one a product can be refused for at load rather than
//! whatever a TOML lists (`spec/ul-driver` D-15: UL's own loop walks the list,
//! sharing the driver's conventions as a kernel).

use super::product::UniversalLifeProduct;
use super::types::CycleStep;
use CycleStep::*;

/// The most steps a named cycle has: twelve, and its three options.
const MAX_STEPS: usize = 15;

/// A short list of steps on the stack, so resolving a cycle allocates
/// nothing.
#[derive(Debug, Clone, Copy)]
pub struct StepList<T: Copy> {
    items: [Option<T>; MAX_STEPS + 2],
    len: usize,
}

impl<T: Copy + PartialEq> StepList<T> {
    fn new() -> Self {
        Self {
            items: [None; MAX_STEPS + 2],
            len: 0,
        }
    }
    fn push(&mut self, t: T) -> bool {
        if self.len == self.items.len() {
            return false;
        }
        self.items[self.len] = Some(t);
        self.len += 1;
        true
    }
    fn remove(&mut self, at: usize) {
        for i in at..self.len - 1 {
            self.items[i] = self.items[i + 1];
        }
        self.len -= 1;
        self.items[self.len] = None;
    }
    pub fn iter(&self) -> impl Iterator<Item = T> + '_ {
        self.items[..self.len]
            .iter()
            .map(|t| t.expect("within len"))
    }
    fn get(&self, i: usize) -> T {
        self.items[i].expect("within len")
    }
    fn position(&self, t: T) -> Option<usize> {
        self.iter().position(|x| x == t)
    }
    fn insert(&mut self, at: usize, t: T) {
        self.push(t);
        let mut i = self.len - 1;
        while i > at {
            self.items.swap(i, i - 1);
            i -= 1;
        }
    }
}

impl<T: Copy + PartialEq> PartialEq for StepList<T> {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.iter().eq(other.iter())
    }
}

/// One of UL's shipped orders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamedCycle {
    /// `standard_ul_cycle`, which `standard_iul_cycle` repeats: lapses as the
    /// month opens.
    Ul,
    /// `standard_vul_cycle`: as `Ul`, with interest before the death benefit.
    Vul,
    /// `standard_gul_cycle`: lapses after interest, then deaths.
    Gul,
    /// The list `iul_accumulation` and `vul_custom` ship: deaths, then lapses.
    DeathFirst,
}

/// The steps a named cycle may add.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CycleOptions {
    /// `EvaluateNoLapseGuarantee` immediately after `ApplyPremium`.
    pub nlg_after_premium: bool,
    /// `MaintainPolicyLoan` immediately after `CreditInterest`.
    pub loan_after_interest: bool,
    /// `ProcessWithdrawal` immediately after `MaintainPolicyLoan` (when
    /// present) or `CreditInterest`.
    pub has_withdrawal: bool,
}

/// A product's cycle, resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedCycle {
    pub cycle: NamedCycle,
    pub options: CycleOptions,
}

impl NamedCycle {
    pub const ALL: [NamedCycle; 4] = [Self::Ul, Self::Vul, Self::Gul, Self::DeathFirst];

    /// Expand this named cycle with the given `options`.
    pub fn expand(self, options: CycleOptions) -> Vec<CycleStep> {
        ResolvedCycle {
            cycle: self,
            options,
        }
        .steps()
    }

    /// The cycle's steps, without its options, as the full list a product
    /// with tax qualification runs.
    pub fn base_steps(self) -> &'static [CycleStep] {
        match self {
            Self::Ul => &[
                ApplyLapse,
                EnforceTaxLimits,
                ApplyPremium,
                DeductExpenseCharges,
                CalculateDeathBenefit,
                CalculateNAAR,
                DeductCOI,
                CreditInterest,
                ApplyMortality,
                CalculateSurrenderValue,
                Evaluate7702,
                RecordEndOfPeriod,
            ],
            Self::Vul => &[
                ApplyLapse,
                EnforceTaxLimits,
                ApplyPremium,
                DeductExpenseCharges,
                CreditInterest,
                CalculateDeathBenefit,
                CalculateNAAR,
                DeductCOI,
                ApplyMortality,
                CalculateSurrenderValue,
                Evaluate7702,
                RecordEndOfPeriod,
            ],
            // GUL's guarantee test is part of its cycle; resolution sees it as
            // the option, so `Gul` always resolves with `nlg_after_premium`.
            Self::Gul => &[
                EnforceTaxLimits,
                ApplyPremium,
                DeductExpenseCharges,
                CalculateDeathBenefit,
                CalculateNAAR,
                DeductCOI,
                CreditInterest,
                ApplyLapse,
                ApplyMortality,
                CalculateSurrenderValue,
                Evaluate7702,
                RecordEndOfPeriod,
            ],
            Self::DeathFirst => &[
                EnforceTaxLimits,
                ApplyPremium,
                DeductExpenseCharges,
                CreditInterest,
                CalculateDeathBenefit,
                CalculateNAAR,
                DeductCOI,
                ApplyMortality,
                ApplyLapse,
                CalculateSurrenderValue,
                Evaluate7702,
                RecordEndOfPeriod,
            ],
        }
    }
}

impl ResolvedCycle {
    /// The steps this cycle runs, options included, in order.
    pub fn steps(&self) -> Vec<CycleStep> {
        self.step_list().iter().collect()
    }

    fn step_list(&self) -> StepList<CycleStep> {
        let mut steps = StepList::new();
        for &s in self.cycle.base_steps() {
            steps.push(s);
        }
        if self.options.nlg_after_premium {
            let at = steps.position(ApplyPremium).expect("every cycle pays");
            steps.insert(at + 1, EvaluateNoLapseGuarantee);
        }
        if self.options.loan_after_interest {
            let at = steps.position(CreditInterest).expect("every cycle credits");
            steps.insert(at + 1, MaintainPolicyLoan);
        }
        if self.options.has_withdrawal {
            let anchor = if self.options.loan_after_interest {
                MaintainPolicyLoan
            } else {
                CreditInterest
            };
            let at = steps.position(anchor).expect("every cycle credits");
            steps.insert(at + 1, ProcessWithdrawal);
        }
        steps
    }
}

/// Whether a step does nothing for this product, so a list may include or
/// omit it and still be its named cycle (Q-3): the two placeholders always,
/// the two tax steps without `[tax_qualification]`, and `ProcessWithdrawal`
/// without `[withdrawal]`.
fn is_no_op(step: CycleStep, product: &UniversalLifeProduct) -> bool {
    match step {
        ApplyOtherDecrements | DeductSurrenderCharges => true,
        EnforceTaxLimits | Evaluate7702 => product.tax_qualification.is_none(),
        ProcessWithdrawal => product.withdrawal_spec.is_none(),
        _ => false,
    }
}

/// The steps that decide a cycle, for this product: no-ops dropped, and the
/// three options taken out and reported.
/// `None` when the list is longer than any named cycle could be.
fn essential(
    steps: &[CycleStep],
    product: &UniversalLifeProduct,
) -> Option<(StepList<CycleStep>, CycleOptions)> {
    let mut kept = StepList::new();
    for &s in steps {
        if !is_no_op(s, product) && !kept.push(s) {
            return None;
        }
    }
    let mut options = CycleOptions::default();
    if let Some(at) = kept.position(EvaluateNoLapseGuarantee)
        && at > 0
        && kept.get(at - 1) == ApplyPremium
    {
        kept.remove(at);
        options.nlg_after_premium = true;
    }
    if let Some(at) = kept.position(MaintainPolicyLoan)
        && at > 0
        && kept.get(at - 1) == CreditInterest
    {
        kept.remove(at);
        options.loan_after_interest = true;
    }
    if let Some(at) = kept.position(ProcessWithdrawal)
        && at > 0
        && kept.get(at - 1) == CreditInterest
    {
        kept.remove(at);
        options.has_withdrawal = true;
    }
    Some((kept, options))
}

/// Resolve a product's step list to its named cycle (REQ-203), or say which
/// cycles it could have used.
pub fn resolve(product: &UniversalLifeProduct) -> Result<ResolvedCycle, String> {
    if let Some((kept, options)) = essential(&product.cycle_steps, product) {
        for cycle in NamedCycle::ALL {
            let (base, _) = essential(cycle.base_steps(), product).expect("a named cycle fits");
            if base == kept {
                return Ok(ResolvedCycle { cycle, options });
            }
        }
    }
    Err(format!(
        "product '{}': cycle_steps {:?} is not one of UL's named cycles (Ul, Vul, Gul, \
         DeathFirst, each optionally with EvaluateNoLapseGuarantee after ApplyPremium, \
         MaintainPolicyLoan after CreditInterest, and ProcessWithdrawal after MaintainPolicyLoan)",
        product.product_id, product.cycle_steps
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn product(steps: Vec<CycleStep>, taxed: bool) -> UniversalLifeProduct {
        let mut p = UniversalLifeProduct::new("P", 40, 100_000.0, 1_200.0);
        p.cycle_steps = steps;
        p.tax_qualification = taxed.then(|| crate::tax7702::TaxQualificationSpec {
            test: crate::tax7702::TaxQualificationTest::CVAT,
            statutory_interest_rate: 0.04,
            mortality_basis: "2001_CSO".into(),
        });
        p
    }

    #[test]
    fn the_standard_cycles_resolve_to_their_names() {
        for (steps, cycle, nlg) in [
            (CycleStep::standard_ul_cycle(), NamedCycle::Ul, false),
            (CycleStep::standard_iul_cycle(), NamedCycle::Ul, false),
            (CycleStep::standard_vul_cycle(), NamedCycle::Vul, false),
            (CycleStep::standard_gul_cycle(), NamedCycle::Gul, true),
        ] {
            for taxed in [false, true] {
                let r = resolve(&product(steps.clone(), taxed)).unwrap();
                assert_eq!(r.cycle, cycle);
                assert_eq!(r.options.nlg_after_premium, nlg);
                assert!(!r.options.loan_after_interest);
            }
        }
    }

    #[test]
    fn options_and_no_ops_resolve() {
        let mut steps = CycleStep::standard_ul_cycle();
        let credit = steps.iter().position(|s| *s == CreditInterest).unwrap();
        steps.insert(credit + 1, MaintainPolicyLoan);
        let premium = steps.iter().position(|s| *s == ApplyPremium).unwrap();
        steps.insert(premium + 1, EvaluateNoLapseGuarantee);
        steps.push(ApplyOtherDecrements);
        steps.insert(0, DeductSurrenderCharges);
        let r = resolve(&product(steps, true)).unwrap();
        assert_eq!(r.cycle, NamedCycle::Ul);
        assert!(r.options.nlg_after_premium && r.options.loan_after_interest);
    }

    /// `iul_accumulation` and `vul_custom` omit both tax steps and carry no
    /// tax qualification, so their list is the death-first cycle.
    #[test]
    fn the_shipped_death_first_list_resolves_without_tax_qualification() {
        let list = vec![
            EnforceTaxLimits,
            ApplyPremium,
            DeductExpenseCharges,
            CreditInterest,
            CalculateDeathBenefit,
            CalculateNAAR,
            DeductCOI,
            ApplyMortality,
            ApplyLapse,
            CalculateSurrenderValue,
            RecordEndOfPeriod,
        ];
        assert_eq!(
            resolve(&product(list.clone(), false)).unwrap().cycle,
            NamedCycle::DeathFirst
        );
        // With tax qualification the missing Evaluate7702 matters.
        assert!(resolve(&product(list, true)).is_err());
    }

    #[test]
    fn an_unnamed_list_is_refused_with_the_names() {
        let mut steps = CycleStep::standard_ul_cycle();
        steps.swap(1, 2);
        let err = resolve(&product(steps, true)).unwrap_err();
        assert!(err.contains("'P'") && err.contains("DeathFirst"), "{err}");
    }

    #[test]
    fn withdrawal_option_expands_after_loan_or_interest_and_resolves() {
        let opts = CycleOptions {
            nlg_after_premium: false,
            loan_after_interest: true,
            has_withdrawal: true,
        };
        let expanded = NamedCycle::Ul.expand(opts);
        let credit = expanded.iter().position(|s| *s == CreditInterest).unwrap();
        assert_eq!(expanded[credit + 1], MaintainPolicyLoan);
        assert_eq!(expanded[credit + 2], ProcessWithdrawal);

        let mut p = product(expanded.clone(), true);
        p.withdrawal_spec = Some(crate::loans::WithdrawalSpec {
            free_withdrawal_pct: 0.10,
            fee_per_withdrawal: 25.0,
            available_after_year: 1,
            min_remaining_face: 25_000.0,
        });
        let r = resolve(&p).unwrap();
        assert_eq!(r.cycle, NamedCycle::Ul);
        assert_eq!(r.options, opts);

        // Without withdrawal_spec, ProcessWithdrawal is treated as a no-op.
        p.withdrawal_spec = None;
        let r_noop = resolve(&p).unwrap();
        assert!(!r_noop.options.has_withdrawal);
    }
}
