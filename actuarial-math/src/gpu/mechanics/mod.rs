//! Composable GPU kernel mechanic library (Issue #423, Phase 2).
//!
//! Each product mechanic is a self-contained [`KernelMechanic`] owning:
//! - its per-policy input fields ([`PolicyFieldDef`]),
//! - its auxiliary lookup tables ([`AuxTableDef`]),
//! - its loop-invariant `init_lets` and mutable `state_vars`,
//! - its month-step IR statements tagged by [`CyclePhase`], and
//! - a **mandatory** [`UlFinitenessContract`] statically validated at IR assembly time.
//!
//! [`assemble_schema`] and [`assemble_kernel`] merge a slice of mechanics into a
//! [`KernelSchema`] and statically validated [`KernelSpec`], rejecting duplicate
//! fields, tables, state variables, undefined identifiers, mutability violations,
//! and type mismatches at assembly time.

pub mod core_loop;
pub mod crediting;
pub mod death_benefit_coi;
pub mod expenses;
pub mod mortality_maturity;
pub mod nlg;
pub mod policy_loans;
pub mod surrender_charge;

use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

use super::kernel_ir::{
    BinOp, Expr, IrValidationError, KernelSpec, StateVar, Stmt, validate_kernel_ir,
};
use super::schema::{AuxTableDef, KernelSchema, PolicyFieldDef};

/// Unique identifier for a composable GPU kernel mechanic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum MechanicId {
    CoreAccountValue,
    ModalPremium,
    SurrenderCharge,
    BasicNlgMmp,
    ShadowAccountNlg,
    PremiumFundingNlg,
    StructuredExpenses,
    DeathBenefitCorridor,
    BandedCoi,
    CreditingFloorSpread,
    PolicyLoans,
    PreferredLoans,
    MortalityAndMaturity,
    // ── Variable Annuity (`KernelId::VariableAnnuity`) mechanics ──
    VaSeparateAccount,
    VaGmdb,
    VaFiniteGmwb,
    VaLifetimeGlwb,
    VaGmab,
    VaGmmb,
    VaGmib,
    // ── RILA (`KernelId::Rila`) mechanics (#446 D6) ──
    RilaIndexLinked,
    RilaAg54Interim,
    RilaRopDeath,
    RilaMgsvFloor,
    // ── Indexed Universal Life (`KernelId::Iul`) mechanics (#446 D6) ──
    IulFixedHolding,
    IulIndexedSegment,
    IulChargeDeduction,
    IulDeathAndLapse,
}

impl MechanicId {
    /// Complete list of all currently registered UL mechanics.
    pub const ALL_UL: &'static [MechanicId] = &[
        MechanicId::CoreAccountValue,
        MechanicId::ModalPremium,
        MechanicId::SurrenderCharge,
        MechanicId::BasicNlgMmp,
        MechanicId::ShadowAccountNlg,
        MechanicId::PremiumFundingNlg,
        MechanicId::StructuredExpenses,
        MechanicId::DeathBenefitCorridor,
        MechanicId::BandedCoi,
        MechanicId::CreditingFloorSpread,
        MechanicId::PolicyLoans,
        MechanicId::PreferredLoans,
        MechanicId::MortalityAndMaturity,
    ];

    /// Complete list of all currently registered Variable Annuity mechanics.
    pub const ALL_VA: &'static [MechanicId] = &[
        MechanicId::VaSeparateAccount,
        MechanicId::VaGmdb,
        MechanicId::VaFiniteGmwb,
        MechanicId::VaLifetimeGlwb,
        MechanicId::VaGmab,
        MechanicId::VaGmmb,
        MechanicId::VaGmib,
    ];

    /// Complete list of all currently registered RILA mechanics (`#446` D6).
    pub const ALL_RILA: &'static [MechanicId] = &[
        MechanicId::RilaIndexLinked,
        MechanicId::RilaAg54Interim,
        MechanicId::RilaRopDeath,
        MechanicId::RilaMgsvFloor,
    ];

    /// Complete list of all currently registered IUL mechanics (`#446` D6).
    pub const ALL_IUL: &'static [MechanicId] = &[
        MechanicId::IulFixedHolding,
        MechanicId::IulIndexedSegment,
        MechanicId::IulChargeDeduction,
        MechanicId::IulDeathAndLapse,
    ];
}

