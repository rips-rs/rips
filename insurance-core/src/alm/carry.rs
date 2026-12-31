//! Per-block reserve carry store and movement provenance (`spec/reserve-carry-path`).

use std::collections::HashMap;

use flexible_engine::inner_loop::{CarryKind, CarryPath};
use flexible_engine::{InnerLoopConfig, adjust_reserve_to_valuation_date};

use super::{
    AlmOrchestrator, PolicyReserveProvenance, PolicyStateEntry, ReserveMovement, ReserveSource,
};

/// `spec/reserve-carry-path` §3.1 — what the store keeps per (block, policy, basis).
pub(super) struct CarryEntry {
    pub(super) fired_at: u32,
    /// `None` when the firing was not asked for a path (the next month
    /// fires again): nothing was expected, so the next firing's change is
    /// all accrual, and a carried month — a schedule change — holds the
    /// fired value.
    pub(super) path: Option<CarryPath>,
    /// The fired per-unit value on the policy-month grid: what is held when
    /// the path has no value for a month.
    pub(super) r_fired: f64,
    pub(super) monthly_rate: f64,
    /// Per-unit value the block last reported (valuation-date adjusted).
    pub(super) last_r: f64,
    /// Actual in force the block last reported.
    pub(super) last_inforce: f64,
    /// Liability model tier of the firing that populated this carry entry.
    pub(super) model_tier: actuarial_math::gpvad::ReserveModelTier,
}

/// Per-block flat carry store (`CORE-2`, #297): contiguous `Option<CarryEntry>`
/// slots (`None` represents `r_prev = 0`) indexed by
/// `policy_carry_offsets[policy_idx] + basis_idx`, supporting heterogeneous
/// multi-product blocks where basis counts vary per policy.
#[derive(Default)]
pub(super) struct BlockCarryStore {
    pub(super) carry_entries: Vec<Option<CarryEntry>>,
    pub(super) policy_carry_offsets: Vec<usize>,
}

impl BlockCarryStore {
    fn ensure_layout(
        &mut self,
        policies: &[PolicyStateEntry],
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
    ) {
        if self.policy_carry_offsets.len() == policies.len() + 1 {
            return;
        }
        let mut offsets = Vec::with_capacity(policies.len() + 1);
        let mut cursor = 0usize;
        for entry in policies {
            offsets.push(cursor);
            let n_bases = inner_loop_configs
                .get(&entry.product_key)
                .map_or(0, |cfg| cfg.valuations.len());
            cursor += n_bases;
        }
        offsets.push(cursor);
        let mut entries = Vec::with_capacity(cursor);
        entries.resize_with(cursor, || None);
        self.policy_carry_offsets = offsets;
        self.carry_entries = entries;
    }

    #[inline]
    pub(super) fn policy_slots_mut(&mut self, policy_idx: usize) -> &mut [Option<CarryEntry>] {
        let start = self.policy_carry_offsets[policy_idx];
        let end = self.policy_carry_offsets[policy_idx + 1];
        &mut self.carry_entries[start..end]
    }

    #[inline]
    pub(super) fn split_mut(&mut self) -> (&[usize], &mut [Option<CarryEntry>]) {
        (&self.policy_carry_offsets, &mut self.carry_entries)
    }
}

/// Drop guard returning a checked-out [`BlockCarryStore`] to `AlmOrchestrator.carry`
/// at the end of a block-month reserve pass (even on early return or panic).
pub(super) struct BlockCarryGuard<'a> {
    orch: &'a AlmOrchestrator,
    block_id: String,
    store: Option<BlockCarryStore>,
}

impl BlockCarryGuard<'_> {
    pub(super) fn store_mut(&mut self) -> &mut BlockCarryStore {
        self.store.as_mut().expect("BlockCarryGuard active")
    }
}

impl Drop for BlockCarryGuard<'_> {
    fn drop(&mut self) {
        if let Some(store) = self.store.take()
            && let Ok(mut map) = self.orch.scenario_state().carry.lock()
        {
            map.insert(std::mem::take(&mut self.block_id), store);
        }
    }
}

