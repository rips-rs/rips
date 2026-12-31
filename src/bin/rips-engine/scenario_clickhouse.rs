//! Database-backed external GOES scenario source (goes-scenario-source).
//!
//! Reads procured NAIC GOES scenarios (the published Basic Data Set column layout)
//! from ClickHouse and maps each `(scenario, month)` row verbatim into the
//! `GeneratedScenario` structure the inner-loop reserve registry already consumes
//! (the same target `AirgReader` produces from CSV). The mapping is pure and
//! DB-free (this module, PR-1); the ClickHouse read + dispatch land in PR-2.
//!
//! Faithfulness: values are copied as-is — no fitting, interpolation, or CIR
//! regeneration. The procured set is the time-zero, audit-grade source (ADR-003);
//! RIPS's own generators remain the source for projected/future inner loops.

use actuarial_math::scenario::prescribed_vm20::SertSetSource;
use actuarial_math::scenario::{DerivedKey, GeneratedMonth, GeneratedScenario};
use chrono::{Months, NaiveDate};
use flexible_engine::{AssetClass, GoesBlend};
use insurance_core::ClickhouseClientImpl;
use rips::engine::GoesAssetClassMapping;

/// One procured GOES Basic Data Set row (published column layout, sanitized names
/// from the goes-verification load). Stored `Float32` in the table → `f32` here,
/// widened to `f64` on map. `?fields` in the `SELECT` expands to these field
/// names, so they must match the table's column names.
#[derive(Debug, Clone, Default, clickhouse::Row, serde::Deserialize)]
pub(crate) struct GoesScenarioRow {
    pub scen: u16,
    pub time: u16,
    // 33 Treasury spot tenors (1mo, 3mo, 6mo, then 1..30y).
    pub ust_1m_spot: f32,
    pub ust_3m_spot: f32,
    pub ust_6m_spot: f32,
    pub ust_1y_spot: f32,
    pub ust_2y_spot: f32,
    pub ust_3y_spot: f32,
    pub ust_4y_spot: f32,
    pub ust_5y_spot: f32,
    pub ust_6y_spot: f32,
    pub ust_7y_spot: f32,
    pub ust_8y_spot: f32,
    pub ust_9y_spot: f32,
    pub ust_10y_spot: f32,
    pub ust_11y_spot: f32,
    pub ust_12y_spot: f32,
    pub ust_13y_spot: f32,
    pub ust_14y_spot: f32,
    pub ust_15y_spot: f32,
    pub ust_16y_spot: f32,
    pub ust_17y_spot: f32,
    pub ust_18y_spot: f32,
    pub ust_19y_spot: f32,
    pub ust_20y_spot: f32,
    pub ust_21y_spot: f32,
    pub ust_22y_spot: f32,
    pub ust_23y_spot: f32,
    pub ust_24y_spot: f32,
    pub ust_25y_spot: f32,
    pub ust_26y_spot: f32,
    pub ust_27y_spot: f32,
    pub ust_28y_spot: f32,
    pub ust_29y_spot: f32,
    pub ust_30y_spot: f32,
    // 14 asset classes × (price, income) monthly returns.
    pub int_govt_bonds_price: f32,
    pub int_govt_bonds_income: f32,
    pub long_inv_corp_bonds_price: f32,
    pub long_inv_corp_bonds_income: f32,
    pub money_market_price: f32,
    pub money_market_income: f32,
    pub short_govt_bonds_price: f32,
    pub short_govt_bonds_income: f32,
    pub long_govt_bonds_price: f32,
    pub long_govt_bonds_income: f32,
    pub short_inv_corp_bonds_price: f32,
    pub short_inv_corp_bonds_income: f32,
    pub high_yield_corp_bonds_price: f32,
    pub high_yield_corp_bonds_income: f32,
    pub int_inv_corp_bonds_price: f32,
    pub int_inv_corp_bonds_income: f32,
    pub large_cap_price: f32,
    pub large_cap_income: f32,
    pub small_cap_price: f32,
    pub small_cap_income: f32,
    pub aggressive_us_equity_price: f32,
    pub aggressive_us_equity_income: f32,
    pub mid_cap_price: f32,
    pub mid_cap_income: f32,
    pub aggressive_foreign_equity_price: f32,
    pub aggressive_foreign_equity_income: f32,
    pub international_diversified_equity_price: f32,
    pub international_diversified_equity_income: f32,
}

/// A spot tenor (in months) paired with its row-field accessor.
type SpotTenor = (u32, fn(&GoesScenarioRow) -> f32);

/// The 33 GOES spot tenors in months, paired with the row accessor — the canonical
/// `yield_curve` order for every row.
const GOES_SPOT_TENORS: [SpotTenor; 33] = [
    (1, |r| r.ust_1m_spot),
    (3, |r| r.ust_3m_spot),
    (6, |r| r.ust_6m_spot),
    (12, |r| r.ust_1y_spot),
    (24, |r| r.ust_2y_spot),
    (36, |r| r.ust_3y_spot),
    (48, |r| r.ust_4y_spot),
    (60, |r| r.ust_5y_spot),
    (72, |r| r.ust_6y_spot),
    (84, |r| r.ust_7y_spot),
    (96, |r| r.ust_8y_spot),
    (108, |r| r.ust_9y_spot),
    (120, |r| r.ust_10y_spot),
    (132, |r| r.ust_11y_spot),
    (144, |r| r.ust_12y_spot),
    (156, |r| r.ust_13y_spot),
    (168, |r| r.ust_14y_spot),
    (180, |r| r.ust_15y_spot),
    (192, |r| r.ust_16y_spot),
    (204, |r| r.ust_17y_spot),
    (216, |r| r.ust_18y_spot),
    (228, |r| r.ust_19y_spot),
    (240, |r| r.ust_20y_spot),
    (252, |r| r.ust_21y_spot),
    (264, |r| r.ust_22y_spot),
    (276, |r| r.ust_23y_spot),
    (288, |r| r.ust_24y_spot),
    (300, |r| r.ust_25y_spot),
    (312, |r| r.ust_26y_spot),
    (324, |r| r.ust_27y_spot),
    (336, |r| r.ust_28y_spot),
    (348, |r| r.ust_29y_spot),
    (360, |r| r.ust_30y_spot),
];

/// Resolve a GOES asset-class column name to a direct field accessor function
/// pointer once per query, avoiding per-row string matching across millions of
/// rows.
fn goes_column_accessor(col: &str) -> Option<fn(&GoesScenarioRow) -> f32> {
    Some(match col {
        "int_govt_bonds_price" => |r| r.int_govt_bonds_price,
        "int_govt_bonds_income" => |r| r.int_govt_bonds_income,
        "long_inv_corp_bonds_price" => |r| r.long_inv_corp_bonds_price,
        "long_inv_corp_bonds_income" => |r| r.long_inv_corp_bonds_income,
        "money_market_price" => |r| r.money_market_price,
        "money_market_income" => |r| r.money_market_income,
        "short_govt_bonds_price" => |r| r.short_govt_bonds_price,
        "short_govt_bonds_income" => |r| r.short_govt_bonds_income,
        "long_govt_bonds_price" => |r| r.long_govt_bonds_price,
        "long_govt_bonds_income" => |r| r.long_govt_bonds_income,
        "short_inv_corp_bonds_price" => |r| r.short_inv_corp_bonds_price,
        "short_inv_corp_bonds_income" => |r| r.short_inv_corp_bonds_income,
        "high_yield_corp_bonds_price" => |r| r.high_yield_corp_bonds_price,
        "high_yield_corp_bonds_income" => |r| r.high_yield_corp_bonds_income,
        "int_inv_corp_bonds_price" => |r| r.int_inv_corp_bonds_price,
        "int_inv_corp_bonds_income" => |r| r.int_inv_corp_bonds_income,
        "large_cap_price" => |r| r.large_cap_price,
        "large_cap_income" => |r| r.large_cap_income,
        "small_cap_price" => |r| r.small_cap_price,
        "small_cap_income" => |r| r.small_cap_income,
        "aggressive_us_equity_price" => |r| r.aggressive_us_equity_price,
        "aggressive_us_equity_income" => |r| r.aggressive_us_equity_income,
        "mid_cap_price" => |r| r.mid_cap_price,
        "mid_cap_income" => |r| r.mid_cap_income,
        "aggressive_foreign_equity_price" => |r| r.aggressive_foreign_equity_price,
        "aggressive_foreign_equity_income" => |r| r.aggressive_foreign_equity_income,
        "international_diversified_equity_price" => |r| r.international_diversified_equity_price,
        "international_diversified_equity_income" => |r| r.international_diversified_equity_income,
        _ => return None,
    })
}

