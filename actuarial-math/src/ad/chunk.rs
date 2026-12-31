//! Shared 3-lane (`vec4<f32>` / `Dual<f64, 3>`) forward-mode AD chunking
//! convention (`spec/ad-chunking-and-ul-greeks` REQ-001..REQ-004, REQ-010..REQ-011).
//!
//! GPU reserve kernels pack `[primal, t₀, t₁, t₂]` into one native 16-byte
//! `vec4<f32>` (`GPU_DUAL_LANES = 3`). Callers may request an arbitrary set of
//! $M$ first-order sensitivities; [`AdChunkPlan`] validates uniqueness,
//! separates zero-dispatch host-only sensitivities, chunks device sensitivities
//! into $\lceil M_{\text{dev}} / 3 \rceil$ dispatches, enforces unconditional
//! production cross-chunk primal invariance, and assembles outputs strictly by
//! explicit key into a [`BTreeMap`] (never positional zip).

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::hash::Hash;

use serde::{Deserialize, Serialize};

/// Number of directional tangent lanes carried alongside the primal scalar in
/// one `vec4<f32>` GPU dispatch (`[primal, t₀, t₁, t₂]`) or `Dual<f64, 3>` CPU pass.
pub const GPU_DUAL_LANES: usize = 3;

/// How a Greeks-enabled run handles a block whose reported reserve is evaluated
/// on `ReserveModelTier::FullEngine` rather than `SimplifiedKernel`
/// (`spec/ad-chunking-and-ul-greeks` REQ-011).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FullEngineGreeksPolicy {
    /// Fail loudly rather than silently reporting sensitivities from a
    /// different model tier than the block's reported reserve.
    #[default]
    Refuse,
    /// Compute sensitivities via central-FD bumping directly on `FullEngine`
    /// so `greeks_model_tier == reserve_model_tier == FullEngine`.
    BumpFullEngine,
    /// Opt-in proxy: evaluate AD Greeks on `SimplifiedKernel` alongside a
    /// `FullEngine` reserve while recording a `Severity::Warning`
    /// `KernelFallback` diagnostic counted in `RunManifest.degradation_counts`.
    SimplifiedKernelProxy,
}

/// Numerical method that produced a block's reported sensitivities
/// (`spec/ad-chunking-and-ul-greeks` REQ-010).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GreeksMethod {
    /// Forward-mode pathwise automatic differentiation.
    #[default]
    AdForward,
    /// Central finite-difference bump-and-revalue fallback (e.g., triggered by
    /// a detected payoff discontinuity or curve-coupled UL fallback).
    BumpAndRevalueFallback,
    /// Central finite-difference bumping directly on `FullEngine`.
    FullEngineBump,
}

/// Deterministic, commutative, associative worst-method provenance merge across
/// subgroups, blocks, and scenarios.
///
/// Precedence (most degraded wins): `BumpAndRevalueFallback > FullEngineBump > AdForward`,
/// ensuring a run where any block fell back to bump-and-revalue can never report
/// `AdForward` regardless of `HashMap` iteration order.
#[inline]
pub fn merge_greeks_method(a: GreeksMethod, b: GreeksMethod) -> GreeksMethod {
    const fn rank(m: GreeksMethod) -> u8 {
        match m {
            GreeksMethod::AdForward => 0,
            GreeksMethod::FullEngineBump => 1,
            GreeksMethod::BumpAndRevalueFallback => 2,
        }
    }
    if rank(b) > rank(a) { b } else { a }
}