/// Ordered month-step hook points matching `FlexibleProductEngine::standard_ul_cycle()`.
///
/// Mechanics attach IR statements to one or more phases; [`assemble_kernel`]
/// emits phases in ascending enum order and preserves mechanic order within each
/// phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CyclePhase {
    LoopGuard,
    CreditingRateResolve,
    DecrementLookup,
    BopLapse,
    Premium,
    NlgPreCharge,
    Expenses,
    DeathBenefitAndNaar,
    CoiLookup,
    CoiAdjust,
    CoiDeduct,
    CreditInterest,
    NlgPostCredit,
    PolicyLoanRateResolve,
    PolicyLoan,
    Mortality,
    TerminationAndMaturity,
    EmitCashFlow,
    AdvanceCounters,
}

/// Mandatory numeric finiteness contract for a UL [`KernelMechanic`].
///
/// `inner_loop.wgsl` reduces monthly policy cash flows in `f32` workgroup
/// shared memory with per-tile Neumaier compensation (zero `i32` atomics, so
/// no `i32` accumulator overflow). Matching `VaFinitenessContract` and
/// `gpu::ir::FinitenessContract`, every UL mechanic
/// must declare either [`UlFinitenessContract::BoundedCashFlow`] (naming its
/// worst-case per-month dollar envelope and finiteness guarantee) or
/// [`UlFinitenessContract::None`] (permitted ONLY when static IR inspection
/// proves the mechanic neither emits `EmitNcf`, increases `av`, nor mutates
/// cash-flow, crediting-rate, or loan variables).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UlFinitenessContract {
    /// Mechanic cannot emit cash flows or increase `av` / crediting / loan state.
    None { rationale: &'static str },
    /// Mechanic contributes bounded cash flows or state updates that preserve
    /// `f32` finiteness under finite policy/table inputs.
    BoundedCashFlow {
        envelope_description: &'static str,
        preserves_f32_finite: bool,
    },
}

/// Self-contained specification of one composable GPU kernel mechanic.
#[derive(Debug, Clone)]
pub struct KernelMechanic {
    pub id: MechanicId,
    pub policy_fields: &'static [PolicyFieldDef],
    pub aux_tables: &'static [AuxTableDef],
    pub init_lets: Vec<Stmt>,
    pub state_vars: Vec<StateVar>,
    pub phases: Vec<(CyclePhase, Vec<Stmt>)>,
    pub finiteness: UlFinitenessContract,
}

/// Legacy Phase-1 field slot order for `UlStandard` (`PolicyInput`, 128B).
///
/// Existing 32 fields retain their exact wire/GPU layout; any field added by a
/// new mechanic automatically appends after these slots without editing this list.
const UL_LEGACY_FIELD_ORDER: &[&str] = &[
    "account_value",
    "face_amount",
    "premium_monthly",
    "attained_age_months",
    "remaining_months",
    "policy_month",
    "weight",
    "shadow_av",
    "shadow_rate_monthly",
    "has_nlg",
    "loan_balance",
    "loan_rate_monthly",
    "db_option",
    "expense_per_policy_monthly",
    "expense_per_unit_monthly",
    "premium_load_pct",
    "guaranteed_rate_monthly",
    "crediting_spread_monthly",
    "premium_interval_months",
    "basic_nlg_period_months",
    "basic_nlg_mmp",
    "basic_nlg_credited",
    "basic_nlg_required",
    "nlg_accum_value",
    "nlg_accum_rate_monthly",
    "nlg_guarantee_months",
    "nlg_flags",
    "loan_accrued_interest",
    "loaned_av",
    "loan_credited_rate_monthly",
    "loan_mode",
    "loan_utilization_rate",
];