/// Value of a named GOES asset-class column, or `None` if the name is unknown.
fn goes_column_value(row: &GoesScenarioRow, col: &str) -> Option<f64> {
    goes_column_accessor(col).map(|get| get(row) as f64)
}

/// A GOES asset-class column pair resolved to a RIPS [`AssetClass`].
#[derive(Debug, Clone)]
pub(crate) struct ResolvedMapping {
    pub price: String,
    pub income: Option<String>,
    pub class: AssetClass,
}

/// Default GOES→`AssetClass` mapping (one GOES class per distinct RIPS class — the
/// RIPS enum is coarser than GOES's 14 classes; the finer GOES sleeves are
/// reachable only via a custom mapping). Total return = price + income.
fn default_goes_asset_map() -> Vec<ResolvedMapping> {
    let m = |price: &str, income: &str, class| ResolvedMapping {
        price: price.to_string(),
        income: Some(income.to_string()),
        class,
    };
    vec![
        m("large_cap_price", "large_cap_income", AssetClass::Equity),
        m(
            "international_diversified_equity_price",
            "international_diversified_equity_income",
            AssetClass::InternationalEquity,
        ),
        m(
            "money_market_price",
            "money_market_income",
            AssetClass::MoneyMarket,
        ),
        m(
            "long_inv_corp_bonds_price",
            "long_inv_corp_bonds_income",
            AssetClass::FixedIncome,
        ),
        m(
            "high_yield_corp_bonds_price",
            "high_yield_corp_bonds_income",
            AssetClass::Alternatives,
        ),
    ]
}

/// Resolve the config mapping: an empty list yields the documented default mapping;
/// a non-empty list is used as-is.
pub(crate) fn resolve_asset_mapping(config: &[GoesAssetClassMapping]) -> Vec<ResolvedMapping> {
    if config.is_empty() {
        default_goes_asset_map()
    } else {
        config
            .iter()
            .map(|m| ResolvedMapping {
                price: m.price_column.clone(),
                income: m.income_column.clone(),
                class: m.asset_class,
            })
            .collect()
    }
}

/// Guard a SQL identifier (table / column name) interpolated into a query: only
/// ASCII alphanumerics and `_` (and a single `.` for `db.table`) are allowed.
pub(crate) fn validate_identifier(s: &str) -> anyhow::Result<()> {
    if s.is_empty() || s.len() > 128 {
        return Err(anyhow::anyhow!(
            "invalid identifier '{s}' (empty or too long)"
        ));
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return Err(anyhow::anyhow!(
            "invalid identifier '{s}' (only [A-Za-z0-9_.] allowed)"
        ));
    }
    Ok(())
}

/// Guard a SQL string literal (filter value) interpolated into a query: reject
/// quotes, semicolons, backslashes, and control characters.
pub(crate) fn validate_literal(s: &str) -> anyhow::Result<()> {
    if s.len() > 256 {
        return Err(anyhow::anyhow!("filter value too long"));
    }
    if s.chars()
        .any(|c| c == '\'' || c == '"' || c == ';' || c == '\\' || c.is_control())
    {
        return Err(anyhow::anyhow!(
            "invalid filter value '{s}' (illegal character)"
        ));
    }
    Ok(())
}

/// Map one procured GOES row to a `GeneratedMonth` (REQ-010/011). Yields are copied
/// verbatim; `factor_values` are zeroed (GOES supplies realized yields, not CIR
/// states — mirrors `AirgReader`); asset returns are `price + income` per the
/// resolved mapping, or `None` when the mapping is empty (rates-only).
/// Validate derived blends against the GOES column catalog (REQ-041, T-022):
/// structural checks (weights, measure/`govt` consistency) plus existence of
/// every column the blend addresses. Engine-side because the column catalog
/// (`goes_column_value`) lives here, not in the pure `actuarial-math` layer.
pub(crate) fn validate_blends(blends: &[(DerivedKey, GoesBlend)]) -> anyhow::Result<()> {
    let probe = GoesScenarioRow::default();
    for (key, blend) in blends {
        blend
            .validate()
            .map_err(|e| anyhow::anyhow!("derived blend {key:?}: {e}"))?;
        for col in blend.required_columns() {
            if goes_column_value(&probe, &col).is_none() {
                return Err(anyhow::anyhow!(
                    "derived blend {key:?} references unknown GOES column '{col}'"
                ));
            }
        }
    }
    Ok(())
}

/// Pre-resolved GOES asset-class accessors avoiding per-row string matching.
#[derive(Clone, Copy)]
struct CompiledMapping {
    price: fn(&GoesScenarioRow) -> f32,
    income: Option<fn(&GoesScenarioRow) -> f32>,
    class: AssetClass,
}

fn compile_mapping(mapping: &[ResolvedMapping]) -> anyhow::Result<Vec<CompiledMapping>> {
    let mut out = Vec::with_capacity(mapping.len());
    for m in mapping {
        let price = goes_column_accessor(&m.price)
            .ok_or_else(|| anyhow::anyhow!("unknown GOES asset column '{}'", m.price))?;
        let income = match &m.income {
            Some(col) => Some(
                goes_column_accessor(col)
                    .ok_or_else(|| anyhow::anyhow!("unknown GOES asset column '{col}'"))?,
            ),
            None => None,
        };
        out.push(CompiledMapping {
            price,
            income,
            class: m.class,
        });
    }
    Ok(out)
}

fn goes_row_to_month_compiled(
    row: &GoesScenarioRow,
    compiled: &[CompiledMapping],
    credit_spread: f64,
    blends: &[(DerivedKey, GoesBlend)],
) -> GeneratedMonth {
    let yield_curve: Vec<(u32, f64)> = GOES_SPOT_TENORS
        .iter()
        .map(|(months, get)| (*months, get(row) as f64))
        .collect();
    let risk_free_rate = row.ust_1m_spot as f64;

    let asset_class_returns = if compiled.is_empty() {
        None
    } else {
        let mut v = Vec::with_capacity(compiled.len());
        for m in compiled {
            let price = (m.price)(row) as f64;
            let income = m.income.map_or(0.0, |get| get(row) as f64);
            v.push((m.class, price + income));
        }
        Some(v)
    };

    GeneratedMonth {
        month: row.time as u32,
        risk_free_rate,
        credit_spread,
        yield_curve,
        equity_return: None,
        asset_class_returns,
        factor_values: [0.0, 0.0, 0.0],
        derived: blends
            .iter()
            .map(|(key, blend)| (*key, blend.eval(|c| goes_column_value(row, c))))
            .collect(),
    }
}