/// Deterministic, commutative, associative worst-tier provenance merge for
/// `(reserve_model_tier, greeks_model_tier)` across subgroups, blocks, and scenarios.
///
/// Precedence (highest audit risk wins):
/// 1. `(FullEngine, SimplifiedKernel)` — proxy tier mismatch (surfaces whenever any
///    block used a simplified-kernel proxy alongside a `FullEngine` reserve).
/// 2. `(FullEngine, FullEngine)` — `FullEngine` reserve & Greeks.
/// 3. `(SimplifiedKernel, FullEngine)` — mismatched reverse pair.
/// 4. `(SimplifiedKernel, SimplifiedKernel)` — homogeneous simplified kernel.
#[inline]
pub fn merge_greeks_model_tiers(
    a: (
        crate::gpvad::ReserveModelTier,
        crate::gpvad::ReserveModelTier,
    ),
    b: (
        crate::gpvad::ReserveModelTier,
        crate::gpvad::ReserveModelTier,
    ),
) -> (
    crate::gpvad::ReserveModelTier,
    crate::gpvad::ReserveModelTier,
) {
    use crate::gpvad::ReserveModelTier;
    const fn rank(pair: (ReserveModelTier, ReserveModelTier)) -> u8 {
        match pair {
            (ReserveModelTier::SimplifiedKernel, ReserveModelTier::SimplifiedKernel) => 0,
            (ReserveModelTier::SimplifiedKernel, ReserveModelTier::FullEngine) => 1,
            (ReserveModelTier::FullEngine, ReserveModelTier::FullEngine) => 2,
            (ReserveModelTier::FullEngine, ReserveModelTier::SimplifiedKernel) => 3,
        }
    }
    if rank(b) > rank(a) { b } else { a }
}

/// One 3-lane device dispatch slice inside an [`AdChunkPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdChunk<K> {
    /// Zero-based chunk index (`0..chunks.len()`).
    pub chunk_index: usize,
    /// Explicit sensitivity key bound to each tangent lane (`y`, `z`, `w`).
    pub slots: [Option<K>; GPU_DUAL_LANES],
    /// Number of populated lanes in `slots` (`1..=GPU_DUAL_LANES`).
    pub active_lanes: usize,
    /// `true` on chunk `0` (supplies the authoritative primal); `false` on
    /// chunks `>= 1` (which verify primal invariance against chunk `0`).
    pub captures_primal: bool,
}

impl<K: Copy> AdChunk<K> {
    /// Iterate `(lane_index, key)` pairs for every populated tangent lane.
    pub fn lane_keys(&self) -> impl Iterator<Item = (usize, K)> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(i, opt)| opt.map(|k| (i, k)))
    }
}

/// Deterministic chunking plan partitioning an arbitrary caller-requested
/// sensitivity list into zero-dispatch host-only sensitivities and
/// $\lceil M_{\text{dev}} / 3 \rceil$ 3-lane device chunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdChunkPlan<K> {
    host_only: Vec<K>,
    chunks: Vec<AdChunk<K>>,
    device_count: usize,
}

impl<K: Copy + Eq + Ord + Hash + fmt::Debug> AdChunkPlan<K> {
    /// Build a chunk plan from `keys`, rejecting any duplicate key loudly
    /// (`REQ-001`) and partitioning keys where `is_host_only(k)` is `true`
    /// out of device dispatches.
    pub fn new<F>(keys: &[K], is_host_only: F) -> Result<Self, String>
    where
        F: Fn(K) -> bool,
    {
        let mut seen = HashSet::with_capacity(keys.len());
        let mut host_only = Vec::new();
        let mut device = Vec::new();
        for &k in keys {
            if !seen.insert(k) {
                return Err(format!("duplicate sensitivity key in AD chunk plan: {k:?}"));
            }
            if is_host_only(k) {
                host_only.push(k);
            } else {
                device.push(k);
            }
        }
        let device_count = device.len();
        let chunks = device
            .chunks(GPU_DUAL_LANES)
            .enumerate()
            .map(|(chunk_index, slice)| {
                let mut slots = [None; GPU_DUAL_LANES];
                for (lane, &k) in slice.iter().enumerate() {
                    slots[lane] = Some(k);
                }
                AdChunk {
                    chunk_index,
                    slots,
                    active_lanes: slice.len(),
                    captures_primal: chunk_index == 0,
                }
            })
            .collect();
        Ok(Self {
            host_only,
            chunks,
            device_count,
        })
    }