/// Legacy Phase-1 auxiliary table order for `UlStandard` (`Params`, 128B).
/// New tables added by mechanics append automatically after these slots.
const UL_LEGACY_TABLE_ORDER: &[&str] = &[
    "lapse_table",
    "surrender_charge_table",
    "corridor_table",
    "coi_table",
    "charge_per_policy_table",
    "charge_per_unit_table",
    "premium_load_table",
    "expense_rate_av_table",
    "banded_coi_table",
    "nlg_schedule_table",
];

/// Legacy Phase-1 `init_lets` declaration order (preserves byte-identical WGSL).
const UL_LEGACY_INIT_ORDER: &[&str] = &[
    "face_per_thousand",
    "prem_interval",
    "one_plus_coi_disc",
    "init_age_idx",
];

/// Legacy Phase-1 `state_vars` declaration order (preserves byte-identical WGSL).
const UL_LEGACY_STATE_ORDER: &[&str] = &[
    "av",
    "inforce",
    "shadow_av",
    "loan_balance",
    "basic_nlg_credited",
    "basic_nlg_required",
    "nlg_accum",
    "pf_nlg_active",
    "pf_nlg_ever_failed",
    "loan_accrued",
    "loaned_av",
    "dur_month",
    "dur_mod_12",
    "dur_year",
    "age_idx",
    "age_year",
    "age_mod_12",
    "prem_rem",
];

fn sort_key(name: &str, legacy_order: &[&str], fallback_idx: usize) -> (usize, usize) {
    match legacy_order.iter().position(|&n| n == name) {
        Some(pos) => (0, pos),
        None => (1, fallback_idx),
    }
}

/// Assemble a [`KernelSchema`] from a slice of [`KernelMechanic`]s, rejecting
/// duplicate mechanic IDs, duplicate policy fields, and duplicate aux tables.
pub fn assemble_schema(
    name: &'static str,
    mechanics: &[KernelMechanic],
    legacy_field_order: &[&str],
    legacy_table_order: &[&str],
) -> Result<KernelSchema, IrValidationError> {
    let mut seen_mechanics = HashSet::new();
    let mut seen_fields = HashSet::new();
    let mut seen_tables = HashSet::new();
    let mut policy_fields = Vec::new();
    let mut aux_tables = Vec::new();

    for mech in mechanics {
        if !seen_mechanics.insert(mech.id) {
            return Err(IrValidationError::new(format!(
                "duplicate mechanic {:?} in kernel '{name}'",
                mech.id
            )));
        }
        for &f in mech.policy_fields {
            if !seen_fields.insert(f.name) {
                return Err(IrValidationError::new(format!(
                    "duplicate policy field '{}' contributed by mechanic {:?}",
                    f.name, mech.id
                )));
            }
            policy_fields.push((policy_fields.len(), f));
        }
        for &t in mech.aux_tables {
            if !seen_tables.insert(t.name) {
                return Err(IrValidationError::new(format!(
                    "duplicate aux table '{}' contributed by mechanic {:?}",
                    t.name, mech.id
                )));
            }
            aux_tables.push((aux_tables.len(), t));
        }
    }

    policy_fields.sort_by_key(|(idx, f)| sort_key(f.name, legacy_field_order, *idx));
    aux_tables.sort_by_key(|(idx, t)| sort_key(t.name, legacy_table_order, *idx));

    Ok(KernelSchema {
        name,
        policy_fields: policy_fields.into_iter().map(|(_, f)| f).collect(),
        aux_tables: aux_tables.into_iter().map(|(_, t)| t).collect(),
    })
}