impl AlmOrchestrator {
    /// `spec/reserve-carry-path` §3.2 — after a firing: the movement split
    /// against what the block last reported for this policy and basis, then
    /// the new path goes into the store. `reserve` is the fired per-unit
    /// value on the policy-month grid, `adjusted` the same brought to the
    /// valuation date; the path is stored on the grid and adjusted when
    /// read. No path (FR-7) stores the fired value flat.
    /// Keep one audit policy's reserve provenance for the tracestore
    /// (`audit_reserve_provenance`); a no-op for every other policy.
    fn record_reserve_provenance(
        &self,
        policy_id: &str,
        alm_month: u32,
        basis: &str,
        provenance: PolicyReserveProvenance,
    ) {
        if self.audit_policy_ids.is_empty() || !self.audit_policy_ids.contains(policy_id) {
            return;
        }
        if let Ok(mut map) = self.audit_reserve_provenance.lock() {
            map.insert(
                (policy_id.to_string(), alm_month, basis.to_string()),
                provenance,
            );
        }
    }

    /// Merge a `ReserveMovement` delta in place.
    #[inline]
    pub(super) fn merge_reserve_movement(m: &mut ReserveMovement, delta: ReserveMovement) {
        m.release += delta.release;
        m.accrual += delta.accrual;
        m.true_up += delta.true_up;
        m.fired += delta.fired;
        m.carried += delta.carried;
        m.carried_flat += delta.carried_flat;
        if delta.model_tier == actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel {
            m.model_tier = actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel;
        }
    }

    /// Accumulate a `ReserveMovement` delta into a per-chunk / per-block map
    /// without allocating `basis.to_string()` once the basis key exists.
    #[inline]
    pub(super) fn record_movement(
        movements: &mut HashMap<String, ReserveMovement>,
        basis: &str,
        delta: ReserveMovement,
    ) {
        if let Some(m) = movements.get_mut(basis) {
            Self::merge_reserve_movement(m, delta);
        } else {
            movements.insert(basis.to_string(), delta);
        }
    }