pub(crate) fn goes_row_to_month(
    row: &GoesScenarioRow,
    mapping: &[ResolvedMapping],
    credit_spread: f64,
    blends: &[(DerivedKey, GoesBlend)],
) -> anyhow::Result<GeneratedMonth> {
    let compiled = compile_mapping(mapping)?;
    Ok(goes_row_to_month_compiled(
        row,
        &compiled,
        credit_spread,
        blends,
    ))
}

/// Streaming assembler that folds `(scen, time)`-ordered GOES cursor rows
/// directly into `GeneratedScenario`s as `row.scen` advances (REQ-012),
/// avoiding materializing `Vec<GoesScenarioRow>` or a `BTreeMap` copy.
///
/// Relies on `ORDER BY scen, time` from ClickHouse and verifies strict
/// monotonicity on `(scen, time)` as rows arrive.
pub(crate) struct GoesScenarioStreamAssembler<'a> {
    mapping: &'a [ResolvedMapping],
    compiled: Option<Vec<CompiledMapping>>,
    credit_spread: f64,
    blends: &'a [(DerivedKey, GoesBlend)],
    scenarios: Vec<GeneratedScenario>,
    scen_ids: Vec<u16>,
    current_scen: Option<u16>,
    prev_time: u16,
    current_months: Vec<GeneratedMonth>,
    expected_months_per_scen: usize,
}

impl<'a> GoesScenarioStreamAssembler<'a> {
    pub(crate) fn new(
        mapping: &'a [ResolvedMapping],
        credit_spread: f64,
        blends: &'a [(DerivedKey, GoesBlend)],
        scenario_capacity_hint: usize,
    ) -> Self {
        let compiled = compile_mapping(mapping).ok();
        Self {
            mapping,
            compiled,
            credit_spread,
            blends,
            scenarios: Vec::with_capacity(scenario_capacity_hint),
            scen_ids: Vec::with_capacity(scenario_capacity_hint),
            current_scen: None,
            prev_time: 0,
            current_months: Vec::new(),
            expected_months_per_scen: 0,
        }
    }

    pub(crate) fn push_row(&mut self, row: &GoesScenarioRow) -> anyhow::Result<()> {
        match self.current_scen {
            None => {
                self.current_scen = Some(row.scen);
                self.prev_time = row.time;
            }
            Some(cur_scen) if row.scen == cur_scen => {
                if row.time <= self.prev_time {
                    return Err(anyhow::anyhow!(
                        "non-monotonic GOES row order: (scen={}, time={}) followed (scen={}, time={})",
                        row.scen,
                        row.time,
                        cur_scen,
                        self.prev_time
                    ));
                }
                self.prev_time = row.time;
            }
            Some(cur_scen) if row.scen > cur_scen => {
                let finished_months = std::mem::take(&mut self.current_months);
                self.expected_months_per_scen = finished_months.len();
                let scenario_index = self.scenarios.len() as u32;
                self.scenarios.push(GeneratedScenario {
                    scenario_index,
                    months: finished_months,
                });
                self.scen_ids.push(cur_scen);
                self.current_months.reserve(self.expected_months_per_scen);
                self.current_scen = Some(row.scen);
                self.prev_time = row.time;
            }
            Some(cur_scen) => {
                return Err(anyhow::anyhow!(
                    "non-monotonic GOES row order: (scen={}, time={}) followed (scen={}, time={})",
                    row.scen,
                    row.time,
                    cur_scen,
                    self.prev_time
                ));
            }
        }
        let month = match self.compiled.as_deref() {
            Some(compiled) => {
                goes_row_to_month_compiled(row, compiled, self.credit_spread, self.blends)
            }
            None => goes_row_to_month(row, self.mapping, self.credit_spread, self.blends)?,
        };
        self.current_months.push(month);
        Ok(())
    }

    pub(crate) fn finish(self) -> Vec<GeneratedScenario> {
        self.finish_with_scen_ids().0
    }

    pub(crate) fn finish_with_scen_ids(mut self) -> (Vec<GeneratedScenario>, Vec<u16>) {
        if let Some(cur_scen) = self.current_scen {
            let scenario_index = self.scenarios.len() as u32;
            self.scenarios.push(GeneratedScenario {
                scenario_index,
                months: self.current_months,
            });
            self.scen_ids.push(cur_scen);
        }
        (self.scenarios, self.scen_ids)
    }
}

#[cfg(test)]
fn goes_ordered_rows_to_scenarios<'a>(
    rows: impl IntoIterator<Item = &'a GoesScenarioRow>,
    mapping: &[ResolvedMapping],
    credit_spread: f64,
    blends: &[(DerivedKey, GoesBlend)],
) -> anyhow::Result<Vec<GeneratedScenario>> {
    let mut assembler = GoesScenarioStreamAssembler::new(mapping, credit_spread, blends, 0);
    for r in rows {
        assembler.push_row(r)?;
    }
    Ok(assembler.finish())
}

/// Resolved inputs for a procured-GOES ClickHouse read.
pub(crate) struct GoesClickhouseConfig<'a> {
    pub table: &'a str,
    pub filter_column: Option<&'a str>,
    pub filter_value: Option<&'a str>,
    pub max_scenarios: Option<u32>,
    pub credit_spread: f64,
    pub mapping: Vec<ResolvedMapping>,
    /// Scenario-derived assumption blends to resolve and stamp per row
    /// (derived-assumptions spec). Empty until a consuming bundle references
    /// one (PR-3) — so a plain procured-GOES load is unchanged.
    pub blends: Vec<(DerivedKey, GoesBlend)>,
}

fn resolve_clickhouse_filter<'a>(
    filter_column: Option<&'a str>,
    filter_value: Option<&'a str>,
) -> anyhow::Result<Option<(&'a str, &'a str)>> {
    match (filter_column, filter_value) {
        (Some(c), Some(v)) => {
            validate_identifier(c)?;
            validate_literal(v)?;
            Ok(Some((c, v)))
        }
        (None, None) => Ok(None),
        (Some(c), None) => {
            anyhow::bail!("ClickHouse scenario filter_column '{c}' requires filter_value to be set")
        }
        (None, Some(v)) => {
            anyhow::bail!("ClickHouse scenario filter_value '{v}' requires filter_column to be set")
        }
    }
}