/// Variables whose mutation can create or amplify cash-flow magnitude or AV
/// growth; any mechanic binding or assigning them MUST declare
/// [`UlFinitenessContract::BoundedCashFlow`] rather than
/// [`UlFinitenessContract::None`].
const OVERFLOW_SENSITIVE_VARS: &[&str] = &[
    "credited_rate",
    "premium_per_unit",
    "surrender_benefit",
    "death_benefit_paid",
    "maturity_benefit",
    "loan_balance",
    "loan_accrued",
    "loaned_av",
    "loan_rate",
    "loan_cred_rate",
    "loan_draw",
    "loan_repay",
];

fn is_pure_av_deduction(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::Bin(BinOp::Sub, lhs, _) if matches!(lhs.as_ref(), Expr::Var("av"))
    )
}

fn scan_overflow_effects(stmts: &[Stmt], violations: &mut Vec<String>) {
    for stmt in stmts {
        match stmt {
            Stmt::EmitNcf { .. } => {
                violations.push("emits Stmt::EmitNcf cash flows".to_string());
            }
            Stmt::Let { name, .. } | Stmt::Var { name, .. } => {
                if OVERFLOW_SENSITIVE_VARS.contains(name) {
                    violations.push(format!("binds overflow-sensitive variable '{name}'"));
                }
            }
            Stmt::Assign { name, expr } => {
                if *name == "av" {
                    if !is_pure_av_deduction(expr) {
                        violations.push(
                            "assigns 'av' with an expression that is not a pure deduction `av - x`"
                                .to_string(),
                        );
                    }
                } else if OVERFLOW_SENSITIVE_VARS.contains(name) {
                    violations.push(format!("assigns overflow-sensitive variable '{name}'"));
                }
            }
            Stmt::If {
                then_body,
                else_body,
                ..
            } => {
                scan_overflow_effects(then_body, violations);
                scan_overflow_effects(else_body, violations);
            }
            Stmt::For { body, .. } | Stmt::Block(body) => {
                scan_overflow_effects(body, violations);
            }
            Stmt::Comment(_)
            | Stmt::Break
            | Stmt::Terminate
            | Stmt::ArrayAssign { .. }
            | Stmt::Return(_)
            | Stmt::Intrinsic { .. } => {}
        }
    }
}

