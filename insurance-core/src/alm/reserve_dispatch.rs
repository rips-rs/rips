//! Pluggable reserve computation dispatch.
//!
//! The ALM orchestrator submits reserve work via a `ReserveDispatcher`
//! that handles partitioning, execution, and result collection. The same
//! interface works whether the computation runs locally (Rayon + GPU),
//! on remote workers, or a hybrid of both.
//!
//! ```text
//! ALM Phase 5 (stochastic bases with remote_workers configured):
//!   orchestrator → dispatcher.dispatch(batches) → results
//!                   ↓ (local)          ↓ (remote)
//!               Rayon + wgpu      rips-engine serve-worker
//!                   ↓                  ↓
//!              merge results ← ← ← results
//! ```
//!
//! Dispatched reserves use the **simplified A/L model** (the PR-3-validated
//! GPU arithmetic: corridor DB, qx×NAR COI, expense rate, fused net-CF
//! reserve) — NOT the recipe-aware inner loop, which needs full assumption
//! context and always runs in-orchestrator. The fidelity trade is the
//! point: this is the workload the GPU fleet accelerates.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use actuarial_math::gpu::al_rate_paths::generate_al_credited_rate_paths_month_major;
use actuarial_math::gpu::{
    AggregateReservePaths, AlRatePathConfig, AuxTableRefs, AuxTableSet, GpuCellTableInput,
    GpuInnerLoopConfig, GpuNcfResult, GpuPolicyInput, GpuReserveResult, KernelId, KernelRegistry,
    PairProjectionParams, UL_SCHEMA_FINGERPRINT, UlBlockGreeks, UlGreeksConfig, UlGreeksRateSource,
    UlPolicyInputF64, aggregate_reserve_from_ncf, allocate_by_account_value,
    precompute_discount_factors, project_pair_reserve_f64, run_aggregate_ncf_cpu_f64_multi_cell,
    run_aggregate_reserve_cpu_f64, run_ul_greeks_cpu_multi_cell, vm20_sr_discount_table,
};
use actuarial_math::gpvad::{AggregateReserveProvenance, DiscountPathSource, StartingAssets};

/// Projection parameters shared by every policy in a batch. Serialized with
/// the batch so remote workers reproduce the coordinator's arithmetic.
/// Defaults mirror `GpuInnerLoopConfig::default()`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchProjectionParams {
    /// Maximum projection months.
    pub max_months: u32,
    /// Annual discount rate for PV calculations.
    pub discount_rate_annual: f64,
    /// Flat annual credited rate for the DETERMINISTIC path (the stochastic
    /// path derives credited rates from the A/L asset context per scenario).
    pub credited_rate_annual: f64,
    /// Death benefit corridor factor.
    pub corridor_factor: f64,
    /// Monthly expense charge as a fraction of AV.
    pub expense_rate_monthly: f64,
    /// CTE level for stochastic aggregation (0.70 = CTE70).
    pub cte_level: f64,
    /// Monthly discount rate applied to death benefit in NAAR (`DB / (1 + r) - AV`).
    #[serde(default)]
    pub coi_discount_rate_monthly: f64,
}

impl Default for BatchProjectionParams {
    fn default() -> Self {
        Self {
            max_months: 600,
            discount_rate_annual: 0.045,
            credited_rate_annual: 0.04,
            corridor_factor: 1.0,
            expense_rate_monthly: 0.001,
            cte_level: 0.70,
            coi_discount_rate_monthly: 0.0,
        }
    }
}

/// Per-cell assumption tables carried inside a single whole-block
/// [`ReserveBatch`] when policies in the block span heterogeneous
/// `(product_key, gender, smoker)` assumption cells.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BatchAssumptionCell {
    /// Cell identifier (e.g. `product_key`).
    #[serde(default)]
    pub cell_key: String,
    /// Monthly qx by attained age month (1440 entries, ages 0–120). Empty ⇒
    /// batch-level mortality table.
    #[serde(default)]
    pub mortality_table: Vec<f32>,
    /// Auxiliary lookup tables generated from `actuarial_math::gpu::schema`.
    #[serde(flatten)]
    pub aux: AuxTableSet,
    /// Monthly discount rate applied to DB in NAAR for this cell.
    #[serde(default)]
    pub coi_discount_rate_monthly: f64,
    /// Monthly percent-of-AV expense rate for this cell (prevents cross-product
    /// contamination from batch-level `params.expense_rate_monthly`).
    #[serde(default)]
    pub expense_rate_monthly: f64,
}

/// Wire protocol version for [`ReserveBatch`] / [`BatchResult`].
///
/// - Version `0`/`1`: pre-Wave-3 simplified model (7 policy fields, no
///   surrender/corridor/COI tables).
/// - Version `2`: full 6-mechanics IR-generated kernel contract.
/// - Version `3`: per-cell `expense_rate_monthly` + 0-based `policy_month`
///   convention on `PolicySnapshot`.
/// - Version `4`: duration-indexed per-year charge schedules + annual anniversary
///   timing + `standard_ul_cycle()` BOP lapse order & NLG lapse suppression.
/// - Version `5`: modal premium interval (`premium_interval_months`) and basic
///   Minimum Monthly Premium NLG state (`basic_nlg_*`) on `PolicySnapshot`.
/// - Version `6`: `MultiplyBaseRate` NAAR-banded COI multiplier schedule
///   (`banded_coi_table`) on `ReserveBatch` / `BatchAssumptionCell`.
/// - Version `7`: content-addressed worker `TableSet` caching (`PUT /table-sets/{hash}`,
///   `ReserveBatch::table_set_id`) and compact little-endian binary wire framing
///   (`application/octet-stream`).
/// - Version `8`: `PremiumFunding` enhanced NLG (`nlg_schedule_table` + `nlg_*`
///   fields) and `Advance`/`Arrears` policy loan maintenance (`loan_*` fields).
/// - Version `9`: schema-generated canonical `UlPolicyInputF64` + `AuxTableSet`
///   binary codecs and mandatory [`UL_SCHEMA_FINGERPRINT`] validation on wire
///   payloads (Issue #423 Phase 1).
/// - Version `10`: multi-kernel [`KernelId`] + `schema_fingerprint` header
///   validation via [`KernelRegistry`] on `TableSet`, `ReserveBatch`, and
///   `BatchResult` (Issue #423 Phase 3).
///
/// Both the remote worker (`POST /reserve-batch`) and `RemoteDispatcher` reject
/// mismatches so an out-of-date worker can never silently compute the old model
/// under the same `model_tier` label.
pub const RESERVE_BATCH_PROTOCOL_VERSION: u32 = 10;

fn default_ul_schema_fingerprint() -> u64 {
    UL_SCHEMA_FINGERPRINT
}

/// Content-Type for binary [`TableSet`] / [`ReserveBatch`] HTTP payloads.
pub const CONTENT_TYPE_BINARY: &str = "application/octet-stream";
/// Response header returned with HTTP `404` when a worker lacks a referenced `table_set_id`.
pub const MISSING_TABLE_SET_HEADER: &str = "x-rips-missing-table-set";
/// 8-byte wire magic header for binary [`TableSet`] payloads.
pub const TABLE_SET_BINARY_MAGIC: &[u8; 8] = b"RIPS_TS\x01";
/// 8-byte wire magic header for binary [`ReserveBatch`] payloads.
pub const RESERVE_BATCH_BINARY_MAGIC: &[u8; 8] = b"RIPS_RB\x01";

/// Content-addressed static assumption table bundle cached once per run on the
/// coordinator and once per unique hash on remote workers via `PUT /table-sets/{hash}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableSet {
    /// Wire protocol version ([`RESERVE_BATCH_PROTOCOL_VERSION`]).
    #[serde(default)]
    pub protocol_version: u32,
    /// Target compiled kernel family in [`KernelRegistry`].
    #[serde(default)]
    pub kernel_id: KernelId,
    /// Schema + WGSL fingerprint for [`Self::kernel_id`].
    #[serde(default = "default_ul_schema_fingerprint")]
    pub schema_fingerprint: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mortality_table: Vec<f32>,
    /// Auxiliary lookup tables generated from `actuarial_math::gpu::schema`.
    #[serde(flatten)]
    pub aux: AuxTableSet,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumption_cells: Vec<BatchAssumptionCell>,
}

impl Default for TableSet {
    fn default() -> Self {
        Self {
            protocol_version: 0,
            kernel_id: KernelId::UlStandard,
            schema_fingerprint: UL_SCHEMA_FINGERPRINT,
            mortality_table: Vec::new(),
            aux: AuxTableSet::default(),
            assumption_cells: Vec::new(),
        }
    }
}

// ── Binary wire helpers ──────────────────────────────────────────────────────

fn write_u8(out: &mut Vec<u8>, v: u8) {
    out.push(v);
}

fn write_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_f64(out: &mut Vec<u8>, v: f64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn write_f32_vec(out: &mut Vec<u8>, slice: &[f32]) {
    write_u32(out, slice.len() as u32);
    for &v in slice {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

struct BinaryCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BinaryCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn read_exact(&mut self, len: usize) -> Result<&'a [u8], String> {
        if len > self.remaining() {
            return Err(format!(
                "truncated binary payload: need {len} bytes at offset {}, only {} remain",
                self.pos,
                self.remaining()
            ));
        }
        let slice = &self.bytes[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        Ok(self.read_exact(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let b: [u8; 4] = self.read_exact(4)?.try_into().expect("4 bytes");
        Ok(u32::from_le_bytes(b))
    }

    fn read_u64(&mut self) -> Result<u64, String> {
        let b: [u8; 8] = self.read_exact(8)?.try_into().expect("8 bytes");
        Ok(u64::from_le_bytes(b))
    }

    fn read_f32(&mut self) -> Result<f32, String> {
        let b: [u8; 4] = self.read_exact(4)?.try_into().expect("4 bytes");
        Ok(f32::from_le_bytes(b))
    }

    fn read_f64(&mut self) -> Result<f64, String> {
        let b: [u8; 8] = self.read_exact(8)?.try_into().expect("8 bytes");
        Ok(f64::from_le_bytes(b))
    }

    fn read_string(&mut self) -> Result<String, String> {
        let len = self.read_u32()? as usize;
        let slice = self.read_exact(len)?;
        std::str::from_utf8(slice)
            .map(str::to_string)
            .map_err(|e| format!("invalid UTF-8 string in binary payload: {e}"))
    }

    fn read_f32_vec(&mut self) -> Result<Vec<f32>, String> {
        let count = self.read_u32()? as usize;
        let byte_len = count
            .checked_mul(4)
            .ok_or_else(|| "f32 vector length overflow in binary payload".to_string())?;
        if byte_len > self.remaining() {
            return Err(format!(
                "f32 vector length {count} ({byte_len} bytes) exceeds remaining {} bytes",
                self.remaining()
            ));
        }
        let mut vec = Vec::with_capacity(count);
        for _ in 0..count {
            vec.push(self.read_f32()?);
        }
        Ok(vec)
    }

    fn finish(&self) -> Result<(), String> {
        if self.pos != self.bytes.len() {
            return Err(format!(
                "trailing {} bytes after binary payload",
                self.bytes.len() - self.pos
            ));
        }
        Ok(())
    }
}

fn write_assumption_cell(out: &mut Vec<u8>, cell: &BatchAssumptionCell) {
    let BatchAssumptionCell {
        cell_key,
        mortality_table,
        aux,
        coi_discount_rate_monthly,
        expense_rate_monthly,
    } = cell;
    write_str(out, cell_key);
    write_f64(out, *coi_discount_rate_monthly);
    write_f64(out, *expense_rate_monthly);
    write_f32_vec(out, mortality_table);
    aux.write_le(out);
}

fn read_assumption_cell(cur: &mut BinaryCursor<'_>) -> Result<BatchAssumptionCell, String> {
    let cell_key = cur.read_string()?;
    let coi_discount_rate_monthly = cur.read_f64()?;
    let expense_rate_monthly = cur.read_f64()?;
    let mortality_table = cur.read_f32_vec()?;
    let aux = AuxTableSet::read_le(cur.bytes, &mut cur.pos)?;
    Ok(BatchAssumptionCell {
        cell_key,
        mortality_table,
        aux,
        coi_discount_rate_monthly,
        expense_rate_monthly,
    })
}

impl TableSet {
    /// Returns `true` when neither batch-level mortality nor assumption cells are populated.
    pub fn is_empty(&self) -> bool {
        self.mortality_table.is_empty() && self.assumption_cells.is_empty()
    }

    /// Returns `true` if any policy cell lacks a mortality table.
    pub fn has_missing_mortality(&self) -> bool {
        if self.assumption_cells.is_empty() {
            self.mortality_table.is_empty()
        } else {
            self.assumption_cells
                .iter()
                .any(|c| c.mortality_table.is_empty() && self.mortality_table.is_empty())
        }
    }

    /// Approximate heap byte footprint of all lookup tables and cell strings.
    pub fn approx_bytes(&self) -> usize {
        let base =
            (self.mortality_table.len() + self.aux.total_f32_len()) * std::mem::size_of::<f32>();
        let cells: usize = self
            .assumption_cells
            .iter()
            .map(|c| {
                c.cell_key.len()
                    + (c.mortality_table.len() + c.aux.total_f32_len()) * std::mem::size_of::<f32>()
            })
            .sum();
        base + cells + std::mem::size_of::<Self>()
    }

    fn write_body(&self, out: &mut Vec<u8>) {
        let Self {
            protocol_version,
            kernel_id,
            schema_fingerprint,
            mortality_table,
            aux,
            assumption_cells,
        } = self;
        out.extend_from_slice(TABLE_SET_BINARY_MAGIC);
        write_u32(out, *protocol_version);
        write_u32(out, kernel_id.wire_tag());
        write_u64(out, *schema_fingerprint);
        write_f32_vec(out, mortality_table);
        aux.write_le(out);
        write_u32(out, assumption_cells.len() as u32);
        for cell in assumption_cells {
            write_assumption_cell(out, cell);
        }
    }

    fn read_from_cursor(cur: &mut BinaryCursor<'_>) -> Result<Self, String> {
        let magic = cur.read_exact(TABLE_SET_BINARY_MAGIC.len())?;
        if magic != TABLE_SET_BINARY_MAGIC {
            return Err("invalid TableSet binary magic header".to_string());
        }
        let protocol_version = cur.read_u32()?;
        if protocol_version != RESERVE_BATCH_PROTOCOL_VERSION {
            return Err(format!(
                "unsupported TableSet protocol_version {protocol_version} \
                 (expected {RESERVE_BATCH_PROTOCOL_VERSION})"
            ));
        }
        let kernel_id = KernelId::from_wire_tag(cur.read_u32()?)?;
        let schema_fingerprint = cur.read_u64()?;
        KernelRegistry::validate_wire_header(kernel_id, schema_fingerprint)?;
        let mortality_table = cur.read_f32_vec()?;
        let aux = AuxTableSet::read_le(cur.bytes, &mut cur.pos)?;
        let num_cells = cur.read_u32()? as usize;
        // Each BatchAssumptionCell serializes at least: str len + 2 f64 + mort len + aux mins.
        const MIN_CELL_BYTES: usize = 4 + 16 + 4 + AuxTableSet::MIN_BINARY_BYTES;
        if num_cells > cur.remaining() / MIN_CELL_BYTES {
            return Err(format!(
                "assumption_cells count {num_cells} exceeds remaining {} bytes",
                cur.remaining()
            ));
        }
        let mut assumption_cells = Vec::with_capacity(num_cells);
        for _ in 0..num_cells {
            assumption_cells.push(read_assumption_cell(cur)?);
        }
        Ok(Self {
            protocol_version,
            kernel_id,
            schema_fingerprint,
            mortality_table,
            aux,
            assumption_cells,
        })
    }

    /// Encode this `TableSet` in compact little-endian binary wire format.
    pub fn to_binary(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.approx_bytes() + 128);
        self.write_body(&mut out);
        out
    }

    /// Decode a `TableSet` from compact little-endian binary wire format.
    pub fn from_binary(bytes: &[u8]) -> Result<Self, String> {
        let mut cur = BinaryCursor::new(bytes);
        let ts = Self::read_from_cursor(&mut cur)?;
        cur.finish()?;
        Ok(ts)
    }

    /// Deterministic lowercase hex SHA-256 content hash over the binary encoding.
    pub fn content_hash(&self) -> String {
        actuarial_math::common::manifest::sha256_hex(&self.to_binary())
    }

    /// Encode once and return `(binary_bytes, sha256_hex)`.
    pub fn to_binary_and_hash(&self) -> (Vec<u8>, String) {
        let bytes = self.to_binary();
        let hash = actuarial_math::common::manifest::sha256_hex(&bytes);
        (bytes, hash)
    }
}

struct TableSetCacheInner {
    map: HashMap<String, (Arc<TableSet>, usize)>,
    order: VecDeque<String>,
    total_bytes: usize,
}

/// Bounded worker-side in-memory cache of uploaded [`TableSet`]s keyed by SHA-256 hash.
pub struct TableSetCache {
    max_entries: usize,
    max_bytes: usize,
    inner: Mutex<TableSetCacheInner>,
}

impl Default for TableSetCache {
    fn default() -> Self {
        Self::new(256, 256 * 1024 * 1024)
    }
}

impl TableSetCache {
    /// Construct a bounded cache holding at most `max_entries` entries and `max_bytes` total bytes.
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            max_bytes,
            inner: Mutex::new(TableSetCacheInner {
                map: HashMap::new(),
                order: VecDeque::new(),
                total_bytes: 0,
            }),
        }
    }

    /// Retrieve a cached `TableSet` by content hash.
    pub fn get(&self, hash: &str) -> Option<Arc<TableSet>> {
        let guard = self.inner.lock().ok()?;
        guard.map.get(hash).map(|(ts, _)| Arc::clone(ts))
    }

    /// Insert `table_set` under `hash`, evicting oldest entries if limits are exceeded.
    /// Returns `true` if newly inserted, `false` if already present.
    pub fn insert(&self, hash: String, table_set: Arc<TableSet>) -> bool {
        let mut guard = self.inner.lock().expect("TableSetCache lock poisoned");
        if guard.map.contains_key(&hash) {
            return false;
        }
        let bytes = table_set.approx_bytes();
        guard.map.insert(hash.clone(), (table_set, bytes));
        guard.order.push_back(hash);
        guard.total_bytes += bytes;

        while (guard.map.len() > self.max_entries || guard.total_bytes > self.max_bytes)
            && guard.map.len() > 1
        {
            let Some(oldest) = guard.order.pop_front() else {
                break;
            };
            if let Some((_, evicted_bytes)) = guard.map.remove(&oldest) {
                guard.total_bytes = guard.total_bytes.saturating_sub(evicted_bytes);
            }
        }
        true
    }

    /// Current number of cached `TableSet`s.
    pub fn len(&self) -> usize {
        self.inner.lock().map(|g| g.map.len()).unwrap_or(0)
    }

    /// Returns `true` when the cache holds no entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Current sum of approximate bytes across all cached `TableSet`s.
    pub fn total_bytes(&self) -> usize {
        self.inner.lock().map(|g| g.total_bytes).unwrap_or(0)
    }
}

/// A batch of reserve work to be computed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReserveBatch {
    /// Wire protocol version ([`RESERVE_BATCH_PROTOCOL_VERSION`]).
    #[serde(default)]
    pub protocol_version: u32,
    /// Target compiled kernel family in [`KernelRegistry`].
    #[serde(default)]
    pub kernel_id: KernelId,
    /// Schema + WGSL fingerprint for [`Self::kernel_id`].
    #[serde(default = "default_ul_schema_fingerprint")]
    pub schema_fingerprint: u64,
    /// Unique batch identifier.
    pub batch_id: String,
    /// Block this batch belongs to.
    pub block_id: String,
    /// ALM month at which reserves are being computed.
    pub alm_month: u32,
    /// Policy snapshots for reserve computation.
    pub policies: Vec<PolicySnapshot>,
    /// Whether this batch requires stochastic (GPU) computation.
    pub requires_stochastic: bool,
    /// Number of stochastic scenarios (0 for deterministic-only).
    pub num_scenarios: u32,
    /// Optional asset context for A/L inner-loop reserves.
    /// When present, the dispatcher generates credited rate paths from
    /// the roll-forward asset model before running the GPU liability shader.
    /// REQUIRED for stochastic batches — a stochastic batch without it is
    /// an error (no silent placeholder math).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_context: Option<AlAssetContext>,
    /// Projection parameters (discount, corridor, expense, CTE, horizon).
    #[serde(default)]
    pub params: BatchProjectionParams,
    /// Monthly qx by attained age month (1440 entries, ages 0–120). Empty ⇒
    /// the dispatcher checks [`Self::resolved_tables`] / `table_set_id` or reports missing mortality.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mortality_table: Vec<f32>,
    /// Auxiliary lookup tables generated from `actuarial_math::gpu::schema`.
    #[serde(flatten)]
    pub aux: AuxTableSet,
    /// Optional per-cell assumption tables indexed by
    /// [`PolicySnapshot::cell_index`]. Empty ⇒ all policies use batch-level
    /// tables (wire-compatible with legacy JSON).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assumption_cells: Vec<BatchAssumptionCell>,
    /// Content-addressed SHA-256 ID of a pre-uploaded [`TableSet`] on remote workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_set_id: Option<String>,
    /// Coordinator- or worker-hydrated shared `TableSet` (zero-clone in-memory fast path).
    #[serde(skip)]
    pub resolved_tables: Option<Arc<TableSet>>,
    /// Opt-in Universal Life forward-mode AD Greeks configuration
    /// (`spec/ad-chunking-and-ul-greeks` REQ-205). When enabled, the worker
    /// runs `KernelId::UlStandardGreeks` locally and returns compact
    /// `BatchResult.ul_greeks` instead of raw 4× NCF matrices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ul_greeks: Option<UlGreeksConfig>,
}