    /// Sensitivities evaluated on host from primal outputs (`0` extra device passes).
    pub fn host_only(&self) -> &[K] {
        &self.host_only
    }

    /// Ordered 3-lane device dispatch chunks.
    pub fn chunks(&self) -> &[AdChunk<K>] {
        &self.chunks
    }

    /// Total number of device-evaluated sensitivities across all chunks.
    pub fn device_count(&self) -> usize {
        self.device_count
    }

    /// Total requested sensitivities (`host_only.len() + device_count()`).
    pub fn total_count(&self) -> usize {
        self.host_only.len() + self.device_count
    }

    /// `true` when no sensitivities (neither host-only nor device) were requested.
    pub fn is_empty(&self) -> bool {
        self.total_count() == 0
    }
}

/// Unconditional production check that chunk `c >= 1` reproduces chunk `0`'s
/// primal within `(rel_tol, abs_floor)` (`REQ-002`).
///
/// Passing `rel_tol == 0.0 && abs_floor == 0.0` enforces exact equality
/// (`base_primal == chunk_primal`) while rejecting any `NaN` or `±Inf`.
pub fn verify_chunk_primal_invariance(
    chunk_index: usize,
    base_primal: f64,
    chunk_primal: f64,
    rel_tol: f64,
    abs_floor: f64,
) -> Result<(), String> {
    if !base_primal.is_finite() || !chunk_primal.is_finite() {
        return Err(format!(
            "AD chunk {chunk_index}: non-finite primal (chunk0={base_primal}, chunk{chunk_index}={chunk_primal})"
        ));
    }
    let diff = (chunk_primal - base_primal).abs();
    let scale = base_primal.abs().max(chunk_primal.abs());
    let bound = rel_tol * scale + abs_floor;
    if diff > bound {
        return Err(format!(
            "AD chunk {chunk_index}: primal diverged from chunk 0 ({chunk_primal} vs {base_primal}, diff={diff:.3e} > bound={bound:.3e})"
        ));
    }
    Ok(())
}

/// Key-indexed accumulator merging multi-chunk AD outputs while enforcing
/// production cross-chunk primal invariance and complete key coverage.
pub struct AdChunkAccumulator<'a, K, T> {
    plan: &'a AdChunkPlan<K>,
    authoritative_primal: Option<f64>,
    recorded_chunks: HashSet<usize>,
    values: BTreeMap<K, T>,
}

impl<'a, K: Copy + Eq + Ord + Hash + fmt::Debug, T> AdChunkAccumulator<'a, K, T> {
    /// Create a fresh accumulator bound to `plan`.
    pub fn new(plan: &'a AdChunkPlan<K>) -> Self {
        Self {
            plan,
            authoritative_primal: None,
            recorded_chunks: HashSet::with_capacity(plan.chunks().len()),
            values: BTreeMap::new(),
        }
    }