/// Statically verify that a mechanic's declared [`UlFinitenessContract`] is
/// consistent with the IR statements it emits (E15):
/// - Every mechanic's `init_lets`, `state_vars`, and `phases` are scanned via
///   shared `gpu::ir::validate::validate_finiteness_groups` for non-finite
///   float literals (`NaN` / `±Inf`) and unguarded divisions/moduli.
/// - `UlFinitenessContract::BoundedCashFlow` must additionally state a
///   non-empty envelope description and `preserves_f32_finite == true`.
/// - `UlFinitenessContract::None` must state a non-empty rationale AND may not
///   emit `EmitNcf`, increase `av`, or bind/mutate cash-flow, rate, or loan vars.
pub fn validate_mechanic_finiteness(mech: &KernelMechanic) -> Result<(), IrValidationError> {
    let state_inits: Vec<(&'static str, &Expr)> = mech
        .state_vars
        .iter()
        .map(|sv| (sv.name, &sv.init))
        .collect();
    let phase_groups: Vec<&[Stmt]> = mech.phases.iter().map(|(_, s)| s.as_slice()).collect();
    let ctx = super::ir::validate::ValidationContext {
        policy_fields: None,
        initial_nonzero: &[],
        call_contracts: &[],
        intrinsic_contracts: &[],
    };
    super::ir::validate::validate_finiteness_groups(
        &format!("UL mechanic {:?}", mech.id),
        &mech.init_lets,
        &state_inits,
        &phase_groups,
        &ctx,
    )?;

    match mech.finiteness {
        UlFinitenessContract::BoundedCashFlow {
            envelope_description,
            preserves_f32_finite,
        } => {
            if envelope_description.trim().is_empty() {
                return Err(IrValidationError::new(format!(
                    "UL mechanic {:?} declares BoundedCashFlow with an empty envelope_description",
                    mech.id
                )));
            }
            if !preserves_f32_finite {
                return Err(IrValidationError::new(format!(
                    "UL mechanic {:?} does not preserve f32 finiteness",
                    mech.id
                )));
            }
            Ok(())
        }
        UlFinitenessContract::None { rationale } => {
            if rationale.trim().is_empty() {
                return Err(IrValidationError::new(format!(
                    "UL mechanic {:?} declares UlFinitenessContract::None with an empty rationale",
                    mech.id
                )));
            }
            let mut violations = Vec::new();
            for (_phase, stmts) in &mech.phases {
                scan_overflow_effects(stmts, &mut violations);
            }
            if !violations.is_empty() {
                return Err(IrValidationError::new(format!(
                    "UL mechanic {:?} cannot declare UlFinitenessContract::None because its IR {}",
                    mech.id,
                    violations.join("; ")
                )));
            }
            Ok(())
        }
    }
}

/// Assemble a statically validated [`KernelSpec`] from a [`KernelSchema`] and
/// slice of [`KernelMechanic`]s.
///
/// Rejects duplicate `init_lets` / `state_vars`, enforces IR-checked
/// [`UlFinitenessContract`] soundness via [`validate_mechanic_finiteness`],
/// merges statements in strict [`CyclePhase`] order (preserving mechanic order
/// within each phase), and runs [`validate_kernel_ir`] to verify every field,
/// table, parameter, variable scope, mutability rule, and scalar type.
pub fn assemble_kernel(
    schema: &KernelSchema,
    mechanics: &[KernelMechanic],
    legacy_init_order: &[&str],
    legacy_state_order: &[&str],
) -> Result<KernelSpec, IrValidationError> {
    let mut seen_inits = HashSet::new();
    let mut seen_states = HashSet::new();
    let mut init_lets: Vec<(usize, &'static str, Stmt)> = Vec::new();
    let mut state_vars: Vec<(usize, StateVar)> = Vec::new();
    let mut by_phase: BTreeMap<CyclePhase, Vec<Stmt>> = BTreeMap::new();

    for mech in mechanics {
        validate_mechanic_finiteness(mech)?;
        for stmt in &mech.init_lets {
            let init_name = match stmt {
                Stmt::Let { name, .. } | Stmt::Var { name, .. } => *name,
                other => {
                    return Err(IrValidationError::new(format!(
                        "mechanic {:?} init_lets may only contain Let/Var bindings, found {:?}",
                        mech.id, other
                    )));
                }
            };
            if !seen_inits.insert(init_name) {
                return Err(IrValidationError::new(format!(
                    "duplicate init binding '{init_name}' contributed by mechanic {:?}",
                    mech.id
                )));
            }
            init_lets.push((init_lets.len(), init_name, stmt.clone()));
        }
        for sv in &mech.state_vars {
            if !seen_states.insert(sv.name) {
                return Err(IrValidationError::new(format!(
                    "duplicate state variable '{}' contributed by mechanic {:?}",
                    sv.name, mech.id
                )));
            }
            state_vars.push((state_vars.len(), sv.clone()));
        }
        for (phase, stmts) in &mech.phases {
            by_phase
                .entry(*phase)
                .or_default()
                .extend(stmts.iter().cloned());
        }
    }

    init_lets.sort_by_key(|(idx, name, _)| sort_key(name, legacy_init_order, *idx));
    state_vars.sort_by_key(|(idx, sv)| sort_key(sv.name, legacy_state_order, *idx));

    let mut month_body = Vec::new();
    for (_phase, mut stmts) in by_phase {
        month_body.append(&mut stmts);
    }

    let spec = KernelSpec {
        init_lets: init_lets.into_iter().map(|(_, _, s)| s).collect(),
        state_vars: state_vars.into_iter().map(|(_, sv)| sv).collect(),
        month_body,
    };
    validate_kernel_ir(schema, &spec)?;
    Ok(spec)
}

/// Ordered list of all 12 composable mechanics comprising the `UlStandard` kernel.
///
/// Order within shared [`CyclePhase`]s matters:
/// - `DecrementLookup`: `CoreAccountValue` (`qx`) before `SurrenderCharge` (`lapse_rate`, `sc_rate`)
/// - `NlgPreCharge`: `PremiumFundingNlg` (2a) before `BasicNlgMmp` (2b)
/// - `AdvanceCounters`: `CoreAccountValue` (`dur_*`, `age_*`) before `ModalPremium` (`prem_rem`)
pub fn ul_mechanics() -> Vec<KernelMechanic> {
    vec![
        core_loop::core_account_value_mechanic(),
        core_loop::modal_premium_mechanic(),
        crediting::crediting_floor_spread_mechanic(),
        surrender_charge::surrender_charge_mechanic(),
        nlg::premium_funding_nlg_mechanic(),
        nlg::basic_nlg_mmp_mechanic(),
        nlg::shadow_account_nlg_mechanic(),
        expenses::structured_expenses_mechanic(),
        death_benefit_coi::death_benefit_corridor_mechanic(),
        death_benefit_coi::banded_coi_mechanic(),
        policy_loans::preferred_loans_mechanic(),
        policy_loans::policy_loans_mechanic(),
        mortality_maturity::mortality_and_maturity_mechanic(),
    ]
}

/// Supported [`MechanicId`]s for the `UlStandard` kernel (cached from [`ul_mechanics`]).
pub fn ul_supported_mechanic_ids() -> &'static [MechanicId] {
    static IDS: OnceLock<Vec<MechanicId>> = OnceLock::new();
    IDS.get_or_init(|| ul_mechanics().into_iter().map(|m| m.id).collect())
        .as_slice()
}

/// Assemble the authoritative `UlStandard` [`KernelSchema`] from [`ul_mechanics`].
pub fn ul_kernel_schema() -> KernelSchema {
    let mechanics = ul_mechanics();
    assemble_schema(
        "ul_standard",
        &mechanics,
        UL_LEGACY_FIELD_ORDER,
        UL_LEGACY_TABLE_ORDER,
    )
    .expect("ul_mechanics() must assemble a valid schema")
}

/// Assemble and statically validate the authoritative `UlStandard` [`KernelSpec`]
/// from [`ul_mechanics`].
pub fn ul_kernel_spec() -> KernelSpec {
    let mechanics = ul_mechanics();
    let schema = assemble_schema(
        "ul_standard",
        &mechanics,
        UL_LEGACY_FIELD_ORDER,
        UL_LEGACY_TABLE_ORDER,
    )
    .expect("ul_mechanics() must assemble a valid schema");
    assemble_kernel(
        &schema,
        &mechanics,
        UL_LEGACY_INIT_ORDER,
        UL_LEGACY_STATE_ORDER,
    )
    .expect("ul_mechanics() must assemble a statically valid kernel IR")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::kernel_ir::{Type, emit_rust, emit_wgsl, lit_f};
    use crate::gpu::schema::{DefaultValue, ScalarType};

    #[test]
    fn ul_mechanics_cover_all_registered_ids_without_duplicates() {
        let mechs = ul_mechanics();
        let ids: HashSet<MechanicId> = mechs.iter().map(|m| m.id).collect();
        assert_eq!(
            ids.len(),
            mechs.len(),
            "duplicate MechanicId in ul_mechanics"
        );
        for &expected in MechanicId::ALL_UL {
            assert!(
                ids.contains(&expected),
                "MechanicId::{expected:?} missing from ul_mechanics()"
            );
        }
        assert_eq!(ids.len(), MechanicId::ALL_UL.len());
    }

    #[test]
    fn assembled_ul_wgsl_and_rust_are_byte_identical_to_checked_in_files() {
        let spec = ul_kernel_spec();
        assert_eq!(
            emit_wgsl(&spec),
            include_str!("../inner_loop.wgsl"),
            "mechanic-assembled WGSL must be byte-identical to inner_loop.wgsl"
        );
        assert_eq!(
            emit_rust(&spec),
            include_str!("../generated_kernel.rs"),
            "mechanic-assembled Rust kernel must be byte-identical to generated_kernel.rs"
        );
    }

    #[test]
    fn assembler_rejects_duplicate_policy_field_aux_table_and_state_var() {
        static DUP_FIELD: &[PolicyFieldDef] = &[PolicyFieldDef {
            name: "account_value",
            ty: ScalarType::Float,
            default: DefaultValue::F64(0.0),
            serde_alias: None,
            doc: "dup",
        }];
        static DUP_TABLE: &[AuxTableDef] = &[AuxTableDef {
            name: "lapse_table",
            wgsl_offset: "dup_off",
            wgsl_len: "dup_len",
            doc: "dup",
        }];

        let mut dup_field_mechs = vec![core_loop::core_account_value_mechanic()];
        dup_field_mechs.push(KernelMechanic {
            id: MechanicId::ModalPremium,
            policy_fields: DUP_FIELD,
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![],
            finiteness: UlFinitenessContract::None { rationale: "test" },
        });
        let err = assemble_schema("dup_field", &dup_field_mechs, &[], &[]).unwrap_err();
        assert!(
            err.to_string()
                .contains("duplicate policy field 'account_value'"),
            "unexpected error: {err}"
        );

        let mut dup_table_mechs = vec![surrender_charge::surrender_charge_mechanic()];
        dup_table_mechs.push(KernelMechanic {
            id: MechanicId::BandedCoi,
            policy_fields: &[],
            aux_tables: DUP_TABLE,
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![],
            finiteness: UlFinitenessContract::None { rationale: "test" },
        });
        let err = assemble_schema("dup_table", &dup_table_mechs, &[], &[]).unwrap_err();
        assert!(
            err.to_string()
                .contains("duplicate aux table 'lapse_table'"),
            "unexpected error: {err}"
        );

        let mut dup_state_mechs = vec![core_loop::core_account_value_mechanic()];
        dup_state_mechs.push(KernelMechanic {
            id: MechanicId::ModalPremium,
            policy_fields: &[],
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![StateVar {
                name: "av",
                ty: Type::Float,
                init: lit_f(0.0),
            }],
            phases: vec![],
            finiteness: UlFinitenessContract::None { rationale: "test" },
        });
        let schema = assemble_schema("dup_state", &dup_state_mechs, &[], &[]).unwrap();
        let err = assemble_kernel(&schema, &dup_state_mechs, &[], &[]).unwrap_err();
        assert!(
            err.to_string().contains("duplicate state variable 'av'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn finiteness_validator_rejects_unbacked_none_and_invalid_bounded_contracts() {
        use crate::gpu::kernel_ir::{add, var};

        // 1. All production UL mechanics pass IR-checked finiteness validation.
        for mech in ul_mechanics() {
            validate_mechanic_finiteness(&mech)
                .unwrap_or_else(|e| panic!("production mechanic {:?} failed: {e}", mech.id));
        }

        // 2. Empty envelope_description or preserves_f32_finite=false is rejected.
        let empty_envelope = KernelMechanic {
            id: MechanicId::ModalPremium,
            policy_fields: &[],
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![],
            finiteness: UlFinitenessContract::BoundedCashFlow {
                envelope_description: "   ",
                preserves_f32_finite: true,
            },
        };
        let err = validate_mechanic_finiteness(&empty_envelope).unwrap_err();
        assert!(
            err.to_string().contains("empty envelope_description"),
            "{err}"
        );

        let non_finite = KernelMechanic {
            id: MechanicId::ModalPremium,
            policy_fields: &[],
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![],
            finiteness: UlFinitenessContract::BoundedCashFlow {
                envelope_description: "unbounded",
                preserves_f32_finite: false,
            },
        };
        let err = validate_mechanic_finiteness(&non_finite).unwrap_err();
        assert!(
            err.to_string().contains("does not preserve f32 finiteness"),
            "{err}"
        );

        // 2b. E15: BoundedCashFlow mechanics with non-finite literals or unguarded
        // divisions are statically rejected by the IR AST scanner.
        let nan_lit = KernelMechanic {
            id: MechanicId::ModalPremium,
            policy_fields: &[],
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![(
                CyclePhase::Premium,
                vec![Stmt::Let {
                    name: "bad",
                    expr: lit_f(f64::NAN),
                }],
            )],
            finiteness: UlFinitenessContract::BoundedCashFlow {
                envelope_description: "claims bounded but emits NaN",
                preserves_f32_finite: true,
            },
        };
        let err = validate_mechanic_finiteness(&nan_lit).unwrap_err();
        assert!(
            err.to_string().contains("non-finite float literal"),
            "{err}"
        );

        let unguarded_div = KernelMechanic {
            id: MechanicId::ModalPremium,
            policy_fields: &[],
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![(
                CyclePhase::Premium,
                vec![Stmt::Let {
                    name: "ratio",
                    expr: crate::gpu::kernel_ir::div(var("av"), var("maybe_zero")),
                }],
            )],
            finiteness: UlFinitenessContract::BoundedCashFlow {
                envelope_description: "claims bounded but divides by unguarded var",
                preserves_f32_finite: true,
            },
        };
        let err = validate_mechanic_finiteness(&unguarded_div).unwrap_err();
        assert!(
            err.to_string()
                .contains("unguarded potentially-zero denominator"),
            "{err}"
        );

        // 3. Empty rationale on UlFinitenessContract::None is rejected.
        let empty_rationale = KernelMechanic {
            id: MechanicId::BandedCoi,
            policy_fields: &[],
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![],
            finiteness: UlFinitenessContract::None { rationale: "   " },
        };
        let err = validate_mechanic_finiteness(&empty_rationale).unwrap_err();
        assert!(err.to_string().contains("empty rationale"), "{err}");

        // 4. Emitting EmitNcf while declaring UlFinitenessContract::None is rejected.
        let sneaky_ncf = KernelMechanic {
            id: MechanicId::ModalPremium,
            policy_fields: &[],
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![(
                CyclePhase::EmitCashFlow,
                vec![Stmt::EmitNcf { ncf: lit_f(100.0) }],
            )],
            finiteness: UlFinitenessContract::None {
                rationale: "claimed none",
            },
        };
        let err = validate_mechanic_finiteness(&sneaky_ncf).unwrap_err();
        assert!(err.to_string().contains("EmitNcf"), "{err}");

        // 5. Increasing `av` (`av = av + bonus`) while declaring None is rejected.
        let sneaky_av_boost = KernelMechanic {
            id: MechanicId::CreditingFloorSpread,
            policy_fields: &[],
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![(
                CyclePhase::CreditInterest,
                vec![Stmt::Assign {
                    name: "av",
                    expr: add(var("av"), lit_f(500.0)),
                }],
            )],
            finiteness: UlFinitenessContract::None {
                rationale: "claimed none",
            },
        };
        let err = validate_mechanic_finiteness(&sneaky_av_boost).unwrap_err();
        assert!(err.to_string().contains("not a pure deduction"), "{err}");

        // 6. Mutating a cash-flow/loan-sensitive variable (`loan_balance`) with None is rejected.
        let sneaky_loan = KernelMechanic {
            id: MechanicId::PolicyLoans,
            policy_fields: &[],
            aux_tables: &[],
            init_lets: vec![],
            state_vars: vec![],
            phases: vec![(
                CyclePhase::PolicyLoan,
                vec![Stmt::Assign {
                    name: "loan_balance",
                    expr: add(var("loan_balance"), lit_f(100.0)),
                }],
            )],
            finiteness: UlFinitenessContract::None {
                rationale: "claimed none",
            },
        };
        let err = validate_mechanic_finiteness(&sneaky_loan).unwrap_err();
        assert!(err.to_string().contains("loan_balance"), "{err}");
    }
}