    /// Check out `block_id`'s [`BlockCarryStore`] once for the block-month,
    /// initializing per-policy variable-basis prefix-sum offsets on first use
    /// and returning it to `self.carry` automatically via [`BlockCarryGuard`] on drop.
    pub(super) fn checkout_block_carry<'g>(
        &'g self,
        block_id: &str,
        policies: &[PolicyStateEntry],
        inner_loop_configs: &HashMap<String, InnerLoopConfig<'_>>,
    ) -> BlockCarryGuard<'g> {
        let mut store = self
            .scenario_state()
            .carry
            .lock()
            .ok()
            .and_then(|mut map| map.remove(block_id))
            .unwrap_or_default();
        store.ensure_layout(policies, inner_loop_configs);
        BlockCarryGuard {
            orch: self,
            block_id: block_id.to_string(),
            store: Some(store),
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn carry_after_firing(
        &self,
        policy_id: &str,
        basis: &str,
        alm_month: u32,
        fractional_months: f64,
        reserve: f64,
        adjusted: f64,
        inforce: f64,
        path: Option<CarryPath>,
        monthly_rate: f64,
        model_tier: actuarial_math::gpvad::ReserveModelTier,
        slot: &mut Option<CarryEntry>,
        movements: &mut HashMap<String, ReserveMovement>,
    ) {
        let (r_prev, inf_prev, r_path) = match slot.as_ref() {
            Some(e) => (
                e.last_r,
                e.last_inforce,
                e.path
                    .as_ref()
                    .and_then(|p| p.at(alm_month.saturating_sub(e.fired_at)))
                    .map(|r| {
                        adjust_reserve_to_valuation_date(r, e.monthly_rate, fractional_months)
                    }),
            ),
            None => (0.0, 0.0, None),
        };
        let release = r_prev * (inforce - inf_prev);
        let (accrual, true_up) = match r_path {
            Some(rp) => ((rp - r_prev) * inforce, (adjusted - rp) * inforce),
            None => ((adjusted - r_prev) * inforce, 0.0),
        };
        *slot = Some(CarryEntry {
            fired_at: alm_month,
            path,
            r_fired: reserve,
            monthly_rate,
            last_r: adjusted,
            last_inforce: inforce,
            model_tier,
        });
        Self::record_movement(
            movements,
            basis,
            ReserveMovement {
                release,
                accrual,
                true_up,
                fired: 1,
                carried: 0,
                carried_flat: 0,
                model_tier,
            },
        );
        self.record_reserve_provenance(
            policy_id,
            alm_month,
            basis,
            PolicyReserveProvenance {
                reserve: adjusted * inforce,
                source: ReserveSource::Fired,
                release,
                accrual,
                true_up,
            },
        );
    }

    /// `spec/reserve-carry-path` §3.3 — a month with no firing for this
    /// policy: each basis's path value × the policy's actual in force, with
    /// the movement split. A basis with no path yet (never fired, or past
    /// the path's end) contributes nothing, as today.
    #[cfg(test)]
    pub(super) fn carried_reserves(
        &self,
        entry: &PolicyStateEntry,
        inner_config: &InnerLoopConfig<'_>,
        alm_month: u32,
        fractional_months: f64,
        policy_slots: &mut [Option<CarryEntry>],
        movements: &mut HashMap<String, ReserveMovement>,
    ) -> HashMap<String, f64> {
        let mut out = HashMap::with_capacity(inner_config.valuations.len());
        self.carried_reserves_into(
            entry,
            inner_config,
            alm_month,
            fractional_months,
            policy_slots,
            movements,
            &mut out,
        );
        out
    }

    pub(super) fn carried_reserves_accumulate(
        &self,
        entry: &PolicyStateEntry,
        inner_config: &InnerLoopConfig<'_>,
        alm_month: u32,
        fractional_months: f64,
        policy_slots: &mut [Option<CarryEntry>],
        mut on_basis: impl FnMut(
            usize,
            &str,
            f64,
            ReserveMovement,
            u32,
            bool,
            actuarial_math::gpvad::ReserveModelTier,
        ),
    ) {
        let inforce = entry.state.inforce;
        for (basis_idx, valuation) in inner_config.valuations.iter().enumerate() {
            let Some(e) = policy_slots.get_mut(basis_idx).and_then(Option::as_mut) else {
                continue;
            };
            // The valuation projection can end before the next firing while
            // the actual policy is still in force (a paid-up basis lapses a
            // thin fund, a cap on `max_months`). A fresh firing would still
            // strike a reserve from the actual state, so the best figure
            // without one is the last the path had, held flat, and the
            // provenance says so.
            let k = alm_month.saturating_sub(e.fired_at);
            let (r_k, held) = match e.path.as_ref().and_then(|p| p.at(k)) {
                Some(r) => (r, false),
                None => (
                    e.path.as_ref().and_then(|p| p.last()).unwrap_or(e.r_fired),
                    true,
                ),
            };
            let adjusted = adjust_reserve_to_valuation_date(r_k, e.monthly_rate, fractional_months);
            let release = e.last_r * (inforce - e.last_inforce);
            let accrual = (adjusted - e.last_r) * inforce;
            let flat = held || e.path.as_ref().is_some_and(|p| p.kind == CarryKind::Flat);
            let fired_at = e.fired_at;
            let model_tier = e.model_tier;
            e.last_r = adjusted;
            e.last_inforce = inforce;
            let amount = adjusted * inforce;
            let mv = ReserveMovement {
                release,
                accrual,
                true_up: 0.0,
                fired: 0,
                carried: usize::from(!flat),
                carried_flat: usize::from(flat),
                model_tier,
            };
            self.record_reserve_provenance(
                &entry.policy_id,
                alm_month,
                &valuation.basis_name,
                PolicyReserveProvenance {
                    reserve: amount,
                    source: if flat {
                        ReserveSource::CarriedFlat
                    } else {
                        ReserveSource::Carried
                    },
                    release,
                    accrual,
                    true_up: 0.0,
                },
            );
            on_basis(
                basis_idx,
                &valuation.basis_name,
                amount,
                mv,
                fired_at,
                flat,
                model_tier,
            );
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(super) fn carried_reserves_into(
        &self,
        entry: &PolicyStateEntry,
        inner_config: &InnerLoopConfig<'_>,
        alm_month: u32,
        fractional_months: f64,
        policy_slots: &mut [Option<CarryEntry>],
        movements: &mut HashMap<String, ReserveMovement>,
        out: &mut HashMap<String, f64>,
    ) {
        self.carried_reserves_accumulate(
            entry,
            inner_config,
            alm_month,
            fractional_months,
            policy_slots,
            |_, basis, amount, mv, _, _, _| {
                if let Some(slot) = out.get_mut(basis) {
                    *slot += amount;
                } else {
                    out.insert(basis.to_string(), amount);
                }
                Self::record_movement(movements, basis, mv);
            },
        );
    }

    /// A policy that has left the block releases what it last carried
    /// (FR-8), calling `on_release` for each released basis.
    pub(super) fn carry_exit_accumulate(
        &self,
        entry: &PolicyStateEntry,
        inner_config: &InnerLoopConfig<'_>,
        alm_month: u32,
        policy_slots: &mut [Option<CarryEntry>],
        mut on_release: impl FnMut(usize, &str, ReserveMovement),
    ) -> bool {
        let mut released = false;
        for (basis_idx, valuation) in inner_config.valuations.iter().enumerate() {
            let Some(e) = policy_slots.get_mut(basis_idx).and_then(Option::as_mut) else {
                continue;
            };
            if e.last_inforce <= 0.0 {
                continue;
            }
            released = true;
            let release = -e.last_r * e.last_inforce;
            e.last_inforce = 0.0;
            let mv = ReserveMovement {
                release,
                model_tier: e.model_tier,
                ..Default::default()
            };
            self.record_reserve_provenance(
                &entry.policy_id,
                alm_month,
                &valuation.basis_name,
                PolicyReserveProvenance {
                    reserve: 0.0,
                    source: ReserveSource::Released,
                    release,
                    accrual: 0.0,
                    true_up: 0.0,
                },
            );
            on_release(basis_idx, &valuation.basis_name, mv);
        }
        released
    }

    /// A policy that has left the block releases what it last carried
    /// (FR-8), so the movement split still sums to the change in reserve.
    pub(super) fn carry_exit(
        &self,
        entry: &PolicyStateEntry,
        inner_config: &InnerLoopConfig<'_>,
        alm_month: u32,
        policy_slots: &mut [Option<CarryEntry>],
        movements: &mut HashMap<String, ReserveMovement>,
    ) -> bool {
        self.carry_exit_accumulate(
            entry,
            inner_config,
            alm_month,
            policy_slots,
            |_, basis, mv| Self::record_movement(movements, basis, mv),
        )
    }

    /// A derived basis (a tax multiple, a floored copy) moves with the
    /// computed basis it reads: its movement is the parent's, scaled to the
    /// derived total, with the parent's provenance. A formula reading more
    /// than one computed basis, or a parent with no movement record, gets
    /// none and its rows read `struck`.
    pub(super) fn add_derived_movements(
        &self,
        total_reserves: &HashMap<String, f64>,
        movements: &mut HashMap<String, ReserveMovement>,
    ) {
        for def in &self.derived_reserves {
            let [parent] = def.reserve_sources()[..] else {
                continue;
            };
            let (Some(&parent_total), Some(&derived_total)) =
                (total_reserves.get(parent), total_reserves.get(&def.name))
            else {
                continue;
            };
            let Some(pm) = movements.get(parent) else {
                continue;
            };
            if parent_total == 0.0 {
                continue;
            }
            let k = derived_total / parent_total;
            let scaled = ReserveMovement {
                release: pm.release * k,
                accrual: pm.accrual * k,
                true_up: pm.true_up * k,
                fired: pm.fired,
                carried: pm.carried,
                carried_flat: pm.carried_flat,
                model_tier: pm.model_tier,
            };
            movements.insert(def.name.clone(), scaled);
        }
    }
}