    /// Record one chunk's primal and 3-lane outputs, enforcing unconditional
    /// production primal invariance against chunk `0` and explicit key matching.
    pub fn record_chunk(
        &mut self,
        chunk: &AdChunk<K>,
        primal: f64,
        lane_values: [Option<T>; GPU_DUAL_LANES],
        rel_tol: f64,
        abs_floor: f64,
    ) -> Result<(), String> {
        if !primal.is_finite() {
            return Err(format!(
                "AD chunk {}: non-finite primal {primal}",
                chunk.chunk_index
            ));
        }
        if !self.recorded_chunks.insert(chunk.chunk_index) {
            return Err(format!(
                "AD chunk {} recorded more than once",
                chunk.chunk_index
            ));
        }
        if chunk.captures_primal {
            self.authoritative_primal = Some(primal);
        } else {
            let base = self.authoritative_primal.ok_or_else(|| {
                format!(
                    "AD chunk {} recorded before chunk 0 captured authoritative primal",
                    chunk.chunk_index
                )
            })?;
            verify_chunk_primal_invariance(chunk.chunk_index, base, primal, rel_tol, abs_floor)?;
        }

        for (lane, maybe_val) in lane_values.into_iter().enumerate() {
            match (chunk.slots[lane], maybe_val) {
                (Some(key), Some(val)) => {
                    if self.values.insert(key, val).is_some() {
                        return Err(format!("AD chunk assembly duplicate key: {key:?}"));
                    }
                }
                (Some(key), None) => {
                    return Err(format!(
                        "AD chunk {} missing output for active lane {lane} ({key:?})",
                        chunk.chunk_index
                    ));
                }
                (None, Some(_)) => {
                    return Err(format!(
                        "AD chunk {} received unexpected output on inactive lane {lane}",
                        chunk.chunk_index
                    ));
                }
                (None, None) => {}
            }
        }
        Ok(())
    }

    /// Record a host-only sensitivity value by explicit key.
    pub fn record_host_only(&mut self, key: K, value: T) -> Result<(), String> {
        if !self.plan.host_only().contains(&key) {
            return Err(format!("key {key:?} is not in AdChunkPlan::host_only list"));
        }
        if self.values.insert(key, value).is_some() {
            return Err(format!("duplicate host-only AD key: {key:?}"));
        }
        Ok(())
    }