#[derive(Serialize, Deserialize)]
struct BinaryBatchHeader {
    batch_id: String,
    block_id: String,
    alm_month: u32,
    requires_stochastic: bool,
    num_scenarios: u32,
    asset_context: Option<AlAssetContext>,
    params: BatchProjectionParams,
    table_set_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ul_greeks: Option<UlGreeksConfig>,
}

fn write_policy_snapshot(out: &mut Vec<u8>, p: &PolicySnapshot) {
    let PolicySnapshot {
        policy_id,
        stochastic,
        cell_index,
        input,
    } = p;
    write_str(out, policy_id);
    write_u32(out, *cell_index as u32);
    write_u8(out, u8::from(*stochastic));
    input.write_le(out);
}

fn read_policy_snapshot(cur: &mut BinaryCursor<'_>) -> Result<PolicySnapshot, String> {
    let policy_id = cur.read_string()?;
    let cell_index = cur.read_u32()? as usize;
    let stochastic = (cur.read_u8()? & 1) != 0;
    let input = UlPolicyInputF64::read_le(cur.bytes, &mut cur.pos)?;
    Ok(PolicySnapshot {
        policy_id,
        stochastic,
        cell_index,
        input,
    })
}

impl ReserveBatch {
    /// Extract static assumption tables into a standalone [`TableSet`], returning
    /// `resolved_tables` directly when hydrated or materializing one from inline
    /// fields if present.
    pub fn extract_table_set(&self) -> Option<Arc<TableSet>> {
        if let Some(ref ts) = self.resolved_tables {
            return Some(Arc::clone(ts));
        }
        if self.mortality_table.is_empty() && self.assumption_cells.is_empty() {
            return None;
        }
        Some(Arc::new(TableSet {
            protocol_version: self.protocol_version,
            kernel_id: self.kernel_id,
            schema_fingerprint: self.schema_fingerprint,
            mortality_table: self.mortality_table.clone(),
            aux: self.aux.clone(),
            assumption_cells: self.assumption_cells.clone(),
        }))
    }

    /// Returns `true` when neither `resolved_tables` nor inline fields supply
    /// required mortality tables for every policy cell.
    pub fn has_missing_mortality(&self) -> bool {
        if let Some(ref ts) = self.resolved_tables {
            return ts.has_missing_mortality();
        }
        if self.assumption_cells.is_empty() {
            self.mortality_table.is_empty()
        } else {
            self.assumption_cells
                .iter()
                .any(|c| c.mortality_table.is_empty() && self.mortality_table.is_empty())
        }
    }

    fn encode_binary(
        &self,
        override_table_set_id: Option<&str>,
        inline_tables: Option<&TableSet>,
    ) -> Result<Vec<u8>, String> {
        let header = BinaryBatchHeader {
            batch_id: self.batch_id.clone(),
            block_id: self.block_id.clone(),
            alm_month: self.alm_month,
            requires_stochastic: self.requires_stochastic,
            num_scenarios: self.num_scenarios,
            asset_context: self.asset_context.clone(),
            params: self.params.clone(),
            table_set_id: override_table_set_id
                .map(str::to_string)
                .or_else(|| self.table_set_id.clone()),
            ul_greeks: self.ul_greeks.clone(),
        };
        let header_bytes =
            serde_json::to_vec(&header).map_err(|e| format!("encode binary batch header: {e}"))?;

        let est_policy_bytes = self.policies.len() * (UlPolicyInputF64::BINARY_BYTE_LEN + 24);
        let mut out = Vec::with_capacity(76 + header_bytes.len() + est_policy_bytes);
        out.extend_from_slice(RESERVE_BATCH_BINARY_MAGIC);
        write_u32(&mut out, self.protocol_version);
        write_u32(&mut out, self.kernel_id.wire_tag());
        write_u64(&mut out, self.schema_fingerprint);
        write_u32(&mut out, header_bytes.len() as u32);
        out.extend_from_slice(&header_bytes);

        if let Some(ts) = inline_tables {
            let ts_bytes = ts.to_binary();
            write_u8(&mut out, 1);
            write_u32(&mut out, ts_bytes.len() as u32);
            out.extend_from_slice(&ts_bytes);
        } else {
            write_u8(&mut out, 0);
        }

        write_u32(&mut out, self.policies.len() as u32);
        for p in &self.policies {
            write_policy_snapshot(&mut out, p);
        }
        Ok(out)
    }

    /// Encode this batch in compact binary wire format, optionally omitting inline
    /// static tables (for deduplicated dispatch after `PUT /table-sets/{hash}`).
    pub fn to_binary(&self, include_inline_tables: bool) -> Result<Vec<u8>, String> {
        let ts = if include_inline_tables {
            self.extract_table_set()
        } else {
            None
        };
        self.encode_binary(None, ts.as_deref())
    }

    /// Encode a lean binary payload carrying `table_set_id` with no inline tables
    /// and zero cloning of `self.policies`.
    pub fn to_binary_lean(&self, table_set_id: Option<&str>) -> Result<Vec<u8>, String> {
        self.encode_binary(table_set_id, None)
    }

    /// Decode a `ReserveBatch` from compact binary wire format.
    pub fn from_binary(bytes: &[u8]) -> Result<Self, String> {
        let mut cur = BinaryCursor::new(bytes);
        let magic = cur.read_exact(RESERVE_BATCH_BINARY_MAGIC.len())?;
        if magic != RESERVE_BATCH_BINARY_MAGIC {
            return Err("invalid ReserveBatch binary magic header".to_string());
        }
        let protocol_version = cur.read_u32()?;
        if protocol_version != RESERVE_BATCH_PROTOCOL_VERSION {
            return Err(format!(
                "unsupported protocol_version {protocol_version} \
                 (expected {RESERVE_BATCH_PROTOCOL_VERSION})"
            ));
        }
        let kernel_id = KernelId::from_wire_tag(cur.read_u32()?)?;
        let schema_fingerprint = cur.read_u64()?;
        KernelRegistry::validate_wire_header(kernel_id, schema_fingerprint)?;
        let header_len = cur.read_u32()? as usize;
        let header_slice = cur.read_exact(header_len)?;
        let header: BinaryBatchHeader = serde_json::from_slice(header_slice)
            .map_err(|e| format!("invalid ReserveBatch binary header JSON: {e}"))?;

        let has_inline = cur.read_u8()?;
        let inline_ts = match has_inline {
            0 => None,
            1 => {
                let ts_len = cur.read_u32()? as usize;
                let ts_slice = cur.read_exact(ts_len)?;
                Some(TableSet::from_binary(ts_slice)?)
            }
            other => {
                return Err(format!(
                    "invalid inline table marker {other} in ReserveBatch"
                ));
            }
        };

        let num_policies = cur.read_u32()? as usize;
        // Each PolicySnapshot requires at least: 4B id_len + 4B cell_index + 1B flags + input bytes.
        const MIN_POLICY_BYTES: usize = 4 + 4 + 1 + UlPolicyInputF64::BINARY_BYTE_LEN;
        if num_policies > cur.remaining() / MIN_POLICY_BYTES {
            return Err(format!(
                "policy count {num_policies} exceeds remaining {} bytes",
                cur.remaining()
            ));
        }
        let mut policies = Vec::with_capacity(num_policies);
        for _ in 0..num_policies {
            policies.push(read_policy_snapshot(&mut cur)?);
        }
        cur.finish()?;

        let (mortality_table, aux, assumption_cells) = match inline_ts {
            Some(ts) => (ts.mortality_table, ts.aux, ts.assumption_cells),
            None => (Vec::new(), AuxTableSet::default(), Vec::new()),
        };

        Ok(Self {
            protocol_version,
            kernel_id,
            schema_fingerprint,
            batch_id: header.batch_id,
            block_id: header.block_id,
            alm_month: header.alm_month,
            policies,
            requires_stochastic: header.requires_stochastic,
            num_scenarios: header.num_scenarios,
            asset_context: header.asset_context,
            params: header.params,
            mortality_table,
            aux,
            assumption_cells,
            table_set_id: header.table_set_id,
            resolved_tables: None,
            ul_greeks: header.ul_greeks,
        })
    }
}

/// Asset context for A/L stochastic reserve dispatch.
///
/// Carries the information needed by remote workers to run the
/// roll-forward asset model and generate credited rate paths.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlAssetContext {
    /// Simplified portfolio for roll-forward projection.
    pub portfolio: actuarial_math::gpu::RollForwardPortfolio,
    /// Credited rate strategy configuration.
    pub credited_rate_strategy: actuarial_math::gpu::CreditedRateStrategyType,
    /// Estimated monthly net liability cash flow.
    pub estimated_net_cash_flow: f64,
    /// Monthly decay factor for net cash flow.
    pub runoff_factor: f64,
    /// CIR factor values from the outer loop (seeds inner-loop scenarios).
    pub initial_factors: [f64; 3],
    /// Portfolio-level credit spread for reinvestment.
    pub credit_spread: f64,
    /// Scenario template for inner-loop generation. `initial_factors` above
    /// overrides the template's factors; the batch's `num_scenarios` and the
    /// params' `max_months` override the template's counts.
    pub scenario_template: actuarial_math::scenario::ScenarioConfig,
}

impl AlAssetContext {
    /// Build a valid roll-forward A/L asset context sized to a slice of
    /// policies for worker `--self-test` and distributed cluster benchmarks.
    pub fn synthetic_for_policies(policies: &[PolicySnapshot]) -> Self {
        let total_av: f64 = policies
            .iter()
            .map(|p| (p.input.account_value.max(0.0)) * p.input.weight.max(0.0))
            .sum();
        let total_par = (total_av * 0.95).max(50_000.0);
        let cash = (total_av * 0.05).max(2_500.0);
        Self {
            portfolio: actuarial_math::gpu::RollForwardPortfolio {
                total_par,
                weighted_avg_coupon: 0.045,
                weighted_avg_maturity: 120.0,
                cash,
                mbs_fraction: 0.0,
                cash_target_fraction: 0.02,
                credit_spread: 0.01,
            },
            credited_rate_strategy: actuarial_math::gpu::CreditedRateStrategyType::PriorMonthEarned,
            estimated_net_cash_flow: 0.0,
            runoff_factor: 0.998,
            initial_factors: [0.02, 0.01, 0.005],
            credit_spread: 0.01,
            scenario_template: actuarial_math::scenario::ScenarioConfig::goes_style_prescribed(),
        }
    }
}

/// Populate a synthetic [`AlAssetContext`] on every stochastic batch in
/// `batches` that does not yet carry one.
pub fn populate_synthetic_asset_context(batches: &mut [ReserveBatch]) {
    for batch in batches {
        if batch.requires_stochastic && batch.asset_context.is_none() {
            batch.asset_context = Some(AlAssetContext::synthetic_for_policies(&batch.policies));
        }
    }
}

/// Policy state snapshot sent to reserve workers, embedding the schema-generated
/// canonical [`UlPolicyInputF64`] so wire transport and CPU reference preserve full
/// 64-bit precision with zero manual field duplication.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PolicySnapshot {
    /// Policy identifier.
    pub policy_id: String,
    /// Whether this policy requires stochastic reserves.
    #[serde(default)]
    pub stochastic: bool,
    /// Assumption cell index into [`ReserveBatch::assumption_cells`] when
    /// heterogeneous `(product_key, gender, smoker)` tables are present.
    #[serde(default)]
    pub cell_index: usize,
    /// Canonical full-precision (`f64` / `u32`) kernel policy inputs.
    #[serde(flatten)]
    pub input: UlPolicyInputF64,
}

/// What a stochastic batch computes: per-basis policy reserves, whether the
/// device ran, the aggregate reserve's manifest record, and optional UL Greeks.
struct StochasticBatchOutcome {
    policy_reserves: HashMap<String, Vec<(String, f64)>>,
    used_gpu: bool,
    provenance: Option<AggregateReserveProvenance>,
    ul_greeks: Option<UlBlockGreeks>,
    ul_greeks_error: Option<String>,
}

impl StochasticBatchOutcome {
    fn empty() -> Self {
        Self {
            policy_reserves: HashMap::new(),
            used_gpu: false,
            provenance: None,
            ul_greeks: None,
            ul_greeks_error: None,
        }
    }
}

/// Explicit GPU execution evidence reported by the executing node/worker (`#751`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchGpuExecution {
    GpuDispatched,
    CpuMirror,
    GpuNotCompiled,
    DispatchFailed,
}

impl BatchGpuExecution {
    /// Classify a legacy remote result (`gpu_execution: None`) from `used_gpu` alone (`#751`).
    pub const fn from_legacy_remote(used_gpu: bool) -> Self {
        if used_gpu {
            Self::GpuDispatched
        } else {
            Self::CpuMirror
        }
    }
    /// Returns `true` when this execution label agrees with `used_gpu` (`#751`).
    pub const fn matches_used_gpu(self, used_gpu: bool) -> bool {
        matches!(self, Self::GpuDispatched) == used_gpu
    }
}

/// Results from a completed reserve batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchResult {
    /// Batch identifier (matches the submitted batch).
    pub batch_id: String,
    /// Per-policy reserve values by basis name.
    pub policy_reserves: HashMap<String, Vec<(String, f64)>>,
    /// Wall-clock time for this batch.
    pub elapsed: Duration,
    /// Whether GPU was used.
    pub used_gpu: bool,
    /// Explicit GPU execution evidence reported by the executing node (`#751`).
    /// `None` on results from workers predating this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_execution: Option<BatchGpuExecution>,
    /// aggregate-gpvad-reserve REQ-305: what the manifest records about a
    /// stochastic batch's aggregate reserve. `None` for deterministic
    /// batches, failed batches, and results from workers predating the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<AggregateReserveProvenance>,
    /// Worker that processed this batch (empty for local).
    pub worker_id: String,
    /// Liability model tier that produced this batch (`spec/gpu-kernel-parity` A5).
    #[serde(default)]
    pub model_tier: actuarial_math::gpvad::ReserveModelTier,
    /// Wire protocol version implemented by the worker that computed this result
    /// ([`RESERVE_BATCH_PROTOCOL_VERSION`]). Legacy workers omit this field (0).
    #[serde(default)]
    pub protocol_version: u32,
    /// Kernel family that computed this result.
    #[serde(default)]
    pub kernel_id: KernelId,
    /// Schema + WGSL fingerprint of the kernel that computed this result.
    #[serde(default)]
    pub schema_fingerprint: u64,
    /// Compact UL block Greeks + per-scenario reserves returned when
    /// `ReserveBatch.ul_greeks` was enabled (`spec/ad-chunking-and-ul-greeks` REQ-205).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ul_greeks: Option<UlBlockGreeks>,
    /// Error returned when `ReserveBatch.ul_greeks` failed (e.g., `DiscontinuityPolicy::Refuse`)
    /// while primal reserves still succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ul_greeks_error: Option<String>,
}

/// Select the reserve liability model tier by **valuation horizon** rather than
/// compute location (`spec/gpu-kernel-parity` A6).
///
/// - When `kernel_eligible` is `false` (no kernel dispatcher configured or
///   non-kernel product), always returns [`ReserveModelTier::FullEngine`].
/// - When `full_mechanics_horizon_months` is `Some(h)`, months `<= h` (inside
///   the liquidity-planning window, e.g. 3–5 years) always use
///   [`ReserveModelTier::FullEngine`], while months `> h` use
///   [`ReserveModelTier::SimplifiedKernel`].
/// - When `full_mechanics_horizon_months` is `None` and `kernel_eligible` is
///   `true`, returns [`ReserveModelTier::SimplifiedKernel`].
pub fn select_reserve_model_tier(
    valuation_month: u32,
    full_mechanics_horizon_months: Option<u32>,
    kernel_eligible: bool,
) -> actuarial_math::gpvad::ReserveModelTier {
    use actuarial_math::gpvad::ReserveModelTier;
    if !kernel_eligible {
        return ReserveModelTier::FullEngine;
    }
    match full_mechanics_horizon_months {
        Some(horizon) if valuation_month <= horizon => ReserveModelTier::FullEngine,
        _ => ReserveModelTier::SimplifiedKernel,
    }
}