/// Read procured GOES scenarios from a ClickHouse table and map them into
/// `GeneratedScenario`s (REQ-020). Connection comes from the environment
/// (`CLICKHOUSE_URL`/`DATABASE`/`USERNAME`/`PASSWORD`, via the `insurance-core`
/// client); the async read is driven on a dedicated runtime (mirrors the
/// PostgreSQL contract loader). `?fields` selects exactly the `GoesScenarioRow`
/// columns by name; the filter value is bound (not interpolated); table/column
/// identifiers are guarded. An empty result is an error (REQ-030).
pub(crate) fn load_goes_scenarios_from_clickhouse(
    cfg: &GoesClickhouseConfig,
) -> anyhow::Result<Vec<GeneratedScenario>> {
    validate_identifier(cfg.table)?;
    validate_blends(&cfg.blends)?; // fail fast before the network read (REQ-041)
    let filter = resolve_clickhouse_filter(cfg.filter_column, cfg.filter_value)?;

    let mut conds: Vec<String> = Vec::new();
    if let Some((col, _)) = filter {
        conds.push(format!("{col} = ?")); // value bound below
    }
    if let Some(n) = cfg.max_scenarios {
        conds.push(format!("scen <= {n}")); // u32 literal — safe
    }
    let where_clause = if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    };
    let sql = format!(
        "SELECT ?fields FROM {}{} ORDER BY scen, time",
        cfg.table, where_clause
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("Tokio runtime: {e}"))?;
    let scenarios: Vec<GeneratedScenario> = rt.block_on(async {
        let client = ClickhouseClientImpl::from_env()
            .await
            .map_err(|e| anyhow::anyhow!("ClickHouse connection: {e}"))?;
        let mut query = client.raw_client().query(&sql);
        if let Some((_, v)) = filter {
            query = query.bind(v);
        }
        let mut cursor = query
            .fetch::<GoesScenarioRow>()
            .map_err(|e| anyhow::anyhow!("ClickHouse read from '{}': {e}", cfg.table))?;
        let mut assembler = GoesScenarioStreamAssembler::new(
            &cfg.mapping,
            cfg.credit_spread,
            &cfg.blends,
            cfg.max_scenarios.unwrap_or(0) as usize,
        );
        while let Some(row) = cursor
            .next()
            .await
            .map_err(|e| anyhow::anyhow!("ClickHouse read from '{}': {e}", cfg.table))?
        {
            assembler.push_row(&row)?;
        }
        Ok::<Vec<GeneratedScenario>, anyhow::Error>(assembler.finish())
    })?;

    if scenarios.is_empty() {
        return Err(anyhow::anyhow!(
            "procured-GOES ClickHouse source for table '{}' returned no rows{}",
            cfg.table,
            filter
                .map(|(c, v)| format!(" (filter {c} = '{v}')"))
                .unwrap_or_default()
        ));
    }
    Ok(scenarios)
}

/// Evaluate a blend against the procured GOES table for a set of months,
/// returning per-scenario samples grouped by month (derived-assumptions preview,
/// T-041). Validates the blend's columns first, then streams only the requested
/// months. The connection comes from the environment.
pub(crate) fn preview_samples_by_month(
    table: &str,
    blend: &GoesBlend,
    months: &[u32],
) -> anyhow::Result<Vec<(u32, Vec<f64>)>> {
    validate_identifier(table)?;
    validate_blends(&[(DerivedKey::DiscountSpread, blend.clone())])?;
    if months.is_empty() {
        return Err(anyhow::anyhow!("preview requires at least one month"));
    }
    // months are `u32` — numeric literals, safe to interpolate.
    let month_list = months
        .iter()
        .map(|m| m.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let sql =
        format!("SELECT ?fields FROM {table} WHERE time IN ({month_list}) ORDER BY time, scen");

    use std::collections::BTreeMap;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("Tokio runtime: {e}"))?;
    let by_month: BTreeMap<u32, Vec<f64>> = rt.block_on(async {
        let client = ClickhouseClientImpl::from_env()
            .await
            .map_err(|e| anyhow::anyhow!("ClickHouse connection: {e}"))?;
        let mut cursor = client
            .raw_client()
            .query(&sql)
            .fetch::<GoesScenarioRow>()
            .map_err(|e| anyhow::anyhow!("ClickHouse read from '{table}': {e}"))?;
        let mut acc: BTreeMap<u32, Vec<f64>> = BTreeMap::new();
        while let Some(r) = cursor
            .next()
            .await
            .map_err(|e| anyhow::anyhow!("ClickHouse read from '{table}': {e}"))?
        {
            let v = blend.eval(|c| goes_column_value(&r, c));
            acc.entry(r.time as u32).or_default().push(v);
        }
        Ok::<BTreeMap<u32, Vec<f64>>, anyhow::Error>(acc)
    })?;
    if by_month.is_empty() {
        return Err(anyhow::anyhow!(
            "preview: table '{table}' returned no rows for the requested months"
        ));
    }

    Ok(by_month.into_iter().collect())
}

// ── Dated NAIC GOES SERT 16-scenario loader (REQ-013) ─────────────────

/// Default ClickHouse table holding dated Conning / NAIC GOES SERT sets.
pub(crate) const DEFAULT_GOES_SERT_TABLE: &str = "goes_sert_scenarios";

/// Resolved inputs for a dated GOES SERT ClickHouse read (`REQ-013`).
pub(crate) struct DatedSertClickhouseConfig<'a> {
    /// Table name in ClickHouse (defaults to [`DEFAULT_GOES_SERT_TABLE`] if empty).
    pub table: &'a str,
    /// Valuation date `V`; selects `max(as_of_date)` in `(V - 12 months, V]`.
    pub valuation_date: NaiveDate,
    pub credit_spread: f64,
    pub mapping: Vec<ResolvedMapping>,
    pub blends: Vec<(DerivedKey, GoesBlend)>,
}

/// Build the SQL query selecting the most recent `as_of_date` strictly after
/// `valuation_date - 12 months` and on or before `valuation_date`.
pub(crate) fn build_sert_window_max_date_sql(
    table: &str,
    valuation_date: NaiveDate,
) -> anyhow::Result<String> {
    validate_identifier(table)?;
    let val_date = valuation_date.format("%Y-%m-%d");
    Ok(format!(
        "SELECT toString(max(as_of_date)) FROM {table} \
         WHERE as_of_date > addMonths(toDate('{val_date}'), -12) \
           AND as_of_date <= toDate('{val_date}')"
    ))
}

/// Build the SQL query streaming the 16 SERT scenarios for a resolved `as_of_date`.
pub(crate) fn build_sert_rows_sql(table: &str, as_of_date: &str) -> anyhow::Result<String> {
    validate_identifier(table)?;
    validate_literal(as_of_date)?;
    NaiveDate::parse_from_str(as_of_date, "%Y-%m-%d")
        .map_err(|e| anyhow::anyhow!("invalid SERT as_of_date '{as_of_date}': {e}"))?;
    Ok(format!(
        "SELECT ?fields FROM {table} WHERE as_of_date = toDate('{as_of_date}') ORDER BY scen, time"
    ))
}

/// Validate a raw `toString(max(as_of_date))` result from ClickHouse against
/// `(valuation_date - 12 months, valuation_date]`.
///
/// ClickHouse's `max(Date)` aggregate over an empty filtered set returns the
/// epoch sentinel `'1970-01-01'` (or `'1900-01-01'` / `'0000-00-00'` / empty).
/// This guard rejects sentinels AND verifies in Rust that the parsed date lies
/// strictly inside `(valuation_date - 12 months, valuation_date]`, NEVER
/// silently returning an out-of-window date (`REQ-013`).
pub(crate) fn resolve_sert_window_as_of_date(
    raw_max_date: Option<&str>,
    valuation_date: NaiveDate,
) -> anyhow::Result<Option<String>> {
    let Some(raw) = raw_max_date.map(str::trim) else {
        return Ok(None);
    };
    if raw.is_empty()
        || raw == "1970-01-01"
        || raw == "1900-01-01"
        || raw == "0000-00-00"
        || raw == "\\N"
    {
        return Ok(None);
    }
    let parsed = NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .map_err(|e| anyhow::anyhow!("unexpected max(as_of_date) value '{raw}': {e}"))?;
    let lower_exclusive = valuation_date
        .checked_sub_months(Months::new(12))
        .ok_or_else(|| {
            anyhow::anyhow!("valuation_date {valuation_date} underflowed 12-month window")
        })?;
    if parsed <= lower_exclusive || parsed > valuation_date {
        return Ok(None);
    }
    Ok(Some(parsed.format("%Y-%m-%d").to_string()))
}