    /// Finalize assembly, verifying every chunk and every planned sensitivity
    /// key was populated.
    pub fn finish(self) -> Result<(Option<f64>, BTreeMap<K, T>), String> {
        if self.recorded_chunks.len() != self.plan.chunks().len() {
            return Err(format!(
                "incomplete AD chunk assembly: recorded {} of {} chunks",
                self.recorded_chunks.len(),
                self.plan.chunks().len()
            ));
        }
        if self.values.len() != self.plan.total_count() {
            return Err(format!(
                "incomplete AD sensitivity assembly: recorded {} of {} keys",
                self.values.len(),
                self.plan.total_count()
            ));
        }
        Ok((self.authoritative_primal, self.values))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    enum TestKey {
        HostDiscRho,
        AlRho,
        Spread,
        Mortality,
        Lapse,
        Coi,
        Expense,
        Krd3m,
    }

    #[test]
    fn chunk_plan_handles_zero_through_seven_device_keys_and_host_partition() {
        let empty = AdChunkPlan::<TestKey>::new(&[], |_| false).unwrap();
        assert!(empty.is_empty());
        assert_eq!(empty.chunks().len(), 0);

        let all_device = [
            TestKey::AlRho,
            TestKey::Spread,
            TestKey::Mortality,
            TestKey::Lapse,
            TestKey::Coi,
            TestKey::Expense,
            TestKey::Krd3m,
        ];
        for (n, expected_chunks) in [(1, 1), (3, 1), (4, 2), (6, 2), (7, 3)] {
            let plan = AdChunkPlan::new(&all_device[..n], |_| false).unwrap();
            assert_eq!(plan.device_count(), n);
            assert_eq!(plan.chunks().len(), expected_chunks);
            assert!(plan.chunks()[0].captures_primal);
            for c in &plan.chunks()[1..] {
                assert!(!c.captures_primal);
            }
            let flattened: Vec<TestKey> = plan
                .chunks()
                .iter()
                .flat_map(|c| c.lane_keys().map(|(_, k)| k))
                .collect();
            assert_eq!(flattened, all_device[..n]);
        }

        // Host-only sensitivity is partitioned out of device chunks.
        let mixed = [
            TestKey::HostDiscRho,
            TestKey::AlRho,
            TestKey::Mortality,
            TestKey::Lapse,
            TestKey::Coi,
        ];
        let plan = AdChunkPlan::new(&mixed, |k| k == TestKey::HostDiscRho).unwrap();
        assert_eq!(plan.host_only(), &[TestKey::HostDiscRho]);
        assert_eq!(plan.device_count(), 4);
        assert_eq!(plan.chunks().len(), 2);
        assert_eq!(plan.chunks()[0].active_lanes, 3);
        assert_eq!(plan.chunks()[1].active_lanes, 1);
    }

    #[test]
    fn chunk_plan_rejects_duplicate_keys_loudly() {
        let err = AdChunkPlan::new(
            &[TestKey::AlRho, TestKey::Mortality, TestKey::AlRho],
            |_| false,
        )
        .expect_err("duplicate keys must be rejected");
        assert!(err.contains("duplicate sensitivity key"), "{err}");

        let err_host = AdChunkPlan::new(&[TestKey::HostDiscRho, TestKey::HostDiscRho], |k| {
            k == TestKey::HostDiscRho
        })
        .expect_err("duplicate host-only keys must be rejected");
        assert!(err_host.contains("duplicate sensitivity key"), "{err_host}");
    }

    #[test]
    fn accumulator_assembles_by_key_and_enforces_production_primal_invariance() {
        let keys = [
            TestKey::HostDiscRho,
            TestKey::AlRho,
            TestKey::Mortality,
            TestKey::Lapse,
            TestKey::Coi,
        ];
        let plan = AdChunkPlan::new(&keys, |k| k == TestKey::HostDiscRho).unwrap();
        let mut acc = AdChunkAccumulator::new(&plan);
        acc.record_chunk(
            &plan.chunks()[0],
            1_000.0,
            [Some(-10.0), Some(2.5), Some(-1.2)],
            0.0,
            0.0,
        )
        .unwrap();
        acc.record_chunk(
            &plan.chunks()[1],
            1_000.0,
            [Some(0.75), None, None],
            0.0,
            0.0,
        )
        .unwrap();
        acc.record_host_only(TestKey::HostDiscRho, -8.0).unwrap();
        let (primal, map) = acc.finish().unwrap();
        assert_eq!(primal, Some(1_000.0));
        assert_eq!(map[&TestKey::HostDiscRho], -8.0);
        assert_eq!(map[&TestKey::AlRho], -10.0);
        assert_eq!(map[&TestKey::Mortality], 2.5);
        assert_eq!(map[&TestKey::Lapse], -1.2);
        assert_eq!(map[&TestKey::Coi], 0.75);

        // Divergent chunk 1 primal must fail loudly in production.
        let mut bad = AdChunkAccumulator::new(&plan);
        bad.record_chunk(
            &plan.chunks()[0],
            1_000.0,
            [Some(-10.0), Some(2.5), Some(-1.2)],
            1e-6,
            1e-4,
        )
        .unwrap();
        let err = bad
            .record_chunk(
                &plan.chunks()[1],
                1_001.0,
                [Some(0.75), None, None],
                1e-6,
                1e-4,
            )
            .expect_err("primal divergence across chunks must error");
        assert!(err.contains("primal diverged from chunk 0"), "{err}");

        // Non-finite primal must fail loudly.
        let err_nan = verify_chunk_primal_invariance(1, 100.0, f64::NAN, 1e-6, 1e-4)
            .expect_err("NaN primal must error");
        assert!(err_nan.contains("non-finite primal"), "{err_nan}");
    }

    #[test]
    fn policy_and_method_enums_serialize_snake_case() {
        assert_eq!(
            serde_json::to_string(&FullEngineGreeksPolicy::SimplifiedKernelProxy).unwrap(),
            "\"simplified_kernel_proxy\""
        );
        assert_eq!(
            serde_json::to_string(&GreeksMethod::BumpAndRevalueFallback).unwrap(),
            "\"bump_and_revalue_fallback\""
        );
    }
}