/// Summary of a complete Phase 5 dispatch cycle.
#[derive(Debug, Clone)]
pub struct DispatchSummary {
    /// Total deterministic policies processed.
    pub deterministic_count: usize,
    /// Total stochastic policies processed.
    pub stochastic_count: usize,
    /// Number of batches dispatched.
    pub batch_count: usize,
    /// Total wall-clock time for dispatch + collection.
    pub total_elapsed: Duration,
    /// Time spent on deterministic reserves.
    pub deterministic_elapsed: Duration,
    /// Time spent on stochastic reserves.
    pub stochastic_elapsed: Duration,
    /// Workers used (empty for local).
    pub workers_used: Vec<String>,
}

/// Trait for reserve computation dispatch.
///
/// Implementations handle where and how reserves are computed.
/// The ALM orchestrator calls `dispatch_reserves` at Phase 5 and
/// blocks until all results are collected.
pub trait ReserveDispatcher: Send + Sync {
    /// Name of this dispatcher (e.g., "local", "remote", "hybrid").
    fn name(&self) -> &str;

    /// Whether this dispatcher has GPU capability (local or observed remote).
    fn has_gpu(&self) -> bool;

    /// Whether this dispatcher is configured to use a GPU **locally** on the
    /// coordinator process (#478). Remote-only dispatchers must return `false`
    /// so GPU-less coordinators do not run local VA/RILA/IUL GPU probes when
    /// remote workers happen to have GPUs.
    fn has_local_gpu(&self) -> bool {
        false
    }

    /// Dispatch reserve computation for a set of batches.
    ///
    /// The caller partitions policies into batches (deterministic vs stochastic).
    /// The dispatcher executes them (possibly concurrently) and returns
    /// all results once complete.
    fn dispatch(&self, batches: Vec<ReserveBatch>) -> Vec<BatchResult>;
}

/// Partition policies into deterministic and stochastic batches.
///
/// Returns (deterministic_batch, stochastic_batch). Either may be empty.
pub fn partition_policies(
    block_id: &str,
    alm_month: u32,
    policies: &[PolicySnapshot],
    num_scenarios: u32,
    max_batch_size: usize,
) -> Vec<ReserveBatch> {
    let mut batches = Vec::new();
    let mut det_batch = Vec::new();
    let mut stoch_batch = Vec::new();

    let make_batch = |batch_id: String,
                      policies: Vec<PolicySnapshot>,
                      requires_stochastic: bool,
                      num_scenarios: u32| {
        ReserveBatch {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            kernel_id: KernelId::UlStandard,
            schema_fingerprint: UL_SCHEMA_FINGERPRINT,
            batch_id,
            block_id: block_id.to_string(),
            alm_month,
            policies,
            requires_stochastic,
            num_scenarios,
            asset_context: None,
            params: BatchProjectionParams::default(),
            mortality_table: Vec::new(),
            aux: AuxTableSet::default(),
            assumption_cells: Vec::new(),
            table_set_id: None,
            resolved_tables: None,
            ul_greeks: None,
        }
    };

    for p in policies {
        if p.stochastic {
            stoch_batch.push(p.clone());
            if stoch_batch.len() >= max_batch_size {
                let id = format!("{}_stoch_{}", block_id, batches.len());
                batches.push(make_batch(
                    id,
                    std::mem::take(&mut stoch_batch),
                    true,
                    num_scenarios,
                ));
            }
        } else {
            det_batch.push(p.clone());
            if det_batch.len() >= max_batch_size {
                let id = format!("{}_det_{}", block_id, batches.len());
                batches.push(make_batch(id, std::mem::take(&mut det_batch), false, 0));
            }
        }
    }

    // Flush remaining
    if !det_batch.is_empty() {
        let id = format!("{}_det_{}", block_id, batches.len());
        batches.push(make_batch(id, det_batch, false, 0));
    }
    if !stoch_batch.is_empty() {
        let id = format!("{}_stoch_{}", block_id, batches.len());
        batches.push(make_batch(id, stoch_batch, true, num_scenarios));
    }

    batches
}

// ── Local Dispatcher ────────────────────────────────────────────

fn default_local_worker_id() -> String {
    for var in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return format!("local:{trimmed}");
            }
        }
    }
    "local".to_string()
}

/// RAII guard decrementing `LocalDispatcher`'s shared in-flight stochastic
/// policy counter when a whole-block local dispatch completes.
pub struct InFlightReservation {
    counter: Arc<AtomicUsize>,
    reserved: usize,
}

impl Drop for InFlightReservation {
    fn drop(&mut self) {
        if self.reserved > 0 {
            self.counter.fetch_sub(self.reserved, Ordering::Release);
        }
    }
}

/// Dispatcher that runs everything on the local machine.
/// Uses Rayon for CPU work and wgpu for GPU stochastic batches.
pub struct LocalDispatcher {
    /// Maximum stochastic batch size for GPU dispatch.
    pub gpu_batch_size: usize,
    /// Whether this local dispatcher is permitted to invoke the hardware GPU
    /// kernel when compiled with `--features gpu`. When `false`, stochastic
    /// batches always execute on the exact `f64` CPU reference path.
    pub use_gpu: bool,
    worker_id: String,
    in_flight_stochastic: Arc<AtomicUsize>,
}

impl Default for LocalDispatcher {
    fn default() -> Self {
        Self {
            gpu_batch_size: 5000,
            // Default off (F10): hardware GPU execution is always an explicit
            // opt-in via `.with_use_gpu(true)` so attaching a `LocalDispatcher`
            // never changes numerical precision based on host hardware.
            use_gpu: false,
            worker_id: default_local_worker_id(),
            in_flight_stochastic: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl ReserveDispatcher for LocalDispatcher {
    fn name(&self) -> &str {
        "local"
    }

    fn has_gpu(&self) -> bool {
        self.use_gpu
    }

    fn has_local_gpu(&self) -> bool {
        self.use_gpu
    }

    fn dispatch(&self, batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
        use rayon::prelude::*;

        // Separate deterministic and stochastic batches
        let (det_batches, stoch_batches): (Vec<_>, Vec<_>) =
            batches.into_iter().partition(|b| !b.requires_stochastic);

        let start = Instant::now();
        let worker_id = &self.worker_id;

        // Run deterministic batches on CPU (Rayon parallel across batches)
        let det_results: Vec<BatchResult> = det_batches
            .into_par_iter()
            .map(|batch| {
                let batch_start = Instant::now();
                let kernel_id = batch.kernel_id;
                let schema_fingerprint = KernelRegistry::get(kernel_id).schema_fingerprint;
                let policy_reserves = self.compute_deterministic(&batch);
                BatchResult {
                    batch_id: batch.batch_id,
                    policy_reserves,
                    elapsed: batch_start.elapsed(),
                    used_gpu: false,
                    gpu_execution: Some(BatchGpuExecution::CpuMirror),
                    worker_id: worker_id.clone(),
                    provenance: None,
                    model_tier: actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
                    protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
                    kernel_id,
                    schema_fingerprint,
                    ul_greeks: None,
                    ul_greeks_error: None,
                }
            })
            .collect();

        // Run stochastic batches on GPU (or CPU fallback)
        let stoch_results: Vec<BatchResult> = stoch_batches
            .into_iter()
            .map(|batch| {
                let batch_start = Instant::now();
                let kernel_id = batch.kernel_id;
                let schema_fingerprint = KernelRegistry::get(kernel_id).schema_fingerprint;
                let out = self.compute_stochastic(&batch);
                let gpu_execution = if out.used_gpu {
                    BatchGpuExecution::GpuDispatched
                } else if !self.use_gpu {
                    BatchGpuExecution::CpuMirror
                } else if !cfg!(feature = "gpu") {
                    BatchGpuExecution::GpuNotCompiled
                } else {
                    BatchGpuExecution::DispatchFailed
                };
                BatchResult {
                    batch_id: batch.batch_id,
                    policy_reserves: out.policy_reserves,
                    elapsed: batch_start.elapsed(),
                    used_gpu: out.used_gpu,
                    gpu_execution: Some(gpu_execution),
                    worker_id: worker_id.clone(),
                    provenance: out.provenance,
                    model_tier: actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
                    protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
                    kernel_id,
                    schema_fingerprint,
                    ul_greeks: out.ul_greeks,
                    ul_greeks_error: out.ul_greeks_error,
                }
            })
            .collect();

        let _total = start.elapsed();

        let mut all_results = det_results;
        all_results.extend(stoch_results);
        all_results
    }
}

struct ResolvedCellTables<'a> {
    mortality: &'a [f32],
    aux: AuxTableRefs<'a>,
    coi_discount_rate_monthly: f64,
    expense_rate_monthly: f64,
}

impl LocalDispatcher {
    /// Construct a `LocalDispatcher` stamping an explicit `worker_id` on every
    /// returned [`BatchResult`].
    pub fn with_worker_id(worker_id: impl Into<String>) -> Self {
        let id = worker_id.into();
        Self {
            worker_id: if id.is_empty() {
                default_local_worker_id()
            } else {
                id
            },
            ..Self::default()
        }
    }

    /// Control whether this local dispatcher may execute GPU compute kernels
    /// (`false` forces deterministic `f64` CPU execution even under `--features gpu`).
    pub fn with_use_gpu(mut self, use_gpu: bool) -> Self {
        self.use_gpu = use_gpu;
        self
    }

    /// Identifier stamped onto `BatchResult::worker_id`.
    pub fn worker_id(&self) -> &str {
        &self.worker_id
    }

    /// Number of stochastic policies currently reserved in flight on this
    /// local dispatcher across parallel blocks.
    pub fn in_flight_stochastic(&self) -> usize {
        self.in_flight_stochastic.load(Ordering::Acquire)
    }

    /// Atomically claim `count` stochastic policies against `limit` on the
    /// shared in-flight counter, returning an RAII reservation guard if the
    /// whole block fits within `limit`.
    pub fn try_reserve_stochastic(
        &self,
        count: usize,
        limit: usize,
    ) -> Option<InFlightReservation> {
        if limit == 0 {
            return None;
        }
        if count == 0 {
            return Some(InFlightReservation {
                counter: Arc::clone(&self.in_flight_stochastic),
                reserved: 0,
            });
        }
        let mut cur = self.in_flight_stochastic.load(Ordering::Acquire);
        loop {
            let next = cur.checked_add(count)?;
            if next > limit {
                return None;
            }
            match self.in_flight_stochastic.compare_exchange_weak(
                cur,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(InFlightReservation {
                        counter: Arc::clone(&self.in_flight_stochastic),
                        reserved: count,
                    });
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Default Makeham-style monthly qx table (1440 entries, ages 0–120).
    /// Test-only fixture: production batches must ship an explicit mortality
    /// table (missing mortality is an error, never a silent Makeham fallback).
    #[cfg(test)]
    fn default_mortality_table() -> Vec<f32> {
        (0..1440u32)
            .map(|age_month| {
                let age_years = age_month as f64 / 12.0;
                let annual_qx =
                    0.0005 * actuarial_math::common::det_math::pow(1.1, age_years / 10.0);
                (1.0 - actuarial_math::common::det_math::pow(1.0 - annual_qx, 1.0 / 12.0)) as f32
            })
            .collect()
    }

    fn resolve_cell_from_parts<'a>(
        cells: &'a [BatchAssumptionCell],
        batch_mortality: &'a [f32],
        batch_aux: AuxTableRefs<'a>,
        batch_coi_disc: f64,
        batch_exp_rate: f64,
        cell_index: usize,
    ) -> Option<ResolvedCellTables<'a>> {
        if let Some(cell) = cells.get(cell_index) {
            let mortality = if !cell.mortality_table.is_empty() {
                cell.mortality_table.as_slice()
            } else if !batch_mortality.is_empty() {
                batch_mortality
            } else {
                return None;
            };
            // Each assumption cell is authoritative for its own optional tables;
            // never fall back to `batch.*` (cell 0's product) on multi-cell batches.
            Some(ResolvedCellTables {
                mortality,
                aux: cell.aux.as_refs(),
                coi_discount_rate_monthly: cell.coi_discount_rate_monthly,
                expense_rate_monthly: cell.expense_rate_monthly,
            })
        } else if !batch_mortality.is_empty() {
            Some(ResolvedCellTables {
                mortality: batch_mortality,
                aux: batch_aux,
                coi_discount_rate_monthly: batch_coi_disc,
                expense_rate_monthly: batch_exp_rate,
            })
        } else {
            None
        }
    }

    /// Resolve all assumption tables for `cell_index`, preferring pre-resolved
    /// cached tables (`batch.resolved_tables`) and falling back to inline vectors.
    fn resolve_cell_tables(
        batch: &ReserveBatch,
        cell_index: usize,
    ) -> Option<ResolvedCellTables<'_>> {
        if let Some(ref ts) = batch.resolved_tables {
            Self::resolve_cell_from_parts(
                &ts.assumption_cells,
                &ts.mortality_table,
                ts.aux.as_refs(),
                batch.params.coi_discount_rate_monthly,
                batch.params.expense_rate_monthly,
                cell_index,
            )
        } else {
            Self::resolve_cell_from_parts(
                &batch.assumption_cells,
                &batch.mortality_table,
                batch.aux.as_refs(),
                batch.params.coi_discount_rate_monthly,
                batch.params.expense_rate_monthly,
                cell_index,
            )
        }
    }

    pub(crate) fn snapshot_to_gpu_input(p: &PolicySnapshot) -> GpuPolicyInput {
        p.input.to_gpu_f32()
    }

    /// Deterministic reserve: the f64 reference pair-projection under a flat
    /// credited path — the same UL kernel IR as the stochastic shader, so
    /// deterministic and stochastic batches are on one model basis.
    fn compute_deterministic(&self, batch: &ReserveBatch) -> HashMap<String, Vec<(String, f64)>> {
        use rayon::prelude::*;

        let p = &batch.params;
        let discount = precompute_discount_factors(p.discount_rate_annual, p.max_months);
        let credited_monthly =
            actuarial_math::common::det_math::compound_monthly_rate(p.credited_rate_annual) as f32;
        let flat_path = vec![credited_monthly; p.max_months as usize];

        let reserves_opt: Option<Vec<(String, f64)>> = batch
            .policies
            .par_iter()
            .map(|snap| {
                let Some(tables) = Self::resolve_cell_tables(batch, snap.cell_index) else {
                    tracing::error!(
                        batch_id = %batch.batch_id,
                        cell_index = snap.cell_index,
                        "deterministic batch has no mortality_table; cannot compute — \
                         returning empty result",
                    );
                    return None;
                };
                let pair_params = PairProjectionParams {
                    mortality_table: tables.mortality,
                    aux: tables.aux,
                    corridor_factor: p.corridor_factor,
                    coi_discount_rate_monthly: tables.coi_discount_rate_monthly,
                    expense_rate_monthly: tables.expense_rate_monthly,
                };
                let r = project_pair_reserve_f64(&snap.input, &flat_path, &discount, &pair_params);
                Some((snap.policy_id.clone(), r.reserve))
            })
            .collect();

        let Some(reserves) = reserves_opt else {
            return HashMap::new();
        };

        let mut results = HashMap::new();
        results.insert("deterministic".to_string(), reserves);
        results
    }

    /// Stochastic A/L reserve: CIR scenarios seeded from the batch's asset
    /// context → roll-forward credited rate paths → per-(policy, scenario)
    /// liability projection → per-policy CTE. Runs the GPU shader when the
    /// `gpu` feature is enabled and hardware is present; otherwise the f64
    /// reference implementation on CPU. Returns `(reserves, used_gpu)` with
    /// `used_gpu` reflecting what actually executed.
    ///
    /// A stochastic batch WITHOUT an asset context is an error: the result
    /// is empty (never placeholder numbers).
    fn compute_stochastic(&self, batch: &ReserveBatch) -> StochasticBatchOutcome {
        let Some(ctx) = &batch.asset_context else {
            tracing::error!(
                batch_id = %batch.batch_id,
                "stochastic batch has no asset_context; cannot compute — \
                 returning empty result",
            );
            return StochasticBatchOutcome::empty();
        };
        if batch.policies.is_empty() {
            let mut results = HashMap::new();
            results.insert("stochastic".to_string(), Vec::new());
            return StochasticBatchOutcome {
                policy_reserves: results,
                ..StochasticBatchOutcome::empty()
            };
        }
        let p = &batch.params;

        // Phase 1: inner-loop scenarios from the outer factor state.
        let mut scenario_config = ctx.scenario_template.clone();
        scenario_config.initial_factors = ctx.initial_factors;
        scenario_config.num_scenarios = batch.num_scenarios.max(1);
        scenario_config.projection_months = p.max_months;
        let generator = match actuarial_math::scenario::ScenarioGenerator::new(scenario_config) {
            Ok(g) => g,
            Err(e) => {
                tracing::error!(batch_id = %batch.batch_id, error = %e,
                    "stochastic batch scenario generation failed");
                return StochasticBatchOutcome::empty();
            }
        };
        let scenarios = generator.generate();

        // Phase 2: A/L credited rate paths config from the roll-forward asset model.
        let rate_config = AlRatePathConfig {
            portfolio: ctx.portfolio.clone(),
            credited_rate_strategy: ctx.credited_rate_strategy.clone(),
            estimated_net_cash_flow: ctx.estimated_net_cash_flow,
            runoff_factor: ctx.runoff_factor,
        };
        let num_scenarios = batch.num_scenarios.max(1);

        let mut canonical_policies: Vec<UlPolicyInputF64> =
            batch.policies.iter().map(|s| s.input).collect();
        let mut gpu_policies: Vec<GpuPolicyInput> = batch
            .policies
            .iter()
            .map(Self::snapshot_to_gpu_input)
            .collect();

        // Phase 3 config: aggregate block GPVAD + CTE seeded once with starting assets.
        let config = GpuInnerLoopConfig {
            num_scenarios,
            max_months: p.max_months,
            discount_rate: p.discount_rate_annual,
            corridor_factor: p.corridor_factor,
            expense_rate_monthly: p.expense_rate_monthly,
            cte_level: p.cte_level,
            allow_cpu_fallback: true,
            cpu_threshold: 0,
            starting_assets: StartingAssets::explicit(ctx.portfolio.total_value()),
            ..Default::default()
        };

        // Optional UL forward-mode AD Greeks path (`KernelId::UlStandardGreeks`).
        // Computes primal reserve and all requested sensitivities in 3-lane chunks;
        // on refusal or failure (e.g. `DiscontinuityPolicy::Refuse`), records
        // `ul_greeks_error` and falls through to primal `KernelId::UlStandard` so
        // the block's reported reserve is still computed truthfully.
        let mut ul_greeks_error: Option<String> = None;
        if let Some(ref greeks_cfg) = batch.ul_greeks
            && greeks_cfg.enabled
        {
            let mut greeks_canon = canonical_policies.clone();
            let mut greeks_gpu = gpu_policies.clone();
            let Some(packed_cells) =
                Self::pack_batch_cells(batch, &mut greeks_canon, &mut greeks_gpu)
            else {
                return StochasticBatchOutcome::empty();
            };

            let rate_source = UlGreeksRateSource::AlScenarios {
                scenarios: &scenarios,
                al_config: &rate_config,
                discount_source: DiscountPathSource::Vm20Treasury105,
            };
            match self.run_ul_greeks_phase(
                &greeks_canon,
                &greeks_gpu,
                &rate_source,
                &packed_cells,
                &config,
                greeks_cfg,
            ) {
                Ok((ul_greeks, used_gpu)) => {
                    let allocated = allocate_by_account_value(ul_greeks.block_reserve, &greeks_gpu);
                    let reserves: Vec<(String, f64)> = batch
                        .policies
                        .iter()
                        .zip(allocated)
                        .map(|(snap, r)| (snap.policy_id.clone(), r))
                        .collect();
                    let mut results = HashMap::new();
                    results.insert("stochastic".to_string(), reserves);
                    let provenance = Some(config.provenance(
                        DiscountPathSource::Vm20Treasury105,
                        1,
                        ul_greeks.accumulation_mode,
                    ));
                    return StochasticBatchOutcome {
                        policy_reserves: results,
                        used_gpu,
                        provenance,
                        ul_greeks: Some(ul_greeks),
                        ul_greeks_error: None,
                    };
                }
                Err(err) => {
                    tracing::error!(
                        batch_id = %batch.batch_id,
                        error = %err,
                        "UL Greeks evaluation failed; falling back to primal UlStandard reserve",
                    );
                    ul_greeks_error = Some(err);
                }
            }
        }

        // Primal kernel ID: if `batch.kernel_id` was `UlStandardGreeks` (because
        // UL Greeks failed/refused above), dispatch the primal `UlStandard` kernel.
        let primal_kernel_id = if batch.kernel_id == KernelId::UlStandardGreeks {
            KernelId::UlStandard
        } else {
            batch.kernel_id
        };

        // Phase 2 (primal): A/L credited + earned rate paths directly in month-major
        // layout (Rayon parallel) and the VM-20 prescribed discount table from
        // the scenarios' one-year Treasury points — avoids the single-threaded
        // scenario-major -> month-major transpose.
        let rate_paths = generate_al_credited_rate_paths_month_major(
            &scenarios,
            &rate_config,
            p.max_months,
            false,
        );
        let paths = AggregateReservePaths::from_month_major(
            rate_paths.credited_rates,
            rate_paths.earned_rates,
            vm20_sr_discount_table(&scenarios, p.max_months),
            DiscountPathSource::Vm20Treasury105,
            num_scenarios,
            p.max_months,
        );

        // Fast path when all policies share one assumption cell.
        let first_cell = batch.policies[0].cell_index;
        let has_cells = batch
            .resolved_tables
            .as_deref()
            .is_some_and(|ts| !ts.assumption_cells.is_empty())
            || !batch.assumption_cells.is_empty();
        let single_cell = !has_cells || batch.policies.iter().all(|s| s.cell_index == first_cell);
        if single_cell {
            let Some(tables) = Self::resolve_cell_tables(batch, first_cell) else {
                tracing::error!(
                    batch_id = %batch.batch_id,
                    cell_index = first_cell,
                    "stochastic batch has no mortality_table; cannot compute — \
                     returning empty result",
                );
                return StochasticBatchOutcome {
                    ul_greeks_error,
                    ..StochasticBatchOutcome::empty()
                };
            };
            let cell_config = GpuInnerLoopConfig {
                aux: tables.aux.to_owned_set(),
                coi_discount_rate_monthly: tables.coi_discount_rate_monthly,
                expense_rate_monthly: tables.expense_rate_monthly,
                ..config
            };
            let Some(result) = self.run_liability_phase(
                primal_kernel_id,
                &canonical_policies,
                &gpu_policies,
                &paths,
                tables.mortality,
                tables.aux.lapse_table,
                &cell_config,
            ) else {
                return StochasticBatchOutcome {
                    ul_greeks_error,
                    ..StochasticBatchOutcome::empty()
                };
            };
            let reserves: Vec<(String, f64)> = batch
                .policies
                .iter()
                .zip(result.allocated_policy_reserves)
                .map(|(snap, allocated)| (snap.policy_id.clone(), allocated))
                .collect();
            let mut results = HashMap::new();
            results.insert("stochastic".to_string(), reserves);
            return StochasticBatchOutcome {
                policy_reserves: results,
                used_gpu: result.used_gpu,
                provenance: Some(result.provenance),
                ul_greeks: None,
                ul_greeks_error,
            };
        }

        // Heterogeneous multi-cell path (#431): pack every active assumption
        // cell into one deduplicated GPU table directory (`cell_tables`) and
        // project all policies across all cells in a SINGLE GPU dispatch.
        let Some(packed_cells) =
            Self::pack_batch_cells(batch, &mut canonical_policies, &mut gpu_policies)
        else {
            return StochasticBatchOutcome {
                ul_greeks_error,
                ..StochasticBatchOutcome::empty()
            };
        };

        let Some(ncf_res) = self.run_liability_ncf_multi_cell_phase(
            primal_kernel_id,
            &canonical_policies,
            &gpu_policies,
            &paths,
            &packed_cells,
            &config,
        ) else {
            return StochasticBatchOutcome {
                ul_greeks_error,
                ..StochasticBatchOutcome::empty()
            };
        };

        let outcome = aggregate_reserve_from_ncf(&ncf_res.aggregate_ncf, &paths, &config);
        let allocated = allocate_by_account_value(outcome.stochastic_reserve, &gpu_policies);
        let reserves: Vec<(String, f64)> = batch
            .policies
            .iter()
            .zip(allocated)
            .map(|(snap, r)| (snap.policy_id.clone(), r))
            .collect();

        let mut results = HashMap::new();
        results.insert("stochastic".to_string(), reserves);
        StochasticBatchOutcome {
            policy_reserves: results,
            used_gpu: ncf_res.used_gpu,
            provenance: Some(ncf_res.provenance),
            ul_greeks: None,
            ul_greeks_error,
        }
    }

    /// Deduplicate active assumption cells for `batch` and write dense
    /// `table_cell_index` values into `canonical_policies` and `gpu_policies`.
    fn pack_batch_cells<'a>(
        batch: &'a ReserveBatch,
        canonical_policies: &mut [UlPolicyInputF64],
        gpu_policies: &mut [GpuPolicyInput],
    ) -> Option<Vec<GpuCellTableInput<'a>>> {
        let mut cell_remap: HashMap<usize, u32> = HashMap::new();
        let mut packed_cells: Vec<GpuCellTableInput<'a>> = Vec::new();
        for ((snap, canon_in), gpu_in) in batch
            .policies
            .iter()
            .zip(canonical_policies)
            .zip(gpu_policies)
        {
            let dense_idx = if let Some(&idx) = cell_remap.get(&snap.cell_index) {
                idx
            } else {
                let Some(tables) = Self::resolve_cell_tables(batch, snap.cell_index) else {
                    tracing::error!(
                        batch_id = %batch.batch_id,
                        cell_index = snap.cell_index,
                        "stochastic batch has no mortality_table; cannot compute — \
                         returning empty result",
                    );
                    return None;
                };
                let idx = packed_cells.len() as u32;
                packed_cells.push(GpuCellTableInput {
                    mortality_table: tables.mortality,
                    aux: tables.aux,
                    coi_discount_rate_monthly: tables.coi_discount_rate_monthly,
                    expense_rate_monthly: tables.expense_rate_monthly,
                });
                cell_remap.insert(snap.cell_index, idx);
                idx
            };
            canon_in.table_cell_index = dense_idx;
            gpu_in.table_cell_index = dense_idx;
        }
        Some(packed_cells)
    }