/// Validate that a streamed GOES SERT scenario set contains all 16 prescribed
/// scenarios (`scen` `1..=16`) with uniform non-empty monthly horizons.
pub(crate) fn validate_sert_scenarios_16(
    scenarios: Vec<GeneratedScenario>,
    scen_ids: &[u16],
    table: &str,
    as_of_date: &str,
) -> anyhow::Result<Vec<GeneratedScenario>> {
    const EXPECTED_SCENS: [u16; 16] = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    if scen_ids != EXPECTED_SCENS || scenarios.len() != 16 {
        return Err(anyhow::anyhow!(
            "dated GOES SERT set in '{table}' for as_of_date '{as_of_date}' must contain \
             all 16 scenarios (scen 1..=16); got scen IDs {scen_ids:?}"
        ));
    }
    let expected_months = scenarios[0].months.len();
    if expected_months == 0 {
        return Err(anyhow::anyhow!(
            "dated GOES SERT set in '{table}' for as_of_date '{as_of_date}' has empty scenario months"
        ));
    }
    for (idx, s) in scenarios.iter().enumerate() {
        if s.months.len() != expected_months {
            return Err(anyhow::anyhow!(
                "dated GOES SERT set in '{table}' for as_of_date '{as_of_date}' has inconsistent \
                 month count on scenario {} ({} vs expected {})",
                idx + 1,
                s.months.len(),
                expected_months
            ));
        }
    }
    Ok(scenarios)
}