    /// Execute chunked UL forward-mode AD Greeks on GPU (`KernelId::UlStandardGreeks`)
    /// when `self.use_gpu` is true and hardware is available, or on CPU `Dual<f64, 3>`.
    #[cfg(feature = "gpu")]
    fn run_ul_greeks_phase(
        &self,
        canonical_policies: &[UlPolicyInputF64],
        gpu_policies: &[GpuPolicyInput],
        rate_source: &UlGreeksRateSource<'_>,
        cells: &[GpuCellTableInput<'_>],
        config: &GpuInnerLoopConfig,
        greeks_cfg: &UlGreeksConfig,
    ) -> Result<(UlBlockGreeks, bool), String> {
        if self.use_gpu && actuarial_math::gpu::gpu_context_info().is_some() {
            let g = actuarial_math::gpu::run_ul_greeks_gpu_multi_cell(
                gpu_policies,
                rate_source,
                cells,
                config,
                greeks_cfg,
            )?;
            return Ok((g, true));
        }
        let g = run_ul_greeks_cpu_multi_cell(
            canonical_policies,
            rate_source,
            cells,
            config,
            greeks_cfg,
        )?;
        Ok((g, false))
    }

    #[cfg(not(feature = "gpu"))]
    fn run_ul_greeks_phase(
        &self,
        canonical_policies: &[UlPolicyInputF64],
        _gpu_policies: &[GpuPolicyInput],
        rate_source: &UlGreeksRateSource<'_>,
        cells: &[GpuCellTableInput<'_>],
        config: &GpuInnerLoopConfig,
        greeks_cfg: &UlGreeksConfig,
    ) -> Result<(UlBlockGreeks, bool), String> {
        let g = run_ul_greeks_cpu_multi_cell(
            canonical_policies,
            rate_source,
            cells,
            config,
            greeks_cfg,
        )?;
        Ok((g, false))
    }

    /// Single-dispatch multi-cell NCF liability phase for heterogeneous blocks
    /// (`#431`), replacing the per-cell GPU dispatch loop.
    #[cfg(feature = "gpu")]
    fn run_liability_ncf_multi_cell_phase(
        &self,
        kernel_id: KernelId,
        canonical_policies: &[UlPolicyInputF64],
        policies: &[GpuPolicyInput],
        paths: &AggregateReservePaths,
        cells: &[GpuCellTableInput<'_>],
        config: &GpuInnerLoopConfig,
    ) -> Option<GpuNcfResult> {
        if !self.use_gpu {
            return match run_aggregate_ncf_cpu_f64_multi_cell(
                canonical_policies,
                paths,
                cells,
                config,
            ) {
                Ok(result) => Some(result),
                Err(e) => {
                    tracing::error!(
                        cells = cells.len(),
                        error = %e,
                        "CPU multi-cell NCF liability phase failed",
                    );
                    None
                }
            };
        }
        match actuarial_math::gpu::run_gpu_inner_loop_ncf_multi_cell_for_kernel(
            kernel_id, policies, paths, cells, config,
        ) {
            Ok(result) => Some(result),
            Err(e) => {
                tracing::error!(
                    kernel = %kernel_id,
                    cells = cells.len(),
                    error = %e,
                    "GPU multi-cell NCF liability phase failed",
                );
                None
            }
        }
    }

    #[cfg(not(feature = "gpu"))]
    fn run_liability_ncf_multi_cell_phase(
        &self,
        _kernel_id: KernelId,
        canonical_policies: &[UlPolicyInputF64],
        _policies: &[GpuPolicyInput],
        paths: &AggregateReservePaths,
        cells: &[GpuCellTableInput<'_>],
        config: &GpuInnerLoopConfig,
    ) -> Option<GpuNcfResult> {
        match run_aggregate_ncf_cpu_f64_multi_cell(canonical_policies, paths, cells, config) {
            Ok(result) => Some(result),
            Err(e) => {
                tracing::error!(
                    cells = cells.len(),
                    error = %e,
                    "CPU multi-cell NCF liability phase failed",
                );
                None
            }
        }
    }

    /// GPU-featured builds dispatch the wgpu kernel when `self.use_gpu` is true
    /// (with the f64 reference as the in-function fallback); non-GPU builds or
    /// `self.use_gpu == false` run the f64 reference directly.
    #[cfg(feature = "gpu")]
    #[expect(clippy::too_many_arguments)]
    fn run_liability_phase(
        &self,
        kernel_id: KernelId,
        canonical_policies: &[UlPolicyInputF64],
        policies: &[GpuPolicyInput],
        paths: &AggregateReservePaths,
        mortality: &[f32],
        lapse: &[f32],
        config: &GpuInnerLoopConfig,
    ) -> Option<GpuReserveResult> {
        if !self.use_gpu {
            return match run_aggregate_reserve_cpu_f64(
                canonical_policies,
                paths,
                mortality,
                lapse,
                config,
            ) {
                Ok(result) => Some(result),
                Err(e) => {
                    tracing::error!(error = %e, "CPU liability phase failed");
                    None
                }
            };
        }
        match actuarial_math::gpu::run_gpu_inner_loop_for_kernel(
            kernel_id, policies, paths, mortality, lapse, config,
        ) {
            Ok(result) => Some(result),
            Err(e) => {
                tracing::error!(kernel = %kernel_id, error = %e, "GPU liability phase failed");
                None
            }
        }
    }

    #[cfg(not(feature = "gpu"))]
    #[expect(clippy::too_many_arguments)]
    fn run_liability_phase(
        &self,
        _kernel_id: KernelId,
        canonical_policies: &[UlPolicyInputF64],
        _policies: &[GpuPolicyInput],
        paths: &AggregateReservePaths,
        mortality: &[f32],
        lapse: &[f32],
        config: &GpuInnerLoopConfig,
    ) -> Option<GpuReserveResult> {
        match run_aggregate_reserve_cpu_f64(canonical_policies, paths, mortality, lapse, config) {
            Ok(result) => Some(result),
            Err(e) => {
                tracing::error!(error = %e, "CPU liability phase failed");
                None
            }
        }
    }
}

// ── Remote Dispatcher ───────────────────────────────────────────

/// Dispatcher that sends batches to remote worker machines via HTTP.
///
/// Each worker URL points to a `rips-engine serve-worker` instance.
/// Reuses a persistent HTTP keep-alive pool and shared lightweight Tokio
/// runtime across `dispatch` calls, with 1-worker failover retry on
/// connection/timeout or HTTP 5xx errors when multiple workers are configured.
pub struct RemoteDispatcher {
    /// Worker URLs (e.g., ["http://192.168.1.10:9090", "http://192.168.1.11:9090"]).
    pub worker_urls: Vec<String>,
    /// Timeout per batch in seconds.
    pub timeout_secs: u64,
    /// Round-robin cursor persisting across `dispatch` calls.
    next_worker: AtomicUsize,
    /// Tracks whether any configured remote worker has reported `used_gpu = true`.
    observed_gpu: AtomicBool,
    /// Tracks `(worker_base_url, table_set_hash)` pairs already uploaded to each worker.
    uploaded_table_sets: Arc<Mutex<HashSet<(String, String)>>>,
    /// Persistent keep-alive HTTP client shared across all dispatch calls.
    client: reqwest::Client,
    /// Shared lightweight Tokio runtime driving HTTP requests from Rayon threads.
    runtime: tokio::runtime::Runtime,
}

enum TransportPostResponse {
    Ok(Vec<u8>),
    Error {
        status: u16,
        missing_table_set: Option<String>,
        retryable: bool,
    },
}

enum TransportPutResponse {
    Ok,
    Error { retryable: bool },
}

impl RemoteDispatcher {
    pub fn new(worker_urls: Vec<String>) -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(90))
            .build()
            .expect("HTTP client for RemoteDispatcher");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Tokio runtime for RemoteDispatcher");
        Self {
            worker_urls,
            timeout_secs: 300, // 5 minutes default
            next_worker: AtomicUsize::new(0),
            observed_gpu: AtomicBool::new(false),
            uploaded_table_sets: Arc::new(Mutex::new(HashSet::new())),
            client,
            runtime,
        }
    }

    /// Next `(worker_index, worker_url)` in cross-call round-robin order.
    fn next_indexed_url(&self) -> (usize, &str) {
        let idx = self.next_worker.fetch_add(1, Ordering::Relaxed) % self.worker_urls.len();
        (idx, &self.worker_urls[idx])
    }

    /// Next worker URL in cross-call round-robin order.
    #[cfg(test)]
    fn next_url(&self) -> &str {
        self.next_indexed_url().1
    }

    /// Distinct failover worker URL guaranteed not to equal `primary_idx` when
    /// `worker_urls.len() > 1`.
    fn failover_url(&self, primary_idx: usize) -> Option<&str> {
        let len = self.worker_urls.len();
        if len <= 1 {
            return None;
        }
        let (cand_idx, _) = self.next_indexed_url();
        let fb_idx = if cand_idx == primary_idx {
            (primary_idx + 1) % len
        } else {
            cand_idx
        };
        Some(&self.worker_urls[fb_idx])
    }

    #[allow(clippy::too_many_arguments)]
    async fn send_batch_with_transport<FPut, PutFut, FPost, PostFut>(
        uploaded_table_sets: &Mutex<HashSet<(String, String)>>,
        base_url: &str,
        batch_id: &str,
        expected_kernel_id: KernelId,
        expected_schema_fingerprint: u64,
        table_set: Option<(&TableSet, &str)>,
        payload: &Bytes,
        put_fn: FPut,
        post_fn: FPost,
    ) -> Result<BatchResult, bool>
    where
        FPut: Fn(&str, &str, Vec<u8>) -> PutFut,
        PutFut: std::future::Future<Output = TransportPutResponse>,
        FPost: Fn(&str, Bytes) -> PostFut,
        PostFut: std::future::Future<Output = TransportPostResponse>,
    {
        let normalized_base = base_url.trim_end_matches('/');

        // 1. Ensure this worker has the content-addressed TableSet before submitting lean batch.
        if let Some((ts, hash)) = table_set {
            let already_uploaded = uploaded_table_sets
                .lock()
                .map(|s| s.contains(&(normalized_base.to_string(), hash.to_string())))
                .unwrap_or(false);
            if !already_uploaded {
                match put_fn(normalized_base, hash, ts.to_binary()).await {
                    TransportPutResponse::Ok => {
                        if let Ok(mut s) = uploaded_table_sets.lock() {
                            s.insert((normalized_base.to_string(), hash.to_string()));
                        }
                    }
                    TransportPutResponse::Error { retryable } => return Err(retryable),
                }
            }
        }

        // 2. Submit binary ReserveBatch. If worker reports 404 + x-rips-missing-table-set
        // (e.g. worker restart or LRU eviction), re-upload once and retry POST.
        // `Bytes::clone` is an O(1) refcount bump (no multi-MiB buffer copy).
        let resp = match post_fn(normalized_base, payload.clone()).await {
            TransportPostResponse::Ok(bytes) => Ok(bytes),
            TransportPostResponse::Error {
                status: 404,
                missing_table_set: Some(missing_id),
                ..
            } => {
                if let Some((ts, hash)) = table_set {
                    if let Ok(mut s) = uploaded_table_sets.lock() {
                        s.remove(&(normalized_base.to_string(), hash.to_string()));
                    }
                    tracing::info!(
                        batch_id = %batch_id,
                        worker = %normalized_base,
                        table_set_id = %missing_id,
                        "RemoteDispatcher: worker cache miss (404), re-uploading TableSet",
                    );
                    match put_fn(normalized_base, hash, ts.to_binary()).await {
                        TransportPutResponse::Ok => {
                            if let Ok(mut s) = uploaded_table_sets.lock() {
                                s.insert((normalized_base.to_string(), hash.to_string()));
                            }
                            match post_fn(normalized_base, payload.clone()).await {
                                TransportPostResponse::Ok(bytes) => Ok(bytes),
                                TransportPostResponse::Error { retryable, .. } => Err(retryable),
                            }
                        }
                        TransportPutResponse::Error { retryable } => Err(retryable),
                    }
                } else {
                    Err(false)
                }
            }
            TransportPostResponse::Error { retryable, .. } => Err(retryable),
        }?;

        let mut result: BatchResult = serde_json::from_slice(&resp).map_err(|e| {
            tracing::error!(
                batch_id = %batch_id,
                worker = %normalized_base,
                error = %e,
                "RemoteDispatcher: response parse error",
            );
            true
        })?;
        if result.protocol_version != RESERVE_BATCH_PROTOCOL_VERSION {
            tracing::error!(
                batch_id = %batch_id,
                worker = %normalized_base,
                expected_protocol = RESERVE_BATCH_PROTOCOL_VERSION,
                received_protocol = result.protocol_version,
                "RemoteDispatcher: rejecting result from incompatible worker protocol version",
            );
            return Err(false);
        }
        if result.kernel_id != expected_kernel_id
            || result.schema_fingerprint != expected_schema_fingerprint
            || result.model_tier != actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel
        {
            tracing::error!(
                batch_id = %batch_id,
                worker = %normalized_base,
                expected_kernel = %expected_kernel_id,
                received_kernel = %result.kernel_id,
                expected_fp = format_args!("{expected_schema_fingerprint:#x}"),
                received_fp = format_args!("{:#x}", result.schema_fingerprint),
                model_tier = ?result.model_tier,
                "RemoteDispatcher: rejecting result with mismatched kernel, schema fingerprint, or model_tier",
            );
            return Err(false);
        }
        if let Err(reason) =
            KernelRegistry::validate_wire_header(result.kernel_id, result.schema_fingerprint)
        {
            tracing::error!(
                batch_id = %batch_id,
                worker = %normalized_base,
                kernel = %result.kernel_id,
                reason = %reason,
                "RemoteDispatcher: rejecting result from incompatible worker kernel/schema",
            );
            return Err(false);
        }
        let bad_reserves = result.policy_reserves.values().any(|es| {
            let mut seen = HashSet::with_capacity(es.len());
            es.iter()
                .any(|(id, r)| !r.is_finite() || !seen.insert(id.as_str()))
        });
        let bad_ev = result
            .gpu_execution
            .is_some_and(|ev| !ev.matches_used_gpu(result.used_gpu));
        if result.batch_id != batch_id || bad_reserves || bad_ev {
            tracing::error!(
                batch_id = %batch_id, received_batch_id = %result.batch_id,
                worker = %normalized_base, used_gpu = result.used_gpu,
                gpu_execution = ?result.gpu_execution, bad_reserves,
                "RemoteDispatcher: rejecting invalid worker BatchResult",
            );
            return Err(false);
        }
        if result.gpu_execution.is_none() {
            result.gpu_execution = Some(BatchGpuExecution::from_legacy_remote(result.used_gpu));
        }
        Ok(result)
    }

    async fn send_batch_once(
        client: &reqwest::Client,
        uploaded_table_sets: &Mutex<HashSet<(String, String)>>,
        base_url: &str,
        batch: &ReserveBatch,
        table_set: Option<(&TableSet, &str)>,
        payload: &Bytes,
        timeout: Duration,
    ) -> Result<BatchResult, bool> {
        let put_fn = |base: &str, hash: &str, body: Vec<u8>| {
            let url = format!("{base}/table-sets/{hash}");
            let client = client.clone();
            async move {
                match client
                    .put(&url)
                    .timeout(timeout)
                    .header(reqwest::header::CONTENT_TYPE, CONTENT_TYPE_BINARY)
                    .body(body)
                    .send()
                    .await
                {
                    Ok(resp) if resp.status().is_success() => TransportPutResponse::Ok,
                    Ok(resp) => {
                        let status = resp.status();
                        tracing::error!(
                            url = %url,
                            status = %status,
                            "RemoteDispatcher: PUT /table-sets returned error status",
                        );
                        TransportPutResponse::Error {
                            retryable: status.is_server_error(),
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            url = %url,
                            error = %e,
                            "RemoteDispatcher: PUT /table-sets request failed",
                        );
                        TransportPutResponse::Error { retryable: true }
                    }
                }
            }
        };

        let post_fn = |base: &str, body: Bytes| {
            let url = format!("{base}/reserve-batch");
            let client = client.clone();
            let batch_id = batch.batch_id.clone();
            async move {
                match client
                    .post(&url)
                    .timeout(timeout)
                    .header(reqwest::header::CONTENT_TYPE, CONTENT_TYPE_BINARY)
                    .body(body)
                    .send()
                    .await
                {
                    Ok(resp) => {
                        let status = resp.status();
                        if status.is_success() {
                            match resp.bytes().await {
                                Ok(bytes) => TransportPostResponse::Ok(bytes.to_vec()),
                                Err(e) => {
                                    tracing::error!(
                                        batch_id = %batch_id,
                                        endpoint = %url,
                                        error = %e,
                                        "RemoteDispatcher: response read error",
                                    );
                                    TransportPostResponse::Error {
                                        status: status.as_u16(),
                                        missing_table_set: None,
                                        retryable: true,
                                    }
                                }
                            }
                        } else {
                            let missing_table_set = resp
                                .headers()
                                .get(MISSING_TABLE_SET_HEADER)
                                .and_then(|v| v.to_str().ok())
                                .map(str::to_string);
                            let retryable = status.is_server_error();
                            tracing::error!(
                                batch_id = %batch_id,
                                endpoint = %url,
                                status = %status,
                                retryable,
                                "RemoteDispatcher: worker returned error status",
                            );
                            TransportPostResponse::Error {
                                status: status.as_u16(),
                                missing_table_set,
                                retryable,
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            batch_id = %batch_id,
                            endpoint = %url,
                            error = %e,
                            "RemoteDispatcher: request failed",
                        );
                        TransportPostResponse::Error {
                            status: 0,
                            missing_table_set: None,
                            retryable: true,
                        }
                    }
                }
            }
        };

        Self::send_batch_with_transport(
            uploaded_table_sets,
            base_url,
            &batch.batch_id,
            batch.kernel_id,
            batch.schema_fingerprint,
            table_set,
            payload,
            put_fn,
            post_fn,
        )
        .await
    }
}

#[cfg(test)]
impl RemoteDispatcher {
    pub(crate) fn set_observed_gpu_for_test(&self, observed: bool) {
        self.observed_gpu.store(observed, Ordering::Relaxed);
    }
}

impl ReserveDispatcher for RemoteDispatcher {
    fn name(&self) -> &str {
        "remote"
    }

    fn has_gpu(&self) -> bool {
        !self.worker_urls.is_empty() && self.observed_gpu.load(Ordering::Relaxed)
    }

    fn has_local_gpu(&self) -> bool {
        false
    }

    fn dispatch(&self, batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
        if self.worker_urls.is_empty() {
            tracing::error!("RemoteDispatcher: no worker URLs configured");
            return Vec::new();
        }
        if batches.is_empty() {
            return Vec::new();
        }

        let timeout = Duration::from_secs(self.timeout_secs);
        let run_future = async {
            let mut results = Vec::with_capacity(batches.len());
            let mut tasks = Vec::with_capacity(batches.len());

            for batch in batches {
                let (primary_idx, primary_url) = self.next_indexed_url();
                let primary_url = primary_url.to_string();
                let fallback_url = self.failover_url(primary_idx).map(str::to_string);
                let client = self.client.clone();
                let uploaded = Arc::clone(&self.uploaded_table_sets);

                tasks.push(tokio::spawn(async move {
                    let ts_and_hash = batch.extract_table_set().map(|ts| {
                        let hash = batch
                            .table_set_id
                            .clone()
                            .unwrap_or_else(|| ts.content_hash());
                        (ts, hash)
                    });
                    let payload = match ts_and_hash.as_ref() {
                        Some((_, hash)) => batch.to_binary_lean(Some(hash)),
                        None => batch.to_binary(false),
                    };
                    let Ok(payload) = payload else {
                        tracing::error!(
                            batch_id = %batch.batch_id,
                            "RemoteDispatcher: failed to encode binary batch",
                        );
                        return None;
                    };
                    let payload = Bytes::from(payload);
                    let ts_ref = ts_and_hash
                        .as_ref()
                        .map(|(ts, h)| (ts.as_ref(), h.as_str()));

                    match Self::send_batch_once(
                        &client,
                        &uploaded,
                        &primary_url,
                        &batch,
                        ts_ref,
                        &payload,
                        timeout,
                    )
                    .await
                    {
                        Ok(res) => Some(res),
                        Err(true) => {
                            let fb = fallback_url?;
                            tracing::warn!(
                                batch_id = %batch.batch_id,
                                failed_worker = %primary_url,
                                failover_worker = %fb,
                                "RemoteDispatcher: retrying batch on failover worker",
                            );
                            Self::send_batch_once(
                                &client, &uploaded, &fb, &batch, ts_ref, &payload, timeout,
                            )
                            .await
                            .ok()
                        }
                        Err(false) => None,
                    }
                }));
            }

            for task in tasks {
                if let Ok(Some(result)) = task.await {
                    if result.used_gpu {
                        self.observed_gpu.store(true, Ordering::Relaxed);
                    }
                    results.push(result);
                }
            }

            results
        };

        if tokio::runtime::Handle::try_current().is_ok() {
            std::thread::scope(|s| {
                s.spawn(|| self.runtime.block_on(run_future))
                    .join()
                    .expect("RemoteDispatcher runtime thread")
            })
        } else {
            self.runtime.block_on(run_future)
        }
    }
}

// ── Hybrid Dispatcher ───────────────────────────────────────────

/// Dispatcher that routes whole-block batches to local compute up to
/// `local_stochastic_limit` (tracked atomically across parallel blocks via
/// `local`'s shared in-flight counter) and overflows whole blocks to remote
/// workers without ever splitting a single block's starting assets $A_0$.
pub struct HybridDispatcher {
    /// Local dispatcher for primary compute.
    pub local: LocalDispatcher,
    /// Remote dispatcher for overflow.
    pub remote: RemoteDispatcher,
    /// Maximum concurrent stochastic policies to handle locally before
    /// overflowing whole blocks to `remote`.
    pub local_stochastic_limit: usize,
}

impl HybridDispatcher {
    pub fn new(
        local: LocalDispatcher,
        remote: RemoteDispatcher,
        local_stochastic_limit: usize,
    ) -> Self {
        Self {
            local,
            remote,
            local_stochastic_limit,
        }
    }
}

impl ReserveDispatcher for HybridDispatcher {
    fn name(&self) -> &str {
        "hybrid"
    }

    fn has_gpu(&self) -> bool {
        self.local.has_gpu()
    }

    fn has_local_gpu(&self) -> bool {
        self.local.has_local_gpu()
    }

    fn dispatch(&self, batches: Vec<ReserveBatch>) -> Vec<BatchResult> {
        let mut local_batches = Vec::new();
        let mut local_reservations = Vec::new();
        let mut remote_batches = Vec::new();
        let has_remote = !self.remote.worker_urls.is_empty();

        for batch in batches {
            if batch.requires_stochastic {
                if let Some(guard) = self
                    .local
                    .try_reserve_stochastic(batch.policies.len(), self.local_stochastic_limit)
                {
                    local_reservations.push(guard);
                    local_batches.push(batch);
                } else if has_remote {
                    remote_batches.push(batch);
                } else {
                    local_batches.push(batch);
                }
            } else {
                local_batches.push(batch);
            }
        }

        // Run local and remote concurrently via Rayon join, holding the
        // atomic in-flight reservations until local compute finishes.
        let (local_results, remote_results) = rayon::join(
            || {
                let _guards = local_reservations;
                if local_batches.is_empty() {
                    Vec::new()
                } else {
                    self.local.dispatch(local_batches)
                }
            },
            || {
                if remote_batches.is_empty() {
                    Vec::new()
                } else {
                    self.remote.dispatch(remote_batches)
                }
            },
        );

        let mut all_results = local_results;
        // Classify legacy remote results solely from their own `used_gpu`
        // evidence so neither `self.local.has_gpu()` nor aggregate
        // `self.remote.has_gpu()` (unrelated workers' history) leaks into them.
        for mut res in remote_results {
            if res.gpu_execution.is_none() {
                res.gpu_execution = Some(BatchGpuExecution::from_legacy_remote(res.used_gpu));
            }
            all_results.push(res);
        }
        all_results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_policies(n: usize, stochastic_pct: f64) -> Vec<PolicySnapshot> {
        (0..n)
            .map(|i| PolicySnapshot {
                policy_id: format!("P{:05}", i),
                stochastic: (i as f64) < (n as f64 * stochastic_pct),
                cell_index: 0,
                input: UlPolicyInputF64 {
                    account_value: 10_000.0 + i as f64 * 100.0,
                    face_amount: 200_000.0,
                    premium_monthly: 0.0,
                    attained_age_months: 720, // age 60
                    remaining_months: 720,    // to age 121
                    policy_month: 1,
                    weight: 1.0,
                    ..Default::default()
                },
            })
            .collect()
    }

    #[test]
    fn test_partition_splits_correctly() {
        let policies = make_policies(100, 0.30); // 30 stochastic, 70 deterministic
        let batches = partition_policies("block_b", 12, &policies, 200, 50);

        let det_count: usize = batches
            .iter()
            .filter(|b| !b.requires_stochastic)
            .map(|b| b.policies.len())
            .sum();
        let stoch_count: usize = batches
            .iter()
            .filter(|b| b.requires_stochastic)
            .map(|b| b.policies.len())
            .sum();

        assert_eq!(det_count, 70, "Should have 70 deterministic");
        assert_eq!(stoch_count, 30, "Should have 30 stochastic");
    }

    #[test]
    fn test_partition_respects_batch_size() {
        let policies = make_policies(250, 0.0); // all deterministic
        let batches = partition_policies("block_a", 0, &policies, 0, 100);

        assert_eq!(
            batches.len(),
            3,
            "250 policies in batches of 100 = 3 batches"
        );
        assert_eq!(batches[0].policies.len(), 100);
        assert_eq!(batches[1].policies.len(), 100);
        assert_eq!(batches[2].policies.len(), 50);
    }

    #[test]
    fn test_local_dispatcher_runs() {
        let dispatcher = LocalDispatcher::default();
        let policies = make_policies(50, 0.20); // 10 stochastic, 40 det
        let mut batches = partition_policies("test", 0, &policies, 200, 100);
        let mortality = LocalDispatcher::default_mortality_table();
        for b in &mut batches {
            b.mortality_table = mortality.clone();
        }

        let results = dispatcher.dispatch(batches);
        assert!(!results.is_empty(), "Should return results");

        let total_policies: usize = results
            .iter()
            .flat_map(|r| r.policy_reserves.values())
            .map(|v| v.len())
            .sum();
        assert!(total_policies > 0, "Should have policy-level reserves");
    }

    #[test]
    fn test_dispatcher_trait_object() {
        // Verify it works as a trait object
        let dispatcher: Box<dyn ReserveDispatcher> = Box::new(LocalDispatcher::default());
        assert_eq!(dispatcher.name(), "local");

        let policies = make_policies(10, 0.0);
        let batches = partition_policies("test", 0, &policies, 0, 100);
        let results = dispatcher.dispatch(batches);
        assert!(!results.is_empty());
    }

    /// A stochastic batch with an asset context computes REAL reserves
    /// (feature: run-config remote dispatch). Non-GPU builds run the f64
    /// reference; GPU builds run the shader validated against it (PR-3).
    #[test]
    fn stochastic_batch_computes_real_reserves() {
        let mut policies = make_policies(20, 1.0);
        // Vary face so reserves differ (with zero premium and no lapses the
        // simplified model's claims stream is qx × face × inforce — account
        // value alone cannot distinguish policies).
        for (i, p) in policies.iter_mut().enumerate() {
            p.input.face_amount = 150_000.0 + i as f64 * 10_000.0;
        }
        let mut batches = partition_policies("block_s", 12, &policies, 25, 100);
        assert_eq!(batches.len(), 1);
        batches[0].mortality_table = LocalDispatcher::default_mortality_table();
        let scenario_template = actuarial_math::scenario::ScenarioConfig::goes_style_prescribed();
        // aggregate-gpvad-reserve: the batch's stochastic reserve is starting
        // assets + GPVAD on the aggregate cash flow. A portfolio worth $10.5M
        // against twenty paid-up policies is over-funded — VM-20's model-start
        // evaluation point binds and the reserve is exactly zero, which is the
        // statistic working, not a defect. Seed the roll-forward with a modest
        // portfolio so the deficiency is live and the allocation is exercised.
        batches[0].asset_context = Some(AlAssetContext {
            portfolio: actuarial_math::gpu::RollForwardPortfolio {
                total_par: 100_000.0,
                weighted_avg_coupon: 0.045,
                weighted_avg_maturity: 120.0,
                cash: 5_000.0,
                mbs_fraction: 0.0,
                cash_target_fraction: 0.02,
                credit_spread: 0.01,
            },
            credited_rate_strategy: actuarial_math::gpu::CreditedRateStrategyType::PriorMonthEarned,
            estimated_net_cash_flow: 0.0,
            runoff_factor: 0.998,
            initial_factors: [0.02, 0.01, 0.005],
            credit_spread: 0.01,
            scenario_template,
        });
        batches[0].params.max_months = 240;

        // Pre-flight: the overridden scenario config must be generator-valid
        // (surfaces the concrete validation error if not).
        {
            let ctx = batches[0].asset_context.as_ref().unwrap();
            let mut probe = ctx.scenario_template.clone();
            probe.initial_factors = ctx.initial_factors;
            probe.num_scenarios = batches[0].num_scenarios.max(1);
            probe.projection_months = batches[0].params.max_months;
            actuarial_math::scenario::ScenarioGenerator::new(probe)
                .expect("scenario template must be generator-valid");
        }

        let dispatcher = LocalDispatcher::default();
        let results = dispatcher.dispatch(batches);
        assert_eq!(results.len(), 1);
        let reserves = results[0]
            .policy_reserves
            .get("stochastic")
            .expect("stochastic key");
        assert_eq!(reserves.len(), 20);
        // The batch's aggregate GPVAD reserve, allocated AV pro rata: every
        // share finite and positive (paid-up policies with NAR run a real
        // deficiency against a modest portfolio), varying with account value
        // (the placeholder era returned det × 1.1).
        assert!(reserves.iter().all(|(_, r)| r.is_finite() && *r > 0.0));
        let first = reserves[0].1;
        assert!(
            reserves.iter().any(|(_, r)| (r - first).abs() > 1e-6),
            "allocations must vary across policies"
        );
    }

    /// A stochastic batch WITHOUT an asset context is an error: empty
    /// result, used_gpu = false — never placeholder numbers.
    #[test]
    fn stochastic_batch_without_context_returns_empty() {
        let policies = make_policies(5, 1.0);
        let batches = partition_policies("block_e", 12, &policies, 10, 100);
        let dispatcher = LocalDispatcher::default();
        let results = dispatcher.dispatch(batches);
        assert_eq!(results.len(), 1);
        assert!(results[0].policy_reserves.is_empty());
        assert!(!results[0].used_gpu);
    }

    /// Deterministic batches run the f64 reference pair projection.
    #[test]
    fn deterministic_batch_matches_f64_reference() {
        let policies = make_policies(3, 0.0);
        let mut batches = partition_policies("block_d", 12, &policies, 0, 100);
        batches[0].mortality_table = LocalDispatcher::default_mortality_table();
        let dispatcher = LocalDispatcher::default();
        let results = dispatcher.dispatch(batches);
        let reserves = results[0]
            .policy_reserves
            .get("deterministic")
            .expect("deterministic key");

        // Recompute one policy directly through the reference.
        let p = &policies[0];
        let params = BatchProjectionParams::default();
        let mortality = LocalDispatcher::default_mortality_table();
        let pair_params = PairProjectionParams {
            mortality_table: &mortality,
            corridor_factor: params.corridor_factor,
            expense_rate_monthly: params.expense_rate_monthly,
            ..Default::default()
        };
        let discount = precompute_discount_factors(params.discount_rate_annual, params.max_months);
        let credited = ((1.0 + params.credited_rate_annual).powf(1.0 / 12.0) - 1.0) as f32;
        let flat = vec![credited; params.max_months as usize];
        let expected = project_pair_reserve_f64(&p.input, &flat, &discount, &pair_params).reserve;
        assert!((reserves[0].1 - expected).abs() < 1e-12);
        assert!(expected > 0.0);
    }

    /// Wire back-compat: a pre-feature batch JSON (no params/tables/
    /// policy_month) still deserializes.
    #[test]
    fn old_wire_format_still_parses() {
        let json = r#"{
            "batch_id": "b1", "block_id": "blk", "alm_month": 3,
            "policies": [{
                "policy_id": "P1", "account_value": 1000.0,
                "face_amount": 100000.0, "premium_monthly": 50.0,
                "attained_age_months": 600, "remaining_months": 300,
                "stochastic": false
            }],
            "requires_stochastic": false, "num_scenarios": 0
        }"#;
        let batch: ReserveBatch = serde_json::from_str(json).expect("old format parses");
        assert_eq!(batch.policies[0].input.policy_month, 0);
        assert_eq!(batch.policies[0].input.weight, 1.0);
        assert_eq!(batch.params.max_months, 600);
        assert!(batch.mortality_table.is_empty());
    }

    #[test]
    fn fractional_inforce_weights_simplified_kernel_inside_gpvad_with_positive_a0() {
        let make_batch = |inforce: f64| {
            let snap = PolicySnapshot {
                policy_id: "P_HALF".to_string(),
                stochastic: true,
                cell_index: 0,
                input: UlPolicyInputF64 {
                    account_value: 20_000.0,
                    face_amount: 500_000.0,
                    premium_monthly: 0.0,
                    attained_age_months: 780, // age 65
                    remaining_months: 360,
                    policy_month: 24,
                    weight: inforce,
                    ..Default::default()
                },
            };
            let mut batches = partition_policies("block_frac", 12, &[snap], 16, 100);
            batches[0].mortality_table = LocalDispatcher::default_mortality_table();
            batches[0].asset_context = Some(AlAssetContext {
                portfolio: actuarial_math::gpu::RollForwardPortfolio {
                    total_par: 10_000.0,
                    weighted_avg_coupon: 0.04,
                    weighted_avg_maturity: 60.0,
                    cash: 5_000.0, // A_0 = 15,000 > 0
                    mbs_fraction: 0.0,
                    cash_target_fraction: 0.02,
                    credit_spread: 0.01,
                },
                credited_rate_strategy:
                    actuarial_math::gpu::CreditedRateStrategyType::PriorMonthEarned,
                estimated_net_cash_flow: 0.0,
                runoff_factor: 0.998,
                initial_factors: [0.02, 0.01, 0.005],
                credit_spread: 0.01,
                scenario_template: actuarial_math::scenario::ScenarioConfig::goes_style_prescribed(
                ),
            });
            batches[0].params.max_months = 240;
            batches
        };

        let dispatcher = LocalDispatcher::default();
        let half_batches = make_batch(0.5);
        let half_results = dispatcher.dispatch(half_batches.clone());
        let half_reserve = half_results[0].policy_reserves["stochastic"][0].1;

        let full_results = dispatcher.dispatch(make_batch(1.0));
        let full_reserve = full_results[0].policy_reserves["stochastic"][0].1;

        // Direct call to the simplified aggregate kernel at weight = 0.5 with the same A_0 > 0.
        let b = &half_batches[0];
        let ctx = b.asset_context.as_ref().unwrap();
        let mut scen_cfg = ctx.scenario_template.clone();
        scen_cfg.initial_factors = ctx.initial_factors;
        scen_cfg.num_scenarios = b.num_scenarios.max(1);
        scen_cfg.projection_months = b.params.max_months;
        let scenarios = actuarial_math::scenario::ScenarioGenerator::new(scen_cfg)
            .unwrap()
            .generate();
        let rate_paths = actuarial_math::gpu::al_rate_paths::generate_al_credited_rate_paths(
            &scenarios,
            &AlRatePathConfig {
                portfolio: ctx.portfolio.clone(),
                credited_rate_strategy: ctx.credited_rate_strategy.clone(),
                estimated_net_cash_flow: ctx.estimated_net_cash_flow,
                runoff_factor: ctx.runoff_factor,
            },
            b.params.max_months,
            false,
        );
        let paths = AggregateReservePaths::from_scenario_major(
            &rate_paths.credited_rates,
            &rate_paths.earned_rates,
            vm20_sr_discount_table(&scenarios, b.params.max_months),
            DiscountPathSource::Vm20Treasury105,
            b.num_scenarios.max(1),
            b.params.max_months,
        );
        let direct_canonical = UlPolicyInputF64 {
            account_value: 20_000.0,
            face_amount: 500_000.0,
            premium_monthly: 0.0,
            attained_age_months: 780,
            remaining_months: 360,
            policy_month: 24,
            weight: 0.5,
            ..Default::default()
        };
        let direct_input = direct_canonical.to_gpu_f32();
        let mortality = LocalDispatcher::default_mortality_table();
        let gpu_cfg = GpuInnerLoopConfig {
            num_scenarios: b.num_scenarios.max(1),
            max_months: b.params.max_months,
            discount_rate: b.params.discount_rate_annual,
            corridor_factor: b.params.corridor_factor,
            expense_rate_monthly: b.params.expense_rate_monthly,
            cte_level: b.params.cte_level,
            allow_cpu_fallback: true,
            cpu_threshold: 0,
            starting_assets: StartingAssets::explicit(ctx.portfolio.total_value()),
            ..Default::default()
        };
        let direct = LocalDispatcher::default()
            .run_liability_phase(
                KernelId::UlStandard,
                &[direct_canonical],
                &[direct_input],
                &paths,
                &mortality,
                &[],
                &gpu_cfg,
            )
            .expect("direct liability phase succeeds");

        assert!(
            (half_reserve - direct.allocated_policy_reserves[0]).abs() < 1e-9,
            "LocalDispatcher at inforce=0.5 ({half_reserve}) must match direct kernel at weight=0.5 ({})",
            direct.allocated_policy_reserves[0],
        );
        // Because A_0 = 15,000 > 0 is fixed block assets, R(weight=0.5) != 0.5 * R(weight=1.0).
        assert!(
            (half_reserve - 0.5 * full_reserve).abs() > 100.0,
            "with A_0 > 0, weight=0.5 reserve ({half_reserve}) must differ from 0.5 * weight=1.0 ({})",
            0.5 * full_reserve,
        );
    }

    #[test]
    fn remote_round_robin_rotates_across_dispatch_calls() {
        // The ALM pre-pass dispatches one batch per call; the cursor must
        // persist across calls or every batch lands on the first worker.
        let dispatcher = RemoteDispatcher::new(vec![
            "http://worker-a:9090".to_string(),
            "http://worker-b:9090".to_string(),
        ]);
        let picks: Vec<&str> = (0..4).map(|_| dispatcher.next_url()).collect();
        assert_eq!(
            picks,
            [
                "http://worker-a:9090",
                "http://worker-b:9090",
                "http://worker-a:9090",
                "http://worker-b:9090",
            ],
        );
    }

    #[test]
    fn local_dispatcher_stamps_non_empty_worker_id() {
        let default_disp = LocalDispatcher::default();
        assert!(!default_disp.worker_id().is_empty());

        let custom = LocalDispatcher::with_worker_id("gpu-node-01:9090");
        let policies = make_policies(10, 0.5);
        let mut batches = partition_policies("wid_blk", 0, &policies, 10, 100);
        populate_synthetic_asset_context(&mut batches);
        let results = custom.dispatch(batches);
        assert_eq!(results.len(), 2);
        for res in &results {
            assert_eq!(res.worker_id, "gpu-node-01:9090");
        }
    }

    #[test]
    fn heterogeneous_assumption_cells_preserve_single_block_a0_and_per_cell_qx() {
        // Two heterogeneous policies in ONE block: Cell 0 (low mortality) and
        // Cell 1 (3x higher mortality + non-zero lapse). Must compute inside a
        // single whole-block aggregate GPVAD with ONE starting asset pool A_0.
        let low_mort = LocalDispatcher::default_mortality_table();
        let high_mort: Vec<f32> = low_mort.iter().map(|&q| (q * 3.0).min(0.95)).collect();
        let lapse_cell_1 = vec![0.002f32; 720];

        let p0 = PolicySnapshot {
            policy_id: "CELL0_M_NS".to_string(),
            stochastic: true,
            cell_index: 0,
            input: UlPolicyInputF64 {
                account_value: 25_000.0,
                face_amount: 400_000.0,
                premium_monthly: 0.0,
                attained_age_months: 720,
                remaining_months: 480,
                policy_month: 12,
                weight: 1.0,
                ..Default::default()
            },
        };
        let p1 = PolicySnapshot {
            policy_id: "CELL1_F_SM".to_string(),
            stochastic: true,
            cell_index: 1,
            input: UlPolicyInputF64 {
                account_value: 25_000.0,
                face_amount: 400_000.0,
                premium_monthly: 0.0,
                attained_age_months: 720,
                remaining_months: 480,
                policy_month: 12,
                weight: 1.0,
                ..Default::default()
            },
        };

        let mut hetero_batches =
            partition_policies("hetero_blk", 12, &[p0.clone(), p1.clone()], 20, 100);
        populate_synthetic_asset_context(&mut hetero_batches);
        hetero_batches[0].params.max_months = 240;
        hetero_batches[0].mortality_table = low_mort.clone();
        hetero_batches[0].assumption_cells = vec![
            BatchAssumptionCell {
                cell_key: "UL_M_NS".to_string(),
                mortality_table: low_mort.clone(),
                aux: AuxTableSet::default(),
                ..Default::default()
            },
            BatchAssumptionCell {
                cell_key: "UL_F_SM".to_string(),
                mortality_table: high_mort.clone(),
                aux: AuxTableSet {
                    lapse_table: lapse_cell_1.clone(),
                    ..Default::default()
                },
                ..Default::default()
            },
        ];

        // Round-trip through JSON to verify serde compatibility.
        let wire = serde_json::to_string(&hetero_batches[0]).expect("serialize hetero batch");
        let parsed: ReserveBatch = serde_json::from_str(&wire).expect("deserialize hetero batch");
        assert_eq!(parsed.assumption_cells.len(), 2);
        assert_eq!(parsed.policies[1].cell_index, 1);

        let disp = LocalDispatcher::default();
        let hetero_res = disp.dispatch(vec![parsed]);
        let hetero_total: f64 = hetero_res[0].policy_reserves["stochastic"]
            .iter()
            .map(|(_, r)| *r)
            .sum();

        // Compare against collapsed single-cell (both policies wrongly using cell 0):
        let mut collapsed = hetero_batches[0].clone();
        collapsed.assumption_cells.clear();
        for p in &mut collapsed.policies {
            p.cell_index = 0;
        }
        let collapsed_res = disp.dispatch(vec![collapsed]);
        let collapsed_total: f64 = collapsed_res[0].policy_reserves["stochastic"]
            .iter()
            .map(|(_, r)| *r)
            .sum();

        assert!(
            (hetero_total - collapsed_total).abs() > 1_000.0,
            "heterogeneous cell tables ({hetero_total}) must differ materially from collapsed cell-0 ({collapsed_total})"
        );

        // Compare against falsely splitting into 2 batches that each claim 100% of A_0:
        let mut split_a = hetero_batches[0].clone();
        split_a.policies = vec![p0];
        let mut split_b = hetero_batches[0].clone();
        split_b.policies = vec![p1];
        let split_res = disp.dispatch(vec![split_a, split_b]);
        let split_sum: f64 = split_res
            .iter()
            .flat_map(|r| r.policy_reserves["stochastic"].iter())
            .map(|(_, v)| *v)
            .sum();
        assert!(
            (hetero_total - split_sum).abs() > 100.0,
            "single-block A_0 reserve ({hetero_total}) must not equal double-counted split A_0 sum ({split_sum})"
        );
    }

    #[test]
    fn hybrid_dispatcher_atomic_in_flight_routes_whole_blocks_and_releases() {
        let local = LocalDispatcher::default();
        // Limit = 50 stochastic policies locally.
        assert_eq!(local.in_flight_stochastic(), 0);
        let g1 = local
            .try_reserve_stochastic(30, 50)
            .expect("first 30-policy block fits in limit 50");
        assert_eq!(local.in_flight_stochastic(), 30);

        // A second concurrent 30-policy block exceeds remaining capacity (30 + 30 > 50)
        // and must NOT split or over-commit local capacity.
        assert!(
            local.try_reserve_stochastic(30, 50).is_none(),
            "second 30-policy block must overflow whole-block to remote"
        );
        // A 20-policy block still fits (30 + 20 == 50).
        let g2 = local
            .try_reserve_stochastic(20, 50)
            .expect("20-policy block fits exact remaining capacity");
        assert_eq!(local.in_flight_stochastic(), 50);

        drop(g1);
        assert_eq!(local.in_flight_stochastic(), 20);
        drop(g2);
        assert_eq!(local.in_flight_stochastic(), 0);
    }

    #[test]
    fn remote_failover_selects_distinct_worker_even_under_interleaved_cursor() {
        let dispatcher = RemoteDispatcher::new(vec![
            "http://worker-0:9090".to_string(),
            "http://worker-1:9090".to_string(),
        ]);
        let (p_idx, p_url) = dispatcher.next_indexed_url();
        assert_eq!(p_idx, 0);
        assert_eq!(p_url, "http://worker-0:9090");

        // Simulate a concurrent thread advancing next_worker to 1 so the next
        // raw fetch_add wraps back to index 0 (worker-0).
        let (_, interleaved) = dispatcher.next_indexed_url();
        assert_eq!(interleaved, "http://worker-1:9090");

        // Failover for primary_idx = 0 must still pick worker-1, never worker-0!
        let fb = dispatcher
            .failover_url(p_idx)
            .expect("2 workers -> failover available");
        assert_eq!(fb, "http://worker-1:9090");
    }

    #[test]
    fn missing_mortality_table_returns_empty_result_instead_of_fabricating_makeham() {
        let local = LocalDispatcher::default();
        let det_policies = make_policies(2, 0.0);
        let det_batches = partition_policies("no-mort-det", 0, &det_policies, 0, 100);
        let det_results = local.dispatch(det_batches);
        assert_eq!(det_results.len(), 1);
        assert!(
            det_results[0].policy_reserves.is_empty(),
            "deterministic batch without mortality_table must return empty result"
        );

        let stoch_policies = make_policies(2, 1.0);
        let mut stoch_batches = partition_policies("no-mort-stoch", 0, &stoch_policies, 4, 100);
        stoch_batches[0].asset_context = Some(AlAssetContext {
            portfolio: actuarial_math::gpu::RollForwardPortfolio {
                total_par: 100_000.0,
                weighted_avg_coupon: 0.045,
                weighted_avg_maturity: 120.0,
                cash: 5_000.0,
                mbs_fraction: 0.0,
                cash_target_fraction: 0.02,
                credit_spread: 0.01,
            },
            credited_rate_strategy: actuarial_math::gpu::CreditedRateStrategyType::PriorMonthEarned,
            estimated_net_cash_flow: 0.0,
            runoff_factor: 0.998,
            initial_factors: [0.02, 0.01, 0.005],
            credit_spread: 0.01,
            scenario_template: actuarial_math::scenario::ScenarioConfig::goes_style_prescribed(),
        });
        let stoch_results = local.dispatch(stoch_batches);
        assert_eq!(stoch_results.len(), 1);
        assert!(
            stoch_results[0].policy_reserves.is_empty(),
            "stochastic batch without mortality_table must return empty result"
        );
    }

    #[test]
    fn remote_dispatcher_has_gpu_is_not_hardcoded_true() {
        let empty = RemoteDispatcher::new(Vec::new());
        assert!(!empty.has_gpu());
        assert!(!empty.has_local_gpu());

        let unprobed = RemoteDispatcher::new(vec!["http://worker-0:9090".to_string()]);
        assert!(
            !unprobed.has_gpu(),
            "RemoteDispatcher must not claim GPU capability before observing a GPU worker"
        );
        assert!(!unprobed.has_local_gpu());

        // Even once a remote worker reports `used_gpu = true`, a RemoteDispatcher
        // has NO local GPU on the coordinator (#478).
        unprobed.observed_gpu.store(true, Ordering::Relaxed);
        assert!(unprobed.has_gpu());
        assert!(
            !unprobed.has_local_gpu(),
            "RemoteDispatcher::has_local_gpu() must remain false even after observing remote GPU workers"
        );

        let local_gpu = LocalDispatcher::default().with_use_gpu(true);
        assert!(local_gpu.has_local_gpu());
        let local_cpu = LocalDispatcher::default();
        assert!(!local_cpu.has_local_gpu());
        let hybrid_cpu_local = HybridDispatcher::new(local_cpu, unprobed, 16);
        assert!(!hybrid_cpu_local.has_local_gpu());
    }

    #[test]
    fn select_reserve_model_tier_honors_valuation_horizon() {
        use actuarial_math::gpvad::ReserveModelTier;

        // Inside the 5-year (60-month) liquidity-planning window -> FullEngine
        assert_eq!(
            select_reserve_model_tier(0, Some(60), true),
            ReserveModelTier::FullEngine
        );
        assert_eq!(
            select_reserve_model_tier(36, Some(60), true),
            ReserveModelTier::FullEngine
        );
        assert_eq!(
            select_reserve_model_tier(60, Some(60), true),
            ReserveModelTier::FullEngine
        );
        // Beyond the horizon -> SimplifiedKernel
        assert_eq!(
            select_reserve_model_tier(61, Some(60), true),
            ReserveModelTier::SimplifiedKernel
        );
        assert_eq!(
            select_reserve_model_tier(240, Some(60), true),
            ReserveModelTier::SimplifiedKernel
        );
        // No horizon set with kernel eligible -> SimplifiedKernel
        assert_eq!(
            select_reserve_model_tier(1, None, true),
            ReserveModelTier::SimplifiedKernel
        );
        // Kernel ineligible -> always FullEngine regardless of horizon
        assert_eq!(
            select_reserve_model_tier(240, Some(60), false),
            ReserveModelTier::FullEngine
        );
        assert_eq!(
            select_reserve_model_tier(240, None, false),
            ReserveModelTier::FullEngine
        );
    }

    #[test]
    fn model_tier_serde_round_trip_and_default() {
        use actuarial_math::gpvad::ReserveModelTier;

        let full_json = serde_json::to_string(&ReserveModelTier::FullEngine).unwrap();
        assert_eq!(full_json, "\"full_engine\"");
        let simp_json = serde_json::to_string(&ReserveModelTier::SimplifiedKernel).unwrap();
        assert_eq!(simp_json, "\"simplified_kernel\"");

        // Legacy ReserveMovement JSON without model_tier defaults cleanly to FullEngine.
        let legacy_json =
            r#"{"release":1.0,"accrual":2.0,"true_up":0.0,"fired":1,"carried":0,"carried_flat":0}"#;
        let movement: crate::alm::types::ReserveMovement =
            serde_json::from_str(legacy_json).unwrap();
        assert_eq!(movement.model_tier, ReserveModelTier::FullEngine);
    }

    #[test]
    fn local_dispatcher_propagates_kernel_mechanics_and_tables() {
        let disp = LocalDispatcher::default();
        let mort = LocalDispatcher::default_mortality_table();
        let lapse = vec![0.008_f32; 720];

        let base_snap = PolicySnapshot {
            policy_id: "MECH_P1".to_string(),
            stochastic: false,
            cell_index: 0,
            input: UlPolicyInputF64 {
                account_value: 40_000.0,
                face_amount: 100_000.0,
                premium_monthly: 0.0,
                attained_age_months: 55 * 12,
                remaining_months: 360,
                policy_month: 0,
                weight: 1.0,
                ..Default::default()
            },
        };

        let mut base_batches =
            partition_policies("mech_det", 0, std::slice::from_ref(&base_snap), 0, 100);
        base_batches[0].mortality_table = mort.clone();
        base_batches[0].aux.lapse_table = lapse.clone();
        base_batches[0].params.max_months = 240;

        let base_res = disp.dispatch(base_batches.clone())[0].policy_reserves["deterministic"][0].1;

        // 1. Surrender charge table must change deterministic reserve (lower surrender payout -> lower reserve)
        let mut sc_batches = base_batches.clone();
        sc_batches[0].aux.surrender_charge_table = vec![0.15_f32; 120];
        let sc_res = disp.dispatch(sc_batches)[0].policy_reserves["deterministic"][0].1;
        assert!(
            sc_res < base_res - 10.0,
            "surrender_charge_table must reduce deterministic reserve (sc={sc_res}, base={base_res})"
        );

        // 2. Corridor table > 1.0 must raise death benefit and reserve
        let mut corr_batches = base_batches.clone();
        corr_batches[0].aux.corridor_table = vec![2.5_f32; 122];
        let corr_res = disp.dispatch(corr_batches)[0].policy_reserves["deterministic"][0].1;
        assert!(
            corr_res > base_res + 10.0,
            "corridor_table must raise deterministic reserve (corr={corr_res}, base={base_res})"
        );

        // 3. PolicySnapshot IncreasingB db_option must raise death benefit and reserve
        let mut inc_snap = base_snap.clone();
        inc_snap.input.db_option = 1;
        let mut inc_batches = base_batches.clone();
        inc_batches[0].policies = vec![inc_snap];
        let inc_res = disp.dispatch(inc_batches)[0].policy_reserves["deterministic"][0].1;
        assert!(
            inc_res > base_res + 10.0,
            "PolicySnapshot db_option=1 must raise deterministic reserve (inc={inc_res}, base={base_res})"
        );

        // 4. Distinct higher coi_table must drain AV faster and change reserve
        let mut coi_batches = base_batches.clone();
        coi_batches[0].aux.coi_table = vec![0.005_f32; 1440];
        let coi_res = disp.dispatch(coi_batches)[0].policy_reserves["deterministic"][0].1;
        assert!(
            (coi_res - base_res).abs() > 10.0,
            "distinct coi_table must change deterministic reserve (coi={coi_res}, base={base_res})"
        );

        // 5. Stochastic path propagates surrender_charge_table & PolicySnapshot mechanics
        let mut stoch_snap = base_snap;
        stoch_snap.stochastic = true;
        let mut stoch_base = partition_policies("mech_stoch", 0, &[stoch_snap], 10, 100);
        stoch_base[0].mortality_table = mort;
        stoch_base[0].aux.lapse_table = lapse;
        stoch_base[0].params.max_months = 120;
        populate_synthetic_asset_context(&mut stoch_base);

        let mut stoch_sc = stoch_base.clone();
        stoch_sc[0].aux.surrender_charge_table = vec![0.20_f32; 120];
        let stoch_base_res = disp.dispatch(stoch_base)[0].policy_reserves["stochastic"][0].1;
        let stoch_sc_res = disp.dispatch(stoch_sc)[0].policy_reserves["stochastic"][0].1;
        assert!(
            (stoch_sc_res - stoch_base_res).abs() > 1.0,
            "stochastic LocalDispatcher must propagate surrender_charge_table (sc={stoch_sc_res}, base={stoch_base_res})"
        );
    }

    #[test]
    fn empty_cell_tables_do_not_inherit_cell_zero_batch_tables() {
        let mort = LocalDispatcher::default_mortality_table();
        let sc_cell0 = vec![0.20_f32; 60];
        let corr_cell0 = vec![2.50_f32; 122];
        let coi_cell0 = vec![0.005_f32; 1440];

        let mut batches = partition_policies("iso_blk", 0, &make_policies(2, 0.0), 0, 100);
        batches[0].mortality_table = mort.clone();
        batches[0].aux.surrender_charge_table = sc_cell0.clone();
        batches[0].aux.corridor_table = corr_cell0.clone();
        batches[0].aux.coi_table = coi_cell0.clone();
        batches[0].params.coi_discount_rate_monthly = 0.003;
        batches[0].assumption_cells = vec![
            BatchAssumptionCell {
                cell_key: "CELL_0".to_string(),
                mortality_table: mort.clone(),
                aux: AuxTableSet {
                    surrender_charge_table: sc_cell0,
                    corridor_table: corr_cell0,
                    coi_table: coi_cell0,
                    ..Default::default()
                },
                coi_discount_rate_monthly: 0.003,
                ..Default::default()
            },
            BatchAssumptionCell {
                cell_key: "CELL_1_FLAT_SC".to_string(),
                mortality_table: mort,
                ..Default::default()
            },
        ];

        let cell0 = LocalDispatcher::resolve_cell_tables(&batches[0], 0).unwrap();
        assert!(!cell0.aux.surrender_charge_table.is_empty());
        assert!(!cell0.aux.corridor_table.is_empty());
        assert!(!cell0.aux.coi_table.is_empty());
        assert!((cell0.coi_discount_rate_monthly - 0.003).abs() < 1e-12);

        let cell1 = LocalDispatcher::resolve_cell_tables(&batches[0], 1).unwrap();
        assert!(
            cell1.aux.surrender_charge_table.is_empty(),
            "cell 1 must not inherit cell 0's surrender_charge_table"
        );
        assert!(
            cell1.aux.corridor_table.is_empty(),
            "cell 1 must not inherit cell 0's corridor_table"
        );
        assert!(
            cell1.aux.coi_table.is_empty(),
            "cell 1 must not inherit cell 0's coi_table"
        );
        assert_eq!(
            cell1.coi_discount_rate_monthly, 0.0,
            "cell 1 must not inherit cell 0's coi_discount_rate_monthly"
        );
    }

    fn full_populated_policy(idx: usize) -> PolicySnapshot {
        PolicySnapshot {
            policy_id: format!("POL_{idx:06}"),
            stochastic: idx.is_multiple_of(2),
            cell_index: idx % 3,
            input: UlPolicyInputF64 {
                account_value: 12_345.67 + idx as f64,
                face_amount: 250_000.0,
                premium_monthly: 425.5,
                attained_age_months: 540 + (idx as u32 % 120),
                remaining_months: 360,
                policy_month: 24,
                weight: 0.9875,
                table_cell_index: 0,
                shadow_av: 15_000.0,
                shadow_rate_monthly: 0.0025,
                has_nlg: 2,
                loan_balance: 1_250.25,
                loan_rate_monthly: 0.004,
                db_option: 1,
                expense_per_policy_monthly: 7.5,
                expense_per_unit_monthly: 0.12,
                premium_load_pct: 0.05,
                guaranteed_rate_monthly: 0.002466,
                crediting_spread_monthly: 0.0005,
                premium_interval_months: 12,
                basic_nlg_period_months: 240,
                basic_nlg_mmp: 180.0,
                basic_nlg_credited: 3_600.0,
                basic_nlg_required: 3_200.0,
                nlg_accum_value: 2_400.0,
                nlg_accum_rate_monthly: 0.002466,
                nlg_guarantee_months: 1200,
                nlg_flags: 1 | 8,
                loan_accrued_interest: 125.0,
                loaned_av: 5_000.0,
                loan_credited_rate_monthly: 0.003274,
                loan_mode: 2,
                loan_utilization_rate: 0.25,
                preferred_loan_after_year: 10,
                preferred_loan_rate_monthly: 0.003274,
                preferred_loan_credited_rate_monthly: 0.003274,
            },
        }
    }

    fn sample_table_set() -> TableSet {
        TableSet {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            kernel_id: KernelId::UlStandard,
            schema_fingerprint: UL_SCHEMA_FINGERPRINT,
            mortality_table: LocalDispatcher::default_mortality_table(),
            aux: AuxTableSet {
                lapse_table: vec![0.004_f32; 720],
                surrender_charge_table: vec![0.10_f32; 120],
                corridor_table: vec![2.5_f32; 122],
                coi_table: vec![0.002_f32; 1440],
                charge_per_policy_table: vec![10.0_f32; 24],
                charge_per_unit_table: vec![0.1_f32; 24],
                premium_load_table: vec![0.05_f32; 24],
                expense_rate_av_table: vec![0.0005_f32; 24],
                banded_coi_table: vec![100_000.0, 1.0, 500_000.0, 0.95, 0.0, 0.90],
                nlg_schedule_table: vec![2_400.0, 4_900.0, 7_500.0],
            },
            assumption_cells: vec![
                BatchAssumptionCell {
                    cell_key: "CELL_A".to_string(),
                    mortality_table: LocalDispatcher::default_mortality_table(),
                    aux: AuxTableSet {
                        lapse_table: vec![0.003_f32; 60],
                        banded_coi_table: vec![100_000.0, 1.0, 0.0, 0.9],
                        nlg_schedule_table: vec![2_400.0, 4_900.0],
                        ..Default::default()
                    },
                    coi_discount_rate_monthly: 0.002,
                    expense_rate_monthly: 0.001,
                },
                BatchAssumptionCell {
                    cell_key: "CELL_B".to_string(),
                    mortality_table: vec![0.003_f32; 1440],
                    aux: AuxTableSet {
                        coi_table: vec![0.004_f32; 1440],
                        ..Default::default()
                    },
                    coi_discount_rate_monthly: 0.0025,
                    expense_rate_monthly: 0.0008,
                },
            ],
        }
    }

    #[test]
    fn table_set_binary_round_trip_and_deterministic_hash() {
        let ts = sample_table_set();
        let (bytes, h1) = ts.to_binary_and_hash();
        let h2 = ts.content_hash();
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);

        let decoded = TableSet::from_binary(&bytes).expect("decode TableSet binary");
        assert_eq!(decoded, ts);

        // Mutating one value must change the content hash.
        let mut modified = ts.clone();
        modified.mortality_table[0] += 0.0001;
        assert_ne!(modified.content_hash(), h1);

        // Bad magic, wrong protocol version, wrong schema fingerprint, truncated buffer, and oversized DoS len must fail cleanly.
        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 0xff;
        assert!(TableSet::from_binary(&bad_magic).is_err());

        let mut bad_proto = bytes.clone();
        bad_proto[8..12].copy_from_slice(&0_u32.to_le_bytes());
        assert!(
            TableSet::from_binary(&bad_proto)
                .unwrap_err()
                .contains("protocol_version")
        );

        let mut bad_kernel = bytes.clone();
        bad_kernel[12..16].copy_from_slice(&99_u32.to_le_bytes());
        assert!(
            TableSet::from_binary(&bad_kernel)
                .unwrap_err()
                .contains("kernel_id")
        );

        let mut bad_fp = bytes.clone();
        bad_fp[16] ^= 0xff;
        assert!(
            TableSet::from_binary(&bad_fp)
                .unwrap_err()
                .contains("schema_fingerprint")
        );

        assert!(TableSet::from_binary(&bytes[..bytes.len() - 4]).is_err());

        // Claim 100M f32 entries right after protocol_version + kernel_id + schema_fingerprint without backing bytes.
        let mut oom_attempt = bytes[..24].to_vec();
        oom_attempt.extend_from_slice(&100_000_000_u32.to_le_bytes());
        assert!(TableSet::from_binary(&oom_attempt).is_err());
    }

    #[test]
    fn reserve_batch_binary_round_trip_preserves_all_policy_fields() {
        let ts = sample_table_set();
        let batch = ReserveBatch {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            kernel_id: KernelId::UlStandard,
            schema_fingerprint: UL_SCHEMA_FINGERPRINT,
            batch_id: "bin_rt_01".to_string(),
            block_id: "blk_bin".to_string(),
            alm_month: 24,
            policies: vec![full_populated_policy(0), full_populated_policy(1)],
            requires_stochastic: true,
            num_scenarios: 50,
            asset_context: Some(AlAssetContext::synthetic_for_policies(&[
                full_populated_policy(0),
            ])),
            params: BatchProjectionParams::default(),
            mortality_table: ts.mortality_table.clone(),
            aux: ts.aux.clone(),
            assumption_cells: ts.assumption_cells.clone(),
            table_set_id: Some(ts.content_hash()),
            resolved_tables: None,
            ul_greeks: None,
        };

        // 1. Inline tables included: full batch survives round-trip.
        let inline_bytes = batch.to_binary(true).expect("encode inline");
        let decoded_inline = ReserveBatch::from_binary(&inline_bytes).expect("decode inline");
        assert_eq!(decoded_inline.protocol_version, batch.protocol_version);
        assert_eq!(decoded_inline.kernel_id, batch.kernel_id);
        assert_eq!(decoded_inline.schema_fingerprint, batch.schema_fingerprint);
        assert_eq!(decoded_inline.batch_id, batch.batch_id);
        assert_eq!(decoded_inline.block_id, batch.block_id);
        assert_eq!(decoded_inline.alm_month, batch.alm_month);
        assert_eq!(decoded_inline.table_set_id, batch.table_set_id);
        assert_eq!(decoded_inline.policies.len(), 2);
        assert_eq!(decoded_inline.mortality_table, batch.mortality_table);
        assert_eq!(
            decoded_inline.aux.nlg_schedule_table,
            batch.aux.nlg_schedule_table
        );
        assert_eq!(decoded_inline.assumption_cells, batch.assumption_cells);
        assert_eq!(
            serde_json::to_value(&decoded_inline.policies).unwrap(),
            serde_json::to_value(&batch.policies).unwrap()
        );

        // Unknown kernel_id tag in ReserveBatch binary header must fail cleanly.
        let mut bad_kernel = inline_bytes.clone();
        bad_kernel[12..16].copy_from_slice(&42_u32.to_le_bytes());
        assert!(
            ReserveBatch::from_binary(&bad_kernel)
                .unwrap_err()
                .contains("kernel_id")
        );

        // Corrupted schema_fingerprint in ReserveBatch binary header must fail cleanly.
        let mut bad_fp = inline_bytes.clone();
        bad_fp[16] ^= 0xff;
        assert!(
            ReserveBatch::from_binary(&bad_fp)
                .unwrap_err()
                .contains("schema_fingerprint")
        );

        // 2. Lean mode omits inline tables and carries table_set_id.
        let lean_bytes = batch
            .to_binary_lean(batch.table_set_id.as_deref())
            .expect("encode lean");
        assert!(lean_bytes.len() < inline_bytes.len());
        let decoded_lean = ReserveBatch::from_binary(&lean_bytes).expect("decode lean");
        assert!(decoded_lean.mortality_table.is_empty());
        assert!(decoded_lean.assumption_cells.is_empty());
        assert_eq!(decoded_lean.table_set_id, batch.table_set_id);
        assert_eq!(decoded_lean.policies.len(), 2);
    }

    #[test]
    fn reserve_batch_binary_100k_policies_fits_under_64mib() {
        let ts = sample_table_set();
        let hash = ts.content_hash();
        let policies: Vec<PolicySnapshot> = (0..100_000).map(full_populated_policy).collect();
        let batch = ReserveBatch {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            kernel_id: KernelId::UlStandard,
            schema_fingerprint: UL_SCHEMA_FINGERPRINT,
            batch_id: "100k_bin".to_string(),
            block_id: "blk_100k".to_string(),
            alm_month: 6,
            policies,
            requires_stochastic: false,
            num_scenarios: 0,
            asset_context: None,
            params: BatchProjectionParams::default(),
            mortality_table: Vec::new(),
            aux: AuxTableSet::default(),
            assumption_cells: Vec::new(),
            table_set_id: Some(hash),
            resolved_tables: Some(Arc::new(ts)),
            ul_greeks: None,
        };

        let json_len = serde_json::to_vec(&batch).unwrap().len();
        let bin_bytes = batch.to_binary_lean(batch.table_set_id.as_deref()).unwrap();
        assert!(
            json_len > 60 * 1024 * 1024,
            "100k-policy lean JSON ({json_len} bytes) should approach/exceed 60 MiB"
        );
        assert!(
            bin_bytes.len() < 25 * 1024 * 1024 && bin_bytes.len() * 3 < json_len,
            "100k-policy lean binary ({} bytes) must stay < 25 MiB and >3x smaller than JSON ({json_len})",
            bin_bytes.len()
        );
        println!(
            "100K_PAYLOAD_SIZES lean_json_bytes={json_len} lean_binary_bytes={} ratio={:.2}x",
            bin_bytes.len(),
            json_len as f64 / bin_bytes.len() as f64
        );
        let decoded = ReserveBatch::from_binary(&bin_bytes).expect("decode 100k binary");
        assert_eq!(decoded.policies.len(), 100_000);
    }

    #[test]
    fn table_set_cache_evicts_oldest_under_entry_and_byte_limits() {
        let cache = TableSetCache::new(2, 1024);
        assert!(cache.is_empty());

        let small = Arc::new(TableSet {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            mortality_table: vec![0.001_f32; 10],
            ..Default::default()
        });
        assert!(cache.insert("h1".to_string(), Arc::clone(&small)));
        assert!(!cache.insert("h1".to_string(), Arc::clone(&small)));
        assert!(cache.insert("h2".to_string(), Arc::clone(&small)));
        assert_eq!(cache.len(), 2);

        // Inserting h3 evicts oldest (h1) due to max_entries = 2.
        assert!(cache.insert("h3".to_string(), Arc::clone(&small)));
        assert_eq!(cache.len(), 2);
        assert!(cache.get("h1").is_none());
        assert!(cache.get("h2").is_some());
        assert!(cache.get("h3").is_some());

        // Byte limit eviction keeps at least 1 newest entry even if that entry exceeds max_bytes.
        let big = Arc::new(TableSet {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            mortality_table: vec![0.001_f32; 500],
            ..Default::default()
        });
        assert!(cache.insert("big".to_string(), big));
        assert_eq!(cache.len(), 1);
        assert!(cache.get("big").is_some());
    }

    #[test]
    fn local_dispatcher_reads_resolved_tables_without_inline_vecs() {
        let ts = Arc::new(sample_table_set());
        let policies = vec![full_populated_policy(0), full_populated_policy(1)];

        let inline_batch = ReserveBatch {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            kernel_id: KernelId::UlStandard,
            schema_fingerprint: UL_SCHEMA_FINGERPRINT,
            batch_id: "inline".to_string(),
            block_id: "blk".to_string(),
            alm_month: 0,
            policies: policies.clone(),
            requires_stochastic: true,
            num_scenarios: 4,
            asset_context: Some(AlAssetContext::synthetic_for_policies(&policies)),
            params: BatchProjectionParams {
                max_months: 60,
                ..Default::default()
            },
            mortality_table: ts.mortality_table.clone(),
            aux: ts.aux.clone(),
            assumption_cells: ts.assumption_cells.clone(),
            table_set_id: None,
            resolved_tables: None,
            ul_greeks: None,
        };

        let resolved_batch = ReserveBatch {
            batch_id: "resolved".to_string(),
            mortality_table: Vec::new(),
            aux: AuxTableSet::default(),
            assumption_cells: Vec::new(),
            table_set_id: Some(ts.content_hash()),
            resolved_tables: Some(Arc::clone(&ts)),
            ..inline_batch.clone()
        };

        let disp = LocalDispatcher::default();
        let r_inline = &disp.dispatch(vec![inline_batch])[0].policy_reserves["stochastic"];
        let r_resolved = &disp.dispatch(vec![resolved_batch])[0].policy_reserves["stochastic"];
        for (a, b) in r_inline.iter().zip(r_resolved.iter()) {
            assert_eq!(a.0, b.0);
            assert_eq!(a.1.to_bits(), b.1.to_bits());
        }
    }

    #[test]
    fn remote_dispatcher_uploads_table_set_once_and_recovers_from_404() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let uploaded = Mutex::new(HashSet::new());
        let worker_cache: Mutex<HashMap<String, TableSet>> = Mutex::new(HashMap::new());
        let put_calls = AtomicUsize::new(0);
        let post_calls = AtomicUsize::new(0);

        let ts = sample_table_set();
        let hash = ts.content_hash();
        let policies = make_policies(4, 0.0);
        let batch = ReserveBatch {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            kernel_id: KernelId::UlStandard,
            schema_fingerprint: UL_SCHEMA_FINGERPRINT,
            batch_id: "rem_1".to_string(),
            block_id: "blk".to_string(),
            alm_month: 0,
            policies,
            requires_stochastic: false,
            num_scenarios: 0,
            asset_context: None,
            params: BatchProjectionParams {
                max_months: 12,
                ..Default::default()
            },
            mortality_table: Vec::new(),
            aux: AuxTableSet::default(),
            assumption_cells: Vec::new(),
            table_set_id: Some(hash.clone()),
            resolved_tables: Some(Arc::new(ts.clone())),
            ul_greeks: None,
        };
        let payload = Bytes::from(batch.to_binary_lean(Some(&hash)).unwrap());

        let run_send = |b: &ReserveBatch, pay: &Bytes| {
            rt.block_on(RemoteDispatcher::send_batch_with_transport(
                &uploaded,
                "http://worker-0:9090",
                &b.batch_id,
                b.kernel_id,
                b.schema_fingerprint,
                Some((&ts, hash.as_str())),
                pay,
                |_base, h, body| {
                    let worker_cache = &worker_cache;
                    let put_calls = &put_calls;
                    let h = h.to_string();
                    async move {
                        put_calls.fetch_add(1, Ordering::Relaxed);
                        let decoded = TableSet::from_binary(&body).unwrap();
                        worker_cache.lock().unwrap().insert(h, decoded);
                        TransportPutResponse::Ok
                    }
                },
                |_base, body| {
                    let worker_cache = &worker_cache;
                    let post_calls = &post_calls;
                    async move {
                        post_calls.fetch_add(1, Ordering::Relaxed);
                        let decoded = ReserveBatch::from_binary(&body).unwrap();
                        assert!(decoded.mortality_table.is_empty());
                        let ts_id = decoded.table_set_id.as_ref().unwrap();
                        let cache_guard = worker_cache.lock().unwrap();
                        let Some(_) = cache_guard.get(ts_id) else {
                            return TransportPostResponse::Error {
                                status: 404,
                                missing_table_set: Some(ts_id.clone()),
                                retryable: false,
                            };
                        };
                        let res = BatchResult {
                            batch_id: decoded.batch_id,
                            policy_reserves: HashMap::new(),
                            elapsed: Duration::ZERO,
                            used_gpu: false,
                            gpu_execution: None,
                            provenance: None,
                            worker_id: "worker-0:9090".to_string(),
                            model_tier: actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
                            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
                            kernel_id: decoded.kernel_id,
                            schema_fingerprint: decoded.schema_fingerprint,
                            ul_greeks: None,
                            ul_greeks_error: None,
                        };
                        TransportPostResponse::Ok(serde_json::to_vec(&res).unwrap())
                    }
                },
            ))
        };

        // Firing 1: uploads once (PUT=1, POST=1).
        assert!(run_send(&batch, &payload).is_ok());
        assert_eq!(put_calls.load(Ordering::Relaxed), 1);
        assert_eq!(post_calls.load(Ordering::Relaxed), 1);

        // Firing 2: hits client+worker caches (PUT=1 still, POST=2).
        assert!(run_send(&batch, &payload).is_ok());
        assert_eq!(put_calls.load(Ordering::Relaxed), 1);
        assert_eq!(post_calls.load(Ordering::Relaxed), 2);

        // Firing 3 after worker restart (worker cache cleared): POST gets 404, auto-re-PUTs once and succeeds.
        worker_cache.lock().unwrap().clear();
        assert!(run_send(&batch, &payload).is_ok());
        assert_eq!(put_calls.load(Ordering::Relaxed), 2);
        assert_eq!(post_calls.load(Ordering::Relaxed), 4);

        // Firing 4 to secondary failover worker: separate worker key triggers one upload to worker-1.
        let secondary_send = rt.block_on(RemoteDispatcher::send_batch_with_transport(
            &uploaded,
            "http://worker-1:9090",
            &batch.batch_id,
            batch.kernel_id,
            batch.schema_fingerprint,
            Some((&ts, hash.as_str())),
            &payload,
            |base, h, body| {
                assert_eq!(base, "http://worker-1:9090");
                let worker_cache = &worker_cache;
                let put_calls = &put_calls;
                let h = h.to_string();
                async move {
                    put_calls.fetch_add(1, Ordering::Relaxed);
                    let decoded = TableSet::from_binary(&body).unwrap();
                    worker_cache.lock().unwrap().insert(h, decoded);
                    TransportPutResponse::Ok
                }
            },
            |_base, body| async move {
                let decoded = ReserveBatch::from_binary(&body).unwrap();
                let res = BatchResult {
                    batch_id: decoded.batch_id,
                    policy_reserves: HashMap::new(),
                    elapsed: Duration::ZERO,
                    used_gpu: false,
                    gpu_execution: None,
                    provenance: None,
                    worker_id: "worker-1:9090".to_string(),
                    model_tier: actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
                    protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
                    kernel_id: decoded.kernel_id,
                    schema_fingerprint: decoded.schema_fingerprint,
                    ul_greeks: None,
                    ul_greeks_error: None,
                };
                TransportPostResponse::Ok(serde_json::to_vec(&res).unwrap())
            },
        ));
        assert_eq!(secondary_send.unwrap().worker_id, "worker-1:9090");
        assert_eq!(put_calls.load(Ordering::Relaxed), 3);

        // Firing 5: worker returns mismatched schema_fingerprint -> RemoteDispatcher rejects (non-retryable).
        let bad_fp_send = rt.block_on(RemoteDispatcher::send_batch_with_transport(
            &uploaded,
            "http://worker-1:9090",
            &batch.batch_id,
            batch.kernel_id,
            batch.schema_fingerprint,
            Some((&ts, hash.as_str())),
            &payload,
            |_base, _h, _body| async { TransportPutResponse::Ok },
            |_base, body| async move {
                let decoded = ReserveBatch::from_binary(&body).unwrap();
                let res = BatchResult {
                    batch_id: decoded.batch_id,
                    policy_reserves: HashMap::new(),
                    elapsed: Duration::ZERO,
                    used_gpu: false,
                    gpu_execution: None,
                    provenance: None,
                    worker_id: "worker-1:9090".to_string(),
                    model_tier: actuarial_math::gpvad::ReserveModelTier::SimplifiedKernel,
                    protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
                    kernel_id: decoded.kernel_id,
                    schema_fingerprint: decoded.schema_fingerprint ^ 0xdead,
                    ul_greeks: None,
                    ul_greeks_error: None,
                };
                TransportPostResponse::Ok(serde_json::to_vec(&res).unwrap())
            },
        ));
        assert!(
            !bad_fp_send.unwrap_err(),
            "mismatched worker schema_fingerprint must be rejected non-retryably"
        );

        // Firing 6: legacy remote stamping, contradictory evidence, duplicate reserves, bad batch_id.
        use BatchGpuExecution as Ev;
        for (ug, ge, kind, expect) in [
            (false, None, "", Ok(Ev::CpuMirror)),
            (true, None, "", Ok(Ev::GpuDispatched)),
            (false, Some(Ev::GpuDispatched), "", Err(false)),
            (true, Some(Ev::CpuMirror), "", Err(false)),
            (true, Some(Ev::GpuDispatched), "dup_pol", Err(false)),
            (true, Some(Ev::GpuDispatched), "bad_bid", Err(false)),
            (true, Some(Ev::GpuDispatched), "bad_kernel", Err(false)),
            (true, Some(Ev::GpuDispatched), "full_engine", Err(false)),
        ] {
            let out = rt.block_on(RemoteDispatcher::send_batch_with_transport(
                &uploaded,
                "http://worker-1:9090",
                &batch.batch_id,
                batch.kernel_id,
                batch.schema_fingerprint,
                Some((&ts, hash.as_str())),
                &payload,
                |_, _, _| async { TransportPutResponse::Ok },
                |_, body| async move {
                    let d = ReserveBatch::from_binary(&body).unwrap();
                    let mut res = LocalDispatcher::default().dispatch(vec![d]).pop().unwrap();
                    (res.used_gpu, res.gpu_execution) = (ug, ge);
                    if kind == "dup_pol" {
                        res.policy_reserves.insert(
                            "stochastic".into(),
                            vec![("P0".into(), 10_000.0), ("P0".into(), 98_765.0)],
                        );
                    } else if kind == "bad_bid" {
                        res.batch_id = "other_batch".into();
                    } else if kind == "bad_kernel" {
                        res.kernel_id = KernelId::Rila;
                        res.schema_fingerprint =
                            KernelRegistry::get(KernelId::Rila).schema_fingerprint;
                    } else if kind == "full_engine" {
                        res.model_tier = actuarial_math::gpvad::ReserveModelTier::FullEngine;
                    }
                    TransportPostResponse::Ok(serde_json::to_vec(&res).unwrap())
                },
            ));
            assert_eq!(out.map(|r| r.gpu_execution.unwrap()), expect, "{kind}");
        }
    }

    #[test]
    fn hybrid_legacy_remote_cpu_is_independent_of_observed_gpu_history() {
        use std::io::{BufRead, BufReader, Read, Write};
        let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", ln.local_addr().unwrap());
        let srv = std::thread::spawn(move || {
            for _ in 0..2 {
                let mut r = BufReader::new(ln.accept().unwrap().0);
                let mut clen = 0usize;
                for l in r.by_ref().lines().map(Result::unwrap) {
                    if l.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = l.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                    {
                        clen = v.trim().parse().unwrap();
                    }
                }
                let mut req = vec![0u8; clen];
                r.read_exact(&mut req).unwrap();
                let b = ReserveBatch::from_binary(&req).unwrap();
                let mut res = LocalDispatcher::default().dispatch(vec![b]).pop().unwrap();
                (res.used_gpu, res.gpu_execution) = (false, None);
                let body = serde_json::to_vec(&res).unwrap();
                let n = body.len();
                let h =
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {n}\r\nConnection: close\r\n\r\n");
                let mut s = r.into_inner();
                s.write_all(h.as_bytes()).unwrap();
                s.write_all(&body).unwrap();
            }
        });
        let loc = LocalDispatcher::default().with_use_gpu(true);
        let hyb = HybridDispatcher::new(loc, RemoteDispatcher::new(vec![url]), 0);
        for obs in [false, true] {
            hyb.remote.set_observed_gpu_for_test(obs);
            let b = partition_policies("h", 0, &make_policies(1, 1.0), 4, 10);
            assert_eq!(
                hyb.dispatch(b)[0].gpu_execution,
                Some(BatchGpuExecution::CpuMirror)
            );
        }
        srv.join().unwrap();
    }

    #[test]
    fn local_dispatcher_defaults_to_cpu_and_opt_in_enables_gpu() {
        let default_disp = LocalDispatcher::default();
        assert!(
            !default_disp.has_gpu(),
            "LocalDispatcher::default() must default use_gpu=false (F10)"
        );
        let named_disp = LocalDispatcher::with_worker_id("cpu-default");
        assert!(!named_disp.has_gpu());

        let gpu_disp = LocalDispatcher::default().with_use_gpu(true);
        assert!(gpu_disp.has_gpu());

        let hybrid = HybridDispatcher::new(
            LocalDispatcher::default(),
            RemoteDispatcher::new(vec!["http://127.0.0.1:9090".to_string()]),
            100,
        );
        assert!(!hybrid.has_gpu());
    }

    #[test]
    fn reserve_batch_binary_round_trip_ul_greeks_and_compact_dispatch() {
        use actuarial_math::gpu::{KernelRegistry, UlGreeksConfig, UlSensitivity as Us};
        let fp = KernelRegistry::get(KernelId::UlStandardGreeks).schema_fingerprint;
        let ts = Arc::new(TableSet {
            kernel_id: KernelId::UlStandardGreeks,
            schema_fingerprint: fp,
            ..sample_table_set()
        });
        let policies = vec![full_populated_policy(0), full_populated_policy(1)];
        let g_cfg = UlGreeksConfig {
            enabled: true,
            sensitivities: vec![Us::DiscountOnlyRho, Us::FullAlRho, Us::Mortality, Us::Lapse],
            ..Default::default()
        };
        let batch = ReserveBatch {
            protocol_version: RESERVE_BATCH_PROTOCOL_VERSION,
            kernel_id: KernelId::UlStandardGreeks,
            schema_fingerprint: fp,
            batch_id: "ul_g_rt".into(),
            block_id: "blk_ul_g".into(),
            alm_month: 0,
            policies: policies.clone(),
            requires_stochastic: true,
            num_scenarios: 4,
            asset_context: Some(AlAssetContext::synthetic_for_policies(&policies)),
            params: BatchProjectionParams {
                max_months: 36,
                ..Default::default()
            },
            mortality_table: Vec::new(),
            aux: AuxTableSet::default(),
            assumption_cells: Vec::new(),
            table_set_id: Some(ts.content_hash()),
            resolved_tables: Some(Arc::clone(&ts)),
            ul_greeks: Some(g_cfg.clone()),
        };
        let lean = batch.to_binary_lean(batch.table_set_id.as_deref()).unwrap();
        let mut decoded = ReserveBatch::from_binary(&lean).unwrap();
        assert_eq!(
            (decoded.kernel_id, decoded.schema_fingerprint),
            (KernelId::UlStandardGreeks, fp)
        );
        assert_eq!(decoded.ul_greeks.as_ref(), Some(&g_cfg));
        decoded.resolved_tables = Some(ts);
        let res = &LocalDispatcher::default().dispatch(vec![decoded])[0];
        assert!(res.ul_greeks_error.is_none());
        let g = res.ul_greeks.as_ref().unwrap();
        assert_eq!((g.sensitivities.len(), g.chunk_count), (4, 1));
        assert!(g.sensitivities.values().all(|v| v.is_finite()));
        assert!(serde_json::to_vec(res).unwrap().len() < 16_384);
    }
}