/// Resolve and stream the most current published 16-scenario NAIC GOES SERT set
/// from ClickHouse (`projections.goes_sert_scenarios`) within the 12-month
/// window `(valuation_date - 12 months, valuation_date]` (`REQ-013`).
///
/// Returns `Ok(None)` cleanly when no published set falls in the window, so the
/// caller can fall back to `PrescribedVm20Generator::goes_sert_16` (`REQ-025`)
/// or fail per `on_missing_published_set`.
pub(crate) fn load_dated_sert_from_clickhouse(
    cfg: &DatedSertClickhouseConfig,
) -> anyhow::Result<Option<(Vec<GeneratedScenario>, SertSetSource)>> {
    let table = if cfg.table.is_empty() {
        DEFAULT_GOES_SERT_TABLE
    } else {
        cfg.table
    };
    let max_sql = build_sert_window_max_date_sql(table, cfg.valuation_date)?;
    validate_blends(&cfg.blends)?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("Tokio runtime: {e}"))?;
    rt.block_on(async {
        let client = ClickhouseClientImpl::from_env()
            .await
            .map_err(|e| anyhow::anyhow!("ClickHouse connection: {e}"))?;
        let raw_max = client
            .raw_client()
            .query(&max_sql)
            .fetch_optional::<String>()
            .await
            .map_err(|e| anyhow::anyhow!("ClickHouse SERT window query on '{table}': {e}"))?;
        let Some(as_of_date) =
            resolve_sert_window_as_of_date(raw_max.as_deref(), cfg.valuation_date)?
        else {
            return Ok(None);
        };

        let rows_sql = build_sert_rows_sql(table, &as_of_date)?;
        let mut cursor = client
            .raw_client()
            .query(&rows_sql)
            .fetch::<GoesScenarioRow>()
            .map_err(|e| {
                anyhow::anyhow!("ClickHouse SERT read from '{table}' ({as_of_date}): {e}")
            })?;
        let mut assembler =
            GoesScenarioStreamAssembler::new(&cfg.mapping, cfg.credit_spread, &cfg.blends, 16);
        while let Some(row) = cursor.next().await.map_err(|e| {
            anyhow::anyhow!("ClickHouse SERT read from '{table}' ({as_of_date}): {e}")
        })? {
            assembler.push_row(&row)?;
        }
        let (scenarios, scen_ids) = assembler.finish_with_scen_ids();
        let scenarios = validate_sert_scenarios_16(scenarios, &scen_ids, table, &as_of_date)?;
        Ok(Some((scenarios, SertSetSource::Published { as_of_date })))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(scen: u16, time: u16) -> GoesScenarioRow {
        GoesScenarioRow {
            scen,
            time,
            ust_1m_spot: 0.03,
            ust_10y_spot: 0.043083,
            ust_30y_spot: 0.05,
            large_cap_price: 0.012,
            large_cap_income: 0.003,
            money_market_price: 0.001,
            money_market_income: 0.0005,
            international_diversified_equity_price: 0.02,
            international_diversified_equity_income: 0.001,
            long_inv_corp_bonds_price: 0.004,
            long_inv_corp_bonds_income: 0.002,
            high_yield_corp_bonds_price: 0.006,
            high_yield_corp_bonds_income: 0.005,
            ..Default::default()
        }
    }

    #[test]
    fn yield_curve_has_33_ordered_tenors() {
        let m = goes_row_to_month(&row(1, 0), &[], 0.0, &[]).unwrap();
        assert_eq!(m.yield_curve.len(), 33);
        // Ordered, with the documented tenor set.
        assert_eq!(m.yield_curve.first().unwrap().0, 1);
        assert_eq!(m.yield_curve.last().unwrap().0, 360);
        for [a, b] in m.yield_curve.array_windows() {
            assert!(b.0 > a.0, "tenors must be strictly ascending");
        }
        // 10y tenor (120mo) value passes through (f32→f64 within tolerance).
        let ten = m.yield_curve.iter().find(|(t, _)| *t == 120).unwrap().1;
        assert!((ten - 0.043083).abs() < 1e-6, "10y = {ten}");
    }

    #[test]
    fn rates_only_when_mapping_empty() {
        let m = goes_row_to_month(&row(1, 0), &[], 0.0, &[]).unwrap();
        assert!(m.asset_class_returns.is_none());
        assert!(m.equity_return.is_none());
        assert_eq!(m.factor_values, [0.0, 0.0, 0.0]);
        assert!((m.risk_free_rate - 0.03).abs() < 1e-6);
    }

    #[test]
    fn default_mapping_yields_five_classes_total_return() {
        let mapping = resolve_asset_mapping(&[]);
        assert_eq!(mapping.len(), 5);
        let m = goes_row_to_month(&row(1, 0), &mapping, 0.0, &[]).unwrap();
        let acr = m.asset_class_returns.unwrap();
        assert_eq!(acr.len(), 5);
        // Equity (large cap) total = price + income = 0.012 + 0.003.
        let eq = acr
            .iter()
            .find(|(c, _)| *c == AssetClass::Equity)
            .unwrap()
            .1;
        assert!((eq - 0.015).abs() < 1e-6, "equity total return = {eq}");
        // Money market.
        let mm = acr
            .iter()
            .find(|(c, _)| *c == AssetClass::MoneyMarket)
            .unwrap()
            .1;
        assert!((mm - 0.0015).abs() < 1e-6);
    }

    #[test]
    fn custom_mapping_overrides_default_and_income_optional() {
        let cfg = vec![GoesAssetClassMapping {
            price_column: "small_cap_price".to_string(),
            income_column: None, // price-only total return
            asset_class: AssetClass::Equity,
        }];
        let mapping = resolve_asset_mapping(&cfg);
        assert_eq!(mapping.len(), 1);
        let mut r = row(1, 0);
        r.small_cap_price = 0.02;
        r.small_cap_income = 0.009; // must be IGNORED (income_column None)
        let m = goes_row_to_month(&r, &mapping, 0.0, &[]).unwrap();
        let acr = m.asset_class_returns.unwrap();
        assert_eq!(acr.len(), 1);
        assert!((acr[0].1 - 0.02).abs() < 1e-6, "price-only = {}", acr[0].1);
    }

    #[test]
    fn unknown_column_is_an_error() {
        let mapping = vec![ResolvedMapping {
            price: "no_such_column".to_string(),
            income: None,
            class: AssetClass::Equity,
        }];
        let err = goes_row_to_month(&row(1, 0), &mapping, 0.0, &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("no_such_column"), "got: {err}");
    }

    #[test]
    fn credit_spread_is_stamped() {
        let m = goes_row_to_month(&row(1, 0), &[], 0.0025, &[]).unwrap();
        assert!((m.credit_spread - 0.0025).abs() < 1e-12);
    }

    #[test]
    fn empty_blends_leave_derived_empty() {
        let m = goes_row_to_month(&row(1, 0), &[], 0.0, &[]).unwrap();
        assert!(m.derived.is_empty());
    }

    #[test]
    fn blend_stamped_into_derived_slot() {
        // An ExcessOverGovt spread: long IG corp income − long govt income.
        // The row carries long_inv_corp_bonds_income = 0.002; long_govt_bonds has
        // no value set (defaults 0.0), so the annualized spread = 0.002 * 12.
        let blend = GoesBlend {
            measure: flexible_engine::BlendMeasure::ExcessOverGovt,
            terms: vec![flexible_engine::BlendTerm {
                class: "long_inv_corp_bonds".to_string(),
                govt: Some("long_govt_bonds".to_string()),
                weight: 1.0,
            }],
            annualize: true,
        };
        let blends = vec![(DerivedKey::DiscountSpread, blend)];
        let m = goes_row_to_month(&row(1, 0), &[], 0.0, &blends).unwrap();
        assert_eq!(m.derived.len(), 1);
        let (key, value) = m.derived[0];
        assert_eq!(key, DerivedKey::DiscountSpread);
        // GOES columns are f32, so compare at f32-appropriate tolerance.
        assert!(
            (value - 0.002 * 12.0).abs() < 1e-6,
            "stamped spread = {value}"
        );
    }

    #[test]
    fn validate_blends_accepts_known_columns() {
        let blend = GoesBlend {
            measure: flexible_engine::BlendMeasure::ExcessOverGovt,
            terms: vec![flexible_engine::BlendTerm {
                class: "long_inv_corp_bonds".to_string(),
                govt: Some("long_govt_bonds".to_string()),
                weight: 1.0,
            }],
            annualize: true,
        };
        assert!(validate_blends(&[(DerivedKey::DiscountSpread, blend)]).is_ok());
    }

    #[test]
    fn validate_blends_rejects_unknown_column() {
        let blend = GoesBlend {
            measure: flexible_engine::BlendMeasure::Income,
            terms: vec![flexible_engine::BlendTerm {
                class: "not_a_real_class".to_string(),
                govt: None,
                weight: 1.0,
            }],
            annualize: false,
        };
        let err = validate_blends(&[(DerivedKey::EarnedRate, blend)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("not_a_real_class_income"), "got: {err}");
    }

    #[test]
    fn rows_group_by_scenario_and_order_by_month() {
        // Ordered cursor stream: 3 scenarios (including non-consecutive scen ID 5) × 4 months.
        let mapping = resolve_asset_mapping(&[]);
        let blend = GoesBlend {
            measure: flexible_engine::BlendMeasure::ExcessOverGovt,
            terms: vec![flexible_engine::BlendTerm {
                class: "long_inv_corp_bonds".to_string(),
                govt: Some("long_govt_bonds".to_string()),
                weight: 1.0,
            }],
            annualize: true,
        };
        let blends = vec![(DerivedKey::DiscountSpread, blend)];
        let credit_spread = 0.00175;

        let mut rows = Vec::new();
        for (s_idx, &scen) in [1u16, 2, 5].iter().enumerate() {
            for time in 0u16..=3 {
                let mut r = row(scen, time);
                r.ust_1m_spot += (s_idx as f32) * 0.001 + (time as f32) * 0.0005;
                r.ust_10y_spot += (s_idx as f32) * 0.002 + (time as f32) * 0.0003;
                r.large_cap_price += (time as f32) * 0.001;
                rows.push(r);
            }
        }

        let scenarios =
            goes_ordered_rows_to_scenarios(&rows, &mapping, credit_spread, &blends).unwrap();
        assert_eq!(scenarios.len(), 3);

        for (s_idx, s) in scenarios.iter().enumerate() {
            assert_eq!(s.scenario_index, s_idx as u32, "0-based scenario_index");
            assert_eq!(s.months.len(), 4);
            for (m_idx, actual) in s.months.iter().enumerate() {
                let expected =
                    goes_row_to_month(&rows[s_idx * 4 + m_idx], &mapping, credit_spread, &blends)
                        .unwrap();
                assert_eq!(actual.month, expected.month);
                assert_eq!(
                    actual.risk_free_rate.to_bits(),
                    expected.risk_free_rate.to_bits()
                );
                assert_eq!(
                    actual.credit_spread.to_bits(),
                    expected.credit_spread.to_bits()
                );
                assert_eq!(actual.factor_values, expected.factor_values);
                assert_eq!(actual.equity_return, expected.equity_return);
                assert_eq!(actual.yield_curve.len(), expected.yield_curve.len());
                for ((at, ar), (et, er)) in actual.yield_curve.iter().zip(&expected.yield_curve) {
                    assert_eq!(at, et);
                    assert_eq!(ar.to_bits(), er.to_bits());
                }
                let a_acr = actual.asset_class_returns.as_ref().unwrap();
                let e_acr = expected.asset_class_returns.as_ref().unwrap();
                assert_eq!(a_acr.len(), e_acr.len());
                for ((ac, av), (ec, ev)) in a_acr.iter().zip(e_acr) {
                    assert_eq!(ac, ec);
                    assert_eq!(av.to_bits(), ev.to_bits());
                }
                assert_eq!(actual.derived.len(), expected.derived.len());
                for ((ak, av), (ek, ev)) in actual.derived.iter().zip(&expected.derived) {
                    assert_eq!(ak, ek);
                    assert_eq!(av.to_bits(), ev.to_bits());
                }
            }
        }
    }

    #[test]
    fn cursor_stream_rejects_non_monotonic_scen_or_time() {
        // Decreasing scen
        let err_scen = goes_ordered_rows_to_scenarios(&[row(2, 0), row(1, 0)], &[], 0.0, &[])
            .unwrap_err()
            .to_string();
        assert!(err_scen.contains("non-monotonic"), "got: {err_scen}");

        // Decreasing time within same scen
        let err_time =
            goes_ordered_rows_to_scenarios(&[row(1, 0), row(1, 2), row(1, 1)], &[], 0.0, &[])
                .unwrap_err()
                .to_string();
        assert!(err_time.contains("non-monotonic"), "got: {err_time}");

        // Duplicate (scen, time)
        let err_dup =
            goes_ordered_rows_to_scenarios(&[row(1, 0), row(1, 1), row(1, 1)], &[], 0.0, &[])
                .unwrap_err()
                .to_string();
        assert!(err_dup.contains("non-monotonic"), "got: {err_dup}");

        // Interleaved scenarios (revisiting scen 1 after scen 2)
        let err_interleaved =
            goes_ordered_rows_to_scenarios(&[row(1, 0), row(2, 0), row(1, 1)], &[], 0.0, &[])
                .unwrap_err()
                .to_string();
        assert!(
            err_interleaved.contains("non-monotonic"),
            "got: {err_interleaved}"
        );
    }

    #[test]
    fn identifier_and_literal_guards() {
        assert!(validate_identifier("goes_basic_data_set_20260331").is_ok());
        assert!(validate_identifier("projections.goes_2026").is_ok());
        assert!(validate_identifier("goes; DROP TABLE x").is_err());
        assert!(validate_identifier("goes'x").is_err());
        assert!(validate_literal("2026-03-31").is_ok());
        assert!(validate_literal("x'; DROP").is_err());
        assert!(validate_literal("a\\b").is_err());
    }

    #[test]
    fn clickhouse_source_deserializes_from_run_config_json() {
        // Mirrors how a run config (JSON) declares an inner-loop scenario set.
        let json = r#"{
            "name": "goes_2026q1",
            "source": {
                "kind": "clickhouse",
                "table": "goes_basic_data_set_20260331",
                "filter_column": "valuation_date",
                "filter_value": "2026-03-31",
                "max_scenarios": 1000,
                "credit_spread": 0.0,
                "asset_classes": [
                    { "price_column": "large_cap_price",
                      "income_column": "large_cap_income",
                      "asset_class": "Equity" }
                ]
            }
        }"#;
        let ns: rips::engine::NamedScenarioSource = serde_json::from_str(json).unwrap();
        assert_eq!(ns.name, "goes_2026q1");
        match ns.source {
            rips::engine::ScenarioSourceKind::Clickhouse {
                table,
                filter_column,
                filter_value,
                max_scenarios,
                asset_classes,
                ..
            } => {
                assert_eq!(table, "goes_basic_data_set_20260331");
                assert_eq!(filter_column.as_deref(), Some("valuation_date"));
                assert_eq!(filter_value.as_deref(), Some("2026-03-31"));
                assert_eq!(max_scenarios, Some(1000));
                assert_eq!(asset_classes.len(), 1);
                assert_eq!(asset_classes[0].asset_class, AssetClass::Equity);
                assert_eq!(asset_classes[0].price_column, "large_cap_price");
            }
            other => panic!("expected clickhouse source, got {other:?}"),
        }
        // Minimal form: only the table; everything else defaults.
        let minimal = r#"{ "name": "g", "source": { "kind": "clickhouse", "table": "t" } }"#;
        let ns2: rips::engine::NamedScenarioSource = serde_json::from_str(minimal).unwrap();
        match ns2.source {
            rips::engine::ScenarioSourceKind::Clickhouse {
                filter_column,
                asset_classes,
                credit_spread,
                ..
            } => {
                assert!(filter_column.is_none());
                assert!(asset_classes.is_empty());
                assert!(credit_spread.is_none());
            }
            other => panic!("expected clickhouse source, got {other:?}"),
        }
    }

    /// Gated end-to-end read against the real procured table. Requires live
    /// ClickHouse with `goes_basic_data_set_20260331` (remote instance; see project
    /// AGENTS.md). Run with `cargo test -p rips --bin rips-engine -- --ignored
    /// loads_real_goes_basic_data_set`.
    #[test]
    #[ignore = "requires live ClickHouse with goes_basic_data_set_20260331"]
    fn loads_real_goes_basic_data_set() {
        let cfg = GoesClickhouseConfig {
            table: "goes_basic_data_set_20260331",
            filter_column: None,
            filter_value: None,
            max_scenarios: Some(50), // keep the read small/fast
            credit_spread: 0.0,
            mapping: resolve_asset_mapping(&[]),
            blends: Vec::new(),
        };
        let scenarios = load_goes_scenarios_from_clickhouse(&cfg).expect("load procured GOES");

        assert_eq!(scenarios.len(), 50, "max_scenarios = 50");
        let s0 = &scenarios[0];
        assert_eq!(s0.scenario_index, 0);
        assert_eq!(s0.months.len(), 1201, "1201 months (TIME 0..1200)");

        // scen 1 / month 0 / 10y spot = 0.043083 (the verified anchor curve point).
        let m0 = &s0.months[0];
        assert_eq!(m0.month, 0);
        let ten = m0.yield_curve.iter().find(|(t, _)| *t == 120).unwrap().1;
        assert!((ten - 0.043083).abs() < 1e-5, "10y t=0 = {ten}");
        assert_eq!(m0.yield_curve.len(), 33);

        // Default mapping → 5 asset classes, total return = price + income.
        assert_eq!(m0.asset_class_returns.as_ref().unwrap().len(), 5);

        // Registers and resolves in a ScenarioRegistry (the inner-loop seam).
        let mut registry = flexible_engine::scenario_registry::ScenarioRegistry::new();
        registry
            .register_generated_set("goes", scenarios)
            .expect("register");
        assert_eq!(registry.names().len(), 50);
        assert!(
            registry.get("goes_001").is_some(),
            "first scenario resolves"
        );
    }

    // ── Dated SERT ClickHouse window & 16-scenario validation tests ─────

    #[test]
    fn sert_window_sql_and_date_guard_enforce_strict_12_month_window() {
        let val = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let sql = build_sert_window_max_date_sql("goes_sert_scenarios", val).unwrap();
        assert_eq!(
            sql,
            "SELECT toString(max(as_of_date)) FROM goes_sert_scenarios \
             WHERE as_of_date > addMonths(toDate('2026-12-31'), -12) \
               AND as_of_date <= toDate('2026-12-31')"
        );
        assert!(build_sert_window_max_date_sql("bad;table", val).is_err());

        let rows_sql = build_sert_rows_sql("goes_sert_scenarios", "2026-03-31").unwrap();
        assert_eq!(
            rows_sql,
            "SELECT ?fields FROM goes_sert_scenarios WHERE as_of_date = toDate('2026-03-31') ORDER BY scen, time"
        );
        assert!(build_sert_rows_sql("goes_sert_scenarios", "not-a-date").is_err());

        // Empty / ClickHouse epoch sentinels NEVER resolve to a published date.
        assert_eq!(resolve_sert_window_as_of_date(None, val).unwrap(), None);
        assert_eq!(resolve_sert_window_as_of_date(Some(""), val).unwrap(), None);
        assert_eq!(
            resolve_sert_window_as_of_date(Some("1970-01-01"), val).unwrap(),
            None
        );
        assert_eq!(
            resolve_sert_window_as_of_date(Some("0000-00-00"), val).unwrap(),
            None
        );

        // Within `(val - 12mo, val]` -> Some.
        assert_eq!(
            resolve_sert_window_as_of_date(Some("2026-03-31"), val).unwrap(),
            Some("2026-03-31".to_string())
        );
        assert_eq!(
            resolve_sert_window_as_of_date(
                Some("2026-03-31"),
                NaiveDate::from_ymd_opt(2026, 3, 31).unwrap()
            )
            .unwrap(),
            Some("2026-03-31".to_string())
        );
        assert_eq!(
            resolve_sert_window_as_of_date(
                Some("2026-03-31"),
                NaiveDate::from_ymd_opt(2027, 3, 30).unwrap()
            )
            .unwrap(),
            Some("2026-03-31".to_string())
        );

        // Boundary & out-of-window dates NEVER silently pass:
        // `as_of_date == val - 12mo` (2027-03-31), after 12mo (`2027-04-01`), or before `as_of_date` (`2026-03-30`).
        for out_of_window in [
            NaiveDate::from_ymd_opt(2027, 3, 31).unwrap(),
            NaiveDate::from_ymd_opt(2027, 4, 1).unwrap(),
            NaiveDate::from_ymd_opt(2026, 3, 30).unwrap(),
        ] {
            assert_eq!(
                resolve_sert_window_as_of_date(Some("2026-03-31"), out_of_window).unwrap(),
                None,
                "valuation_date {out_of_window} must reject 2026-03-31"
            );
        }

        // Malformed string surfaces an error rather than silently disappearing.
        assert!(resolve_sert_window_as_of_date(Some("garbage"), val).is_err());
    }

    #[test]
    fn sert_16_scenario_validation_requires_complete_1_through_16_set() {
        let mapping = resolve_asset_mapping(&[]);

        // Valid 16-scenario stream (`scen` 1..=16, 3 months each).
        let mut valid_rows = Vec::new();
        for scen in 1u16..=16 {
            for time in 0u16..=2 {
                valid_rows.push(row(scen, time));
            }
        }
        let mut asm = GoesScenarioStreamAssembler::new(&mapping, 0.0, &[], 16);
        for r in &valid_rows {
            asm.push_row(r).unwrap();
        }
        let (scenarios, scen_ids) = asm.finish_with_scen_ids();
        let validated =
            validate_sert_scenarios_16(scenarios, &scen_ids, "goes_sert_scenarios", "2026-03-31")
                .unwrap();
        assert_eq!(validated.len(), 16);
        assert_eq!(validated[8].scenario_index, 8); // Scenario 9 baseline
        assert_eq!(validated[11].scenario_index, 11); // Scenario 12 DR

        // Missing scenario 16 (only 1..=15) -> error.
        let mut incomplete_asm = GoesScenarioStreamAssembler::new(&mapping, 0.0, &[], 16);
        for r in valid_rows.iter().filter(|r| r.scen <= 15) {
            incomplete_asm.push_row(r).unwrap();
        }
        let (inc_scens, inc_ids) = incomplete_asm.finish_with_scen_ids();
        let err =
            validate_sert_scenarios_16(inc_scens, &inc_ids, "goes_sert_scenarios", "2026-03-31")
                .unwrap_err()
                .to_string();
        assert!(err.contains("scen 1..=16"), "got: {err}");

        // Wrong scenario ID (`1..=15, 17`) -> error.
        let mut wrong_id_asm = GoesScenarioStreamAssembler::new(&mapping, 0.0, &[], 16);
        for r in &valid_rows {
            let mut r2 = r.clone();
            if r2.scen == 16 {
                r2.scen = 17;
            }
            wrong_id_asm.push_row(&r2).unwrap();
        }
        let (wrong_scens, wrong_ids) = wrong_id_asm.finish_with_scen_ids();
        assert!(
            validate_sert_scenarios_16(
                wrong_scens,
                &wrong_ids,
                "goes_sert_scenarios",
                "2026-03-31"
            )
            .is_err()
        );

        // Inconsistent month count across scenarios -> error.
        let mut uneven_asm = GoesScenarioStreamAssembler::new(&mapping, 0.0, &[], 16);
        for r in valid_rows.iter().filter(|r| !(r.scen == 16 && r.time == 2)) {
            uneven_asm.push_row(r).unwrap();
        }
        let (uneven_scens, uneven_ids) = uneven_asm.finish_with_scen_ids();
        let err_uneven = validate_sert_scenarios_16(
            uneven_scens,
            &uneven_ids,
            "goes_sert_scenarios",
            "2026-03-31",
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_uneven.contains("inconsistent month count"),
            "got: {err_uneven}"
        );
    }

    #[test]
    fn goes_sert_source_deserializes_from_run_config_json() {
        let json = r#"{
            "name": "vm20_sert",
            "source": {
                "kind": "goes_sert",
                "valuation_date": "2026-12-31",
                "observable_curve": [[12, 0.0365], [120, 0.0431], [360, 0.0499]]
            }
        }"#;
        let ns: rips::engine::NamedScenarioSource = serde_json::from_str(json).unwrap();
        assert_eq!(ns.name, "vm20_sert");
        match ns.source {
            rips::engine::ScenarioSourceKind::GoesSert {
                table,
                valuation_date,
                on_missing_published_set,
                observable_curve,
                ..
            } => {
                assert_eq!(table, "goes_sert_scenarios");
                assert_eq!(
                    valuation_date,
                    NaiveDate::from_ymd_opt(2026, 12, 31).unwrap()
                );
                assert_eq!(on_missing_published_set, "generate");
                assert_eq!(observable_curve.len(), 3);
            }
            other => panic!("expected goes_sert source, got {other:?}"),
        }
    }

    /// Gated live ClickHouse integration test verifying 12-month window resolution
    /// against `projections.goes_sert_scenarios` (`2026-03-31`).
    #[test]
    #[ignore = "requires live ClickHouse with projections.goes_sert_scenarios"]
    fn loads_dated_sert_set_within_12_month_window() {
        let make_cfg = |valuation_date: NaiveDate| DatedSertClickhouseConfig {
            table: DEFAULT_GOES_SERT_TABLE,
            valuation_date,
            credit_spread: 0.0,
            mapping: resolve_asset_mapping(&[]),
            blends: Vec::new(),
        };

        // 2026-12-31 falls within (2025-12-31, 2026-12-31] -> resolves 2026-03-31.
        let hit = load_dated_sert_from_clickhouse(&make_cfg(
            NaiveDate::from_ymd_opt(2026, 12, 31).unwrap(),
        ))
        .expect("live ClickHouse SERT read")
        .expect("2026-03-31 must resolve for 2026-12-31");
        assert_eq!(
            hit.1,
            SertSetSource::Published {
                as_of_date: "2026-03-31".to_string()
            }
        );
        assert_eq!(hit.0.len(), 16);
        assert_eq!(hit.0[0].months.len(), 1201, "TIME 0..=1200");
        assert_eq!(hit.0[0].months[0].yield_curve.len(), 33);

        // Out-of-window valuation dates must return `Ok(None)` cleanly.
        let after_window = load_dated_sert_from_clickhouse(&make_cfg(
            NaiveDate::from_ymd_opt(2027, 4, 1).unwrap(),
        ))
        .expect("live ClickHouse SERT read after window");
        assert!(
            after_window.is_none(),
            "2027-04-01 is > 12 months past 2026-03-31"
        );

        let before_window = load_dated_sert_from_clickhouse(&make_cfg(
            NaiveDate::from_ymd_opt(2026, 3, 30).unwrap(),
        ))
        .expect("live ClickHouse SERT read before as_of_date");
        assert!(before_window.is_none(), "2026-03-30 precedes 2026-03-31");
    }

    #[test]
    fn resolve_clickhouse_filter_rejects_half_specified_filter() {
        assert_eq!(resolve_clickhouse_filter(None, None).unwrap(), None);
        assert_eq!(
            resolve_clickhouse_filter(Some("scenario_set"), Some("2026Q1")).unwrap(),
            Some(("scenario_set", "2026Q1"))
        );

        let col_only = resolve_clickhouse_filter(Some("scenario_set"), None)
            .unwrap_err()
            .to_string();
        assert!(
            col_only.contains("filter_column") && col_only.contains("filter_value"),
            "unexpected error: {col_only}"
        );

        let val_only = resolve_clickhouse_filter(None, Some("2026Q1"))
            .unwrap_err()
            .to_string();
        assert!(
            val_only.contains("filter_value") && val_only.contains("filter_column"),
            "unexpected error: {val_only}"
        );
    }
}
