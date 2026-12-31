//! Generic N-dimensional dense rate table
//!
//! Two types handle all actuarial rate table storage:
//!
//! - **`RateTable`**: A dense numeric array with N dimensions. Each dimension
//!   is a numeric range (Issue_Age 18..80, Duration 1..120). All cells in the
//!   cross-product are allocated in a contiguous `Vec<f64>`, enabling stride-based
//!   O(1) lookup and cache-friendly iteration.
//!
//! - **`RateTableSet`**: A collection of `RateTable`s keyed by categorical
//!   labels (Gender, Risk_Class, etc.). The actuary selects a table by its
//!   categorical combination, then looks up numeric keys within it.
//!
//! This separation exists because categorical dimensions don't belong in a dense
//! array — they create wasteful cross-products and force actuaries to think about
//! array indexing for text labels. Instead, categorical selection is a HashMap
//! lookup that returns a purely numeric `RateTable`.
//!
//! # Storage Layout
//!
//! Within a `RateTable`, dimensions are ordered as declared (matching CSV column
//! order). The last dimension varies fastest (row-major / C-order):
//!
//! ```text
//! offset = (key0 - min0) * stride0 + (key1 - min1) * stride1 + ...
//! stride[i] = product of sizes of dimensions i+1..N
//! stride[N-1] = 1
//! ```
//!
//! # Dimensional Limits
//!
//! Dense storage means every cell in the cross-product is allocated, whether
//! or not the CSV has a row for it. Dimensions **multiply**, not add.
//!
//! **Enforced limits (compile-time constants):**
//! - Maximum **6 dimensions** per table
//! - Maximum **16 million cells** (128 MB at 8 bytes per f64)
//!
//! **Practical guidance:**
//!
//! | Dims | Typical use | Example shape | Cells | Memory |
//! |------|-------------|---------------|-------|--------|
//! | 1 | Corridor factors, attained-age rates | 121 ages | 121 | 1 KB |
//! | 2 | Lapse, unit loads | 63 ages × 120 durations | 7,560 | 59 KB |
//! | 2 | Mortality (single table) | 101 ages × 120 durations | 12,120 | 95 KB |
//! | 3 | Uncommon — question the design | 63 ages × 120 dur × 2 | 15,120 | 118 KB |
//! | 4+ | Very rare — needs justification | - | - | - |
//!
//! **When you're tempted to add more dimensions, consider:**
//!
//! 1. **Use `RateTableSet` instead.** Dimensions like Gender, Risk_Class, or
//!    Product_Type should select a different `RateTable` via `RateTableSet`,
//!    not add a dimension to the dense array. The block affinity grouping
//!    already organizes contracts by shared table sets.
//!
//! 2. **Sparse cross-products waste memory.** If only 10% of the cells in a
//!    4D table have real data, the other 90% are zeros consuming memory and
//!    polluting cache lines. Two smaller tables are better.
//!
//! 3. **The last dimension should be the projection axis.** Put Duration or
//!    Policy_Year last so that `slice_1d()` returns a contiguous strip — this
//!    is what the projection loop iterates and it stays hot in L1 cache.
//!
//! The general rule: **numeric axes that participate in offset calculation go in
//! `RateTable`; everything else selects which `RateTable` via `RateTableSet`.**
//!
//! # Examples
//!
//! ```rust,ignore
//! use actuarial_math::common::rate_table::{RateTable, RateTableBuilder, RateTableSet};
//!
//! // 1D table: corridor factors by attained age
//! let table = RateTableBuilder::new("DEFRA_Corridor")
//!     .add_dimension("Attained_Age", 0, 120)
//!     .build_with_fill(1.0)?;
//!
//! let rate = table.get(&[45]);  // attained age 45
//!
//! // 2D table: lapse rates by issue age and duration
//! let table = RateTableBuilder::new("Lapse_2024")
//!     .add_dimension("Issue_Age", 18, 80)
//!     .add_dimension("Duration", 1, 30)
//!     .build_with_fill(0.0)?;
//!
//! let rate = table.get(&[35, 10]);  // issue age 35, duration 10
//!
//! // COI rates: categorical (Gender, Risk_Class) select the table,
//! // numeric (Issue_Age, Duration) are dimensions within it
//! let set = load_rate_table_from_csv("COI_2024", csv_content)?;
//! let table = set.get(&[("Gender", "M"), ("Risk_Class", "NS")]).unwrap();
//! let rate = table.get(&[35, 10]);  // issue age 35, duration 10
//!
//! // Contiguous duration strip for projection loop
//! let durations = table.slice_1d(&[35]).unwrap();
//! ```

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

use serde::Deserialize;

use crate::error::{ActuarialError, ActuarialResult};

/// Maximum number of dimensions allowed per table.
///
/// 6 dimensions is generous for actuarial rate tables. A typical table has 1-3
/// numeric dimensions. If you need more, you should be selecting separate tables
/// via `RateTableSet` rather than adding dimensions.
pub const MAX_DIMENSIONS: usize = 6;

/// Maximum number of cells allowed in a single table (16 million = 128 MB).
///
/// This prevents accidental allocation of huge tables when dimensions multiply.
/// Hitting this limit means the table design should be reconsidered.
pub const MAX_CELLS: usize = 16_000_000;

// ============================================================================
// Dimension
// ============================================================================

/// A single numeric dimension of a rate table.
///
/// Each dimension represents a numeric range (e.g., Issue_Age 18..=80).
/// The index within the dense array is `value - min`.
#[derive(Debug, Clone)]
pub struct Dimension {
    /// Column name (from CSV header)
    pub name: String,
    /// Inclusive minimum value
    pub min: u32,
    /// Inclusive maximum value
    pub max: u32,
    /// Number of entries along this dimension (`max - min + 1`)
    pub size: u32,
    /// Stride: number of elements to skip per unit increment in this dimension.
    /// Computed during build: product of sizes of all subsequent dimensions.
    pub stride: usize,
}

impl Dimension {
    /// Create a numeric dimension.
    pub fn new(name: impl Into<String>, min: u32, max: u32) -> Self {
        assert!(max >= min, "max must be >= min");
        Self {
            name: name.into(),
            min,
            max,
            size: max - min + 1,
            stride: 0, // set during build
        }
    }

    /// Resolve a raw key value to an array index.
    /// Returns `value - min` if in range, `None` otherwise.
    #[inline]
    pub fn resolve_index(&self, value: u32) -> Option<u32> {
        if value < self.min || value > self.max {
            None
        } else {
            Some(value - self.min)
        }
    }
}

impl fmt::Display for Dimension {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}[{}..={}]", self.name, self.min, self.max)
    }
}

// ============================================================================
// RateTable
// ============================================================================

/// A generic N-dimensional dense rate table with purely numeric dimensions.
///
/// All actuarial rate lookups reduce to:
/// 1. Resolve each dimension key to an index (`value - min`)
/// 2. Compute flat offset via strides
/// 3. Read from contiguous array
///
/// For categorical selection (Gender, Risk_Class), use `RateTableSet` which
/// maps categorical label combinations to individual `RateTable` instances.
#[derive(Debug, Clone)]
pub struct RateTable {
    /// Table identifier
    pub name: String,
    /// Dense rate storage (row-major order)
    rates: Vec<f64>,
    /// Optional sparsity mask for CSV-loaded tables whose bounding box contains
    /// unpopulated cells (e.g. triangular select-and-ultimate mortality/COI tables).
    /// `None` means all cells are populated. When `Some(mask)`, `get()` returns
    /// `None` for any cell with `mask[offset] == false` instead of a silent `0.0`.
    populated: Option<Vec<bool>>,
    /// Ordered dimensions (matching construction/CSV column order)
    dimensions: Vec<Dimension>,
    /// Total number of cells (product of all dimension sizes)
    total_size: usize,
}

impl RateTable {
    /// Return a copy of this table with every rate multiplied by `factor` and
    /// clamped to `[0.0, max_val]`.
    pub fn scaled(&self, factor: f64, max_val: f64) -> Self {
        let mut out = self.clone();
        for r in &mut out.rates {
            *r = (*r * factor).clamp(0.0, max_val);
        }
        out
    }

    /// Look up a rate by numeric keys (one per dimension).
    ///
    /// Pass the raw value for each dimension (e.g., issue_age = 35, duration = 10).
    /// Returns `None` if any key is out of bounds or if the cell was not populated
    /// in a sparse CSV table.
    #[inline]
    pub fn get(&self, keys: &[u32]) -> Option<f64> {
        if keys.len() != self.dimensions.len() {
            return None;
        }

        let mut offset: usize = 0;
        for (dim, &key) in self.dimensions.iter().zip(keys.iter()) {
            let idx = dim.resolve_index(key)?;
            offset += idx as usize * dim.stride;
        }

        if let Some(ref mask) = self.populated
            && !*mask.get(offset)?
        {
            return None;
        }

        self.rates.get(offset).copied()
    }

    /// Set a rate at the given keys. Returns error if out of bounds or non-finite.
    #[inline]
    pub fn set(&mut self, keys: &[u32], value: f64) -> ActuarialResult<()> {
        if !value.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "RateTable '{}': non-finite rate value ({value}) for keys {:?}",
                self.name, keys
            )));
        }
        if keys.len() != self.dimensions.len() {
            return Err(ActuarialError::MissingData(format!(
                "Expected {} keys, got {}",
                self.dimensions.len(),
                keys.len()
            )));
        }

        let mut offset: usize = 0;
        for (dim, &key) in self.dimensions.iter().zip(keys.iter()) {
            let idx = dim.resolve_index(key).ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "Key {} out of range for dimension {}",
                    key, dim.name
                ))
            })?;
            offset += idx as usize * dim.stride;
        }

        if let Some(cell) = self.rates.get_mut(offset) {
            *cell = value;
            if let Some(ref mut mask) = self.populated
                && let Some(slot) = mask.get_mut(offset)
            {
                *slot = true;
            }
            Ok(())
        } else {
            Err(ActuarialError::MissingData(format!(
                "Computed offset {} out of range (total_size={})",
                offset, self.total_size
            )))
        }
    }

    /// Optional per-cell population mask (`None` when every cell is populated).
    pub fn populated_mask(&self) -> Option<&[bool]> {
        self.populated.as_deref()
    }

    /// Attach a sparsity mask of length `total_size` (internal helper for sparse loaders/transforms).
    pub(crate) fn with_populated_mask(mut self, mask: Option<Vec<bool>>) -> Self {
        if let Some(ref m) = mask {
            debug_assert_eq!(m.len(), self.total_size);
        }
        self.populated = mask;
        self
    }

    /// Get a reference to the dimensions.
    pub fn dimensions(&self) -> &[Dimension] {
        &self.dimensions
    }

    /// Get a dimension by name.
    pub fn dimension(&self, name: &str) -> Option<&Dimension> {
        self.dimensions.iter().find(|d| d.name == name)
    }

    /// Number of dimensions.
    pub fn ndim(&self) -> usize {
        self.dimensions.len()
    }

    /// Total number of cells in the dense array.
    pub fn total_size(&self) -> usize {
        self.total_size
    }

    /// Get the raw rates slice (for memory mapping, bulk operations, etc.)
    pub fn rates(&self) -> &[f64] {
        &self.rates
    }

    /// Get a mutable reference to the raw rates (for adjustment application).
    pub fn rates_mut(&mut self) -> &mut [f64] {
        &mut self.rates
    }

    /// Create a new table with the same dimensions but rates transformed by `f`.
    pub fn map_rates(&self, f: impl Fn(f64) -> f64) -> Self {
        Self {
            name: self.name.clone(),
            rates: self.rates.iter().map(|&r| f(r)).collect(),
            populated: self.populated.clone(),
            dimensions: self.dimensions.clone(),
            total_size: self.total_size,
        }
    }

    /// Create a new table by applying element-wise operation with another table.
    ///
    /// Both tables must have identical dimensions (count and per-axis `[min..=max]`).
    /// Useful for adjustment application:
    /// `adjusted = base.zip_with(&multipliers, |b, m| b * m)`
    pub fn zip_with(
        &self,
        other: &RateTable,
        f: impl Fn(f64, f64) -> f64,
    ) -> ActuarialResult<Self> {
        if self.dimensions.len() != other.dimensions.len()
            || self
                .dimensions
                .iter()
                .zip(other.dimensions.iter())
                .any(|(a, b)| a.min != b.min || a.max != b.max)
            || self.total_size != other.total_size
        {
            return Err(ActuarialError::Validation(format!(
                "Cannot zip tables with mismatched dimensions: {} vs {}",
                self, other
            )));
        }

        let populated = match (&self.populated, &other.populated) {
            (None, None) => None,
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b.clone()),
            (Some(a), Some(b)) => Some(a.iter().zip(b.iter()).map(|(&x, &y)| x && y).collect()),
        };

        Ok(Self {
            name: self.name.clone(),
            rates: self
                .rates
                .iter()
                .zip(other.rates.iter())
                .map(|(&a, &b)| f(a, b))
                .collect(),
            populated,
            dimensions: self.dimensions.clone(),
            total_size: self.total_size,
        })
    }

    /// Extract a 1D slice for a fixed set of leading dimension keys.
    ///
    /// For example, given a 2D table (Issue_Age, Duration), calling
    /// `slice_1d(&[35])` returns a contiguous slice of rates across all
    /// durations for issue age 35 — exactly what a projection loop needs.
    ///
    /// Returns `None` if the leading keys are out of bounds or if fewer than
    /// `ndim - 1` keys are provided.
    pub fn slice_1d(&self, leading_keys: &[u32]) -> Option<&[f64]> {
        if leading_keys.len() + 1 != self.dimensions.len() {
            return None;
        }

        let mut offset: usize = 0;
        for (dim, &key) in self.dimensions.iter().zip(leading_keys.iter()) {
            let idx = dim.resolve_index(key)?;
            offset += idx as usize * dim.stride;
        }

        let last_dim_size = self.dimensions.last()?.size as usize;
        self.rates.get(offset..offset + last_dim_size)
    }
}

impl fmt::Display for RateTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RateTable({}, dims=[", self.name)?;
        for (i, dim) in self.dimensions.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}", dim)?;
        }
        write!(f, "], {} cells)", self.total_size)
    }
}

// ============================================================================
// Builder
// ============================================================================

/// Builder for constructing a `RateTable`.
///
/// All dimensions are numeric ranges. For categorical selection, use
/// `RateTableSet` instead of adding dimensions here.
pub struct RateTableBuilder {
    name: String,
    dimensions: Vec<Dimension>,
}

impl RateTableBuilder {
    /// Start building a new rate table.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            dimensions: Vec::new(),
        }
    }

    /// Add a numeric dimension (e.g., Issue_Age 18..=80, Duration 1..=120).
    pub fn add_dimension(mut self, name: impl Into<String>, min: u32, max: u32) -> Self {
        self.dimensions.push(Dimension::new(name, min, max));
        self
    }

    /// Build with a pre-populated rates vector.
    ///
    /// The rates must be in row-major order matching the declared dimensions.
    pub fn build(mut self, rates: Vec<f64>) -> ActuarialResult<RateTable> {
        let total_size = self.validate_and_compute_strides()?;

        if rates.len() != total_size {
            return Err(ActuarialError::MissingData(format!(
                "RateTable '{}' expects {} rates, got {}",
                self.name,
                total_size,
                rates.len()
            )));
        }

        if let Some((idx, &bad)) = rates.iter().enumerate().find(|(_, r)| !r.is_finite()) {
            return Err(ActuarialError::Validation(format!(
                "RateTable '{}': non-finite rate ({bad}) at flat index {idx}",
                self.name
            )));
        }

        Ok(RateTable {
            name: self.name,
            rates,
            populated: None,
            dimensions: self.dimensions,
            total_size,
        })
    }

    /// Build with all cells initialized to `fill_value`.
    pub fn build_with_fill(mut self, fill_value: f64) -> ActuarialResult<RateTable> {
        if !fill_value.is_finite() {
            return Err(ActuarialError::Validation(format!(
                "RateTable '{}': non-finite fill value ({fill_value})",
                self.name
            )));
        }
        let total_size = self.validate_and_compute_strides()?;
        Ok(RateTable {
            name: self.name,
            rates: vec![fill_value; total_size],
            populated: None,
            dimensions: self.dimensions,
            total_size,
        })
    }

    /// Validate dimension limits, compute strides, and return total size.
    fn validate_and_compute_strides(&mut self) -> ActuarialResult<usize> {
        if self.dimensions.is_empty() {
            return Err(ActuarialError::MissingData(format!(
                "RateTable '{}': at least one dimension is required",
                self.name
            )));
        }

        if self.dimensions.len() > MAX_DIMENSIONS {
            return Err(ActuarialError::MissingData(format!(
                "RateTable '{}': {} dimensions exceeds maximum of {}. \
                 Consider using RateTableSet for categorical dimensions \
                 or selecting separate tables — see rate_table module docs.",
                self.name,
                self.dimensions.len(),
                MAX_DIMENSIONS
            )));
        }

        let mut stride: usize = 1;
        for dim in self.dimensions.iter_mut().rev() {
            dim.stride = stride;
            stride = stride.checked_mul(dim.size as usize).ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "RateTable '{}': dimension sizes overflow (dimension '{}' with size {})",
                    self.name, dim.name, dim.size
                ))
            })?;
        }

        if stride > MAX_CELLS {
            let breakdown: Vec<String> = self
                .dimensions
                .iter()
                .map(|d| format!("{}({})", d.name, d.size))
                .collect();
            return Err(ActuarialError::MissingData(format!(
                "RateTable '{}': {} total cells exceeds maximum of {} ({:.1} MB). \
                 Dimensions: {} = {}. \
                 Consider using RateTableSet for categorical dimensions \
                 or splitting into smaller tables — see rate_table module docs.",
                self.name,
                stride,
                MAX_CELLS,
                (stride * 8) as f64 / (1024.0 * 1024.0),
                breakdown.join(" × "),
                stride
            )));
        }

        Ok(stride)
    }
}

// ============================================================================
// RateTableSet
// ============================================================================

/// A collection of `RateTable`s keyed by categorical label combinations.
///
/// Categorical dimensions (Gender, Risk_Class, etc.) are handled by selecting
/// the correct `RateTable` from a HashMap, rather than embedding them as
/// dimensions in the dense array. This avoids wasteful cross-products and
/// lets actuaries think in natural terms: "give me the M/NS table."
///
/// # Block Affinity
///
/// `RateTableSet` integrates naturally with block affinity grouping. Contracts
/// sharing the same categorical combination hit the same `RateTable`, which
/// means the same memory pages. Group contracts by their categorical keys to
/// maximize cache reuse.
///
/// # Example
///
/// ```rust,ignore
/// use actuarial_math::common::rate_table::load_rate_table_from_csv;
///
/// let csv = "Gender,Risk_Class,Issue_Age,Duration,Rate\n\
///            M,NS,30,1,0.50\n\
///            M,NS,30,2,0.55\n\
///            F,NS,30,1,0.40\n\
///            F,NS,30,2,0.45";
///
/// let set = load_rate_table_from_csv("COI", csv)?;
///
/// // Select by categorical labels
/// let table = set.get(&[("Gender", "M"), ("Risk_Class", "NS")]).unwrap();
/// assert_eq!(table.get(&[30, 1]), Some(0.50));
///
/// // Iterate all tables (e.g., for batch adjustment)
/// for (labels, table) in set.iter() {
///     println!("{:?}: {} cells", labels, table.total_size());
/// }
/// ```
/// Fast, zero-allocation FNV-1a hash over a sequence of categorical label
/// strings so [`RateTableSet`] probes never allocate a `Vec<String>`.
fn hash_str_iter<'a>(iter: impl Iterator<Item = &'a str>) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for s in iter {
        for &b in s.as_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // Length/field separator so ["AB", "C"] and ["A", "BC"] never collide.
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

#[derive(Debug, Clone)]
pub struct RateTableSet {
    /// Base name for the table set
    pub name: String,
    /// Names of categorical dimensions, in order (e.g., ["Gender", "Risk_Class"])
    categorical_names: Vec<String>,
    /// Stored `(label_values, RateTable)` entries.
    entries: Vec<(Vec<String>, RateTable)>,
    /// Hash bucket index into `entries` for zero-allocation `&[&str]` lookup.
    index: HashMap<u64, Vec<usize>>,
}

impl RateTableSet {
    /// Create a new empty table set.
    pub fn new(name: impl Into<String>, categorical_names: Vec<String>) -> Self {
        Self {
            name: name.into(),
            categorical_names,
            entries: Vec::new(),
            index: HashMap::new(),
        }
    }

    /// Insert a table for a given categorical combination.
    pub fn insert(&mut self, labels: Vec<String>, table: RateTable) {
        let h = hash_str_iter(labels.iter().map(String::as_str));
        let bucket = self.index.entry(h).or_default();
        for &idx in bucket.iter() {
            if self.entries[idx].0 == labels {
                self.entries[idx].1 = table;
                return;
            }
        }
        let idx = self.entries.len();
        self.entries.push((labels, table));
        bucket.push(idx);
    }

    #[inline]
    fn find_index_by_iter<'a, I>(&self, len: usize, iter: I) -> Option<usize>
    where
        I: Iterator<Item = &'a str> + Clone,
    {
        if len != self.categorical_names.len() {
            return None;
        }
        let h = hash_str_iter(iter.clone());
        let bucket = self.index.get(&h)?;
        for &idx in bucket {
            let stored = &self.entries[idx].0;
            if stored.len() == len && stored.iter().map(String::as_str).eq(iter.clone()) {
                return Some(idx);
            }
        }
        None
    }

    /// Look up a table by categorical label pairs (zero-allocation).
    ///
    /// The pairs must match the categorical dimension names and their order.
    /// Returns `None` if the combination doesn't exist.
    pub fn get(&self, label_pairs: &[(&str, &str)]) -> Option<&RateTable> {
        if label_pairs.len() != self.categorical_names.len() {
            return None;
        }
        for ((name, _), expected_name) in label_pairs.iter().zip(self.categorical_names.iter()) {
            if *name != expected_name.as_str() {
                return None;
            }
        }
        let idx =
            self.find_index_by_iter(label_pairs.len(), label_pairs.iter().map(|(_, v)| *v))?;
        Some(&self.entries[idx].1)
    }

    /// Look up a table by categorical label values only (zero-allocation).
    ///
    /// The values must be in the same order as `categorical_names`.
    pub fn get_by_values(&self, label_values: &[&str]) -> Option<&RateTable> {
        let idx = self.find_index_by_iter(label_values.len(), label_values.iter().copied())?;
        Some(&self.entries[idx].1)
    }

    /// Get the names of categorical dimensions.
    pub fn categorical_names(&self) -> &[String] {
        &self.categorical_names
    }

    /// Number of tables in the set.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Iterate over all (label_values, table) pairs.
    pub fn iter(&self) -> impl Iterator<Item = (&Vec<String>, &RateTable)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }

    /// Get a mutable reference to a table by label values (zero-allocation).
    pub fn get_mut_by_values(&mut self, label_values: &[&str]) -> Option<&mut RateTable> {
        let idx = self.find_index_by_iter(label_values.len(), label_values.iter().copied())?;
        Some(&mut self.entries[idx].1)
    }

    /// If this set contains exactly one table (no categorical dimensions),
    /// return a reference to it. Convenience for purely numeric tables loaded
    /// from CSV.
    pub fn single(&self) -> Option<&RateTable> {
        if self.entries.len() == 1 {
            Some(&self.entries[0].1)
        } else {
            None
        }
    }

    /// Apply a transformation to all tables in the set.
    pub fn map_all_rates(&self, f: impl Fn(f64) -> f64) -> Self {
        Self {
            name: self.name.clone(),
            categorical_names: self.categorical_names.clone(),
            entries: self
                .entries
                .iter()
                .map(|(k, v)| (k.clone(), v.map_rates(&f)))
                .collect(),
            index: self.index.clone(),
        }
    }
}

impl fmt::Display for RateTableSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.categorical_names.is_empty() {
            write!(f, "RateTableSet({}, 1 table, no categories)", self.name)?;
        } else {
            write!(
                f,
                "RateTableSet({}, {} tables, categories=[{}])",
                self.name,
                self.entries.len(),
                self.categorical_names.join(", ")
            )?;
        }
        Ok(())
    }
}

// ============================================================================
// CSV Loading
// ============================================================================

/// Load a `RateTableSet` from CSV content.
///
/// The CSV headers drive dimension discovery:
/// - The last column named "Rate" (case-insensitive) holds the values.
/// - All other columns become either numeric dimensions or categorical selectors.
/// - Columns with all-numeric values become numeric dimensions within each `RateTable`.
/// - Columns with any non-numeric value become categorical selectors that partition
///   the data into separate `RateTable` instances within the `RateTableSet`.
///
/// If there are no categorical columns, the result contains a single `RateTable`
/// accessible via `set.single()`.
///
/// # Examples
///
/// A purely numeric CSV (corridor_factors.csv):
/// ```text
/// Attained_Age,Rate
/// 0,2.50
/// 1,2.50
/// ```
/// Produces a `RateTableSet` with one table and no categories.
///
/// A mixed CSV (coi.csv):
/// ```text
/// Gender,Risk_Class,Issue_Age,Policy_Year,Rate
/// M,NS,30,1,0.50
/// ```
/// Produces a `RateTableSet` keyed by (Gender, Risk_Class), each containing
/// a 2D `RateTable` with dimensions (Issue_Age, Policy_Year).
pub fn load_rate_table_from_csv(
    name: impl Into<String>,
    csv_content: &str,
) -> ActuarialResult<RateTableSet> {
    let name = name.into();
    let mut lines = csv_content.lines();

    // Parse header
    let header_line = lines
        .next()
        .ok_or_else(|| ActuarialError::MissingData(format!("RateTable '{}': empty CSV", name)))?;
    let headers: Vec<&str> = header_line.split(',').map(|s| s.trim()).collect();

    if headers.len() < 2 {
        return Err(ActuarialError::MissingData(format!(
            "RateTable '{}': need at least 2 columns (dimension + Rate)",
            name
        )));
    }

    // Find the rate column
    let rate_col = headers
        .iter()
        .rposition(|h| h.eq_ignore_ascii_case("rate"))
        .ok_or_else(|| {
            ActuarialError::MissingData(format!(
                "RateTable '{}': no 'Rate' column found in headers: {:?}",
                name, headers
            ))
        })?;

    let dim_cols: Vec<usize> = (0..headers.len()).filter(|&i| i != rate_col).collect();

    // First pass: collect all data rows with 1-based CSV line numbers. Fields borrow
    // from `csv_content`: an owned `String` per field was half of every allocation the
    // engine made on the ledger-gate run (docs/performance/engine_audit_2026-09.md §4).
    let mut rows: Vec<(usize, Vec<&str>)> = Vec::new();
    for (idx, line) in lines.enumerate() {
        let line_num = idx + 2; // line 1 is the header
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        if fields.len() != headers.len() {
            return Err(ActuarialError::Validation(format!(
                "RateTable '{}': malformed CSV row at line {}: expected {} columns, found {}",
                name,
                line_num,
                headers.len(),
                fields.len()
            )));
        }
        rows.push((line_num, fields));
    }

    if rows.is_empty() {
        return Err(ActuarialError::MissingData(format!(
            "RateTable '{}': no data rows",
            name
        )));
    }

    // Classify each dimension column as numeric or categorical
    let mut is_numeric: Vec<bool> = dim_cols.iter().map(|_| true).collect();
    for (_, row) in &rows {
        for (di, &col) in dim_cols.iter().enumerate() {
            if is_numeric[di] && row[col].parse::<u32>().is_err() {
                is_numeric[di] = false;
            }
        }
    }

    let categorical_indices: Vec<usize> =
        (0..dim_cols.len()).filter(|&di| !is_numeric[di]).collect();
    let numeric_indices: Vec<usize> = (0..dim_cols.len()).filter(|&di| is_numeric[di]).collect();

    let categorical_names: Vec<String> = categorical_indices
        .iter()
        .map(|&di| headers[dim_cols[di]].to_string())
        .collect();
    let numeric_names: Vec<String> = numeric_indices
        .iter()
        .map(|&di| headers[dim_cols[di]].to_string())
        .collect();

    if numeric_indices.is_empty() {
        return Err(ActuarialError::MissingData(format!(
            "RateTable '{}': no numeric dimension columns found. \
             At least one numeric dimension is required.",
            name
        )));
    }

    // Group rows by categorical key
    let mut grouped: HashMap<Vec<String>, Vec<(usize, &Vec<&str>)>> = HashMap::new();
    for (line_num, row) in &rows {
        let cat_key: Vec<String> = categorical_indices
            .iter()
            .map(|&di| row[dim_cols[di]].to_string())
            .collect();
        grouped.entry(cat_key).or_default().push((*line_num, row));
    }

    // For each group, discover numeric dimension ranges and build a RateTable
    let mut set = RateTableSet::new(&name, categorical_names);

    for (cat_key, group_rows) in &grouped {
        // Discover min/max for each numeric dimension within this group
        let mut mins: Vec<u32> = vec![u32::MAX; numeric_indices.len()];
        let mut maxs: Vec<u32> = vec![0; numeric_indices.len()];

        for &(line_num, row) in group_rows {
            for (ni, &di) in numeric_indices.iter().enumerate() {
                let val: u32 = row[dim_cols[di]].parse().map_err(|_| {
                    ActuarialError::MissingData(format!(
                        "RateTable '{}': line {}: non-numeric value '{}' in numeric column '{}'",
                        name, line_num, row[dim_cols[di]], numeric_names[ni]
                    ))
                })?;
                mins[ni] = mins[ni].min(val);
                maxs[ni] = maxs[ni].max(val);
            }
        }

        // Build table for this categorical combination
        let table_name = if cat_key.is_empty() {
            name.clone()
        } else {
            format!("{}[{}]", name, cat_key.join(","))
        };

        let mut builder = RateTableBuilder::new(&table_name);
        for (ni, _) in numeric_indices.iter().enumerate() {
            builder = builder.add_dimension(&numeric_names[ni], mins[ni], maxs[ni]);
        }

        let mut table = builder.build_with_fill(0.0)?;
        let total_size = table.total_size();
        let mut populated_mask = vec![false; total_size];
        let mut populated_count = 0usize;

        // Fill rates and track populated cells so missing cells in sparse/triangular
        // CSVs return `None` from `get()` rather than silently reading `0.0`.
        let mut keys = vec![0u32; numeric_indices.len()];
        for &(line_num, row) in group_rows {
            for (ni, &di) in numeric_indices.iter().enumerate() {
                keys[ni] = row[dim_cols[di]].parse::<u32>().map_err(|_| {
                    ActuarialError::Validation(format!(
                        "RateTable '{}': line {}: non-numeric value '{}' in column '{}'",
                        name, line_num, row[dim_cols[di]], numeric_names[ni]
                    ))
                })?;
            }

            let rate: f64 = row[rate_col].parse().map_err(|_| {
                ActuarialError::Validation(format!(
                    "RateTable '{}': line {}: invalid rate value '{}'",
                    name, line_num, row[rate_col]
                ))
            })?;
            if !rate.is_finite() {
                return Err(ActuarialError::Validation(format!(
                    "RateTable '{}': line {}: non-finite rate value '{}'",
                    name, line_num, row[rate_col]
                )));
            }

            let mut offset = 0usize;
            for (dim, &key) in table.dimensions().iter().zip(keys.iter()) {
                let idx = dim.resolve_index(key).ok_or_else(|| {
                    ActuarialError::Validation(format!(
                        "RateTable '{}': line {}: key {} out of range for dimension '{}'",
                        name, line_num, key, dim.name
                    ))
                })?;
                offset += idx as usize * dim.stride;
            }
            if !populated_mask[offset] {
                populated_mask[offset] = true;
                populated_count += 1;
            }
            table.set(&keys, rate)?;
        }

        if populated_count < total_size {
            table = table.with_populated_mask(Some(populated_mask));
        }

        set.insert(cat_key.clone(), table);
    }

    Ok(set)
}

// ============================================================================
// Set manifest (directory-as-set)
// ============================================================================

/// Marker/manifest file that turns a directory into one logical rate-table set.
pub const SET_MANIFEST_FILE: &str = "set.toml";

/// Parsed form of a `set.toml` manifest.
#[derive(Debug, Deserialize)]
struct SetManifest {
    /// Logical registry key. Defaults to the directory name.
    name: Option<String>,
    /// Categorical dimension names, in lookup order (e.g., ["Gender", "Risk_Class"]).
    categorical: Vec<String>,
    /// One entry per member CSV.
    #[serde(rename = "table", default)]
    tables: Vec<SetManifestTable>,
}

/// One `[[table]]` entry: a member CSV plus its categorical labels.
#[derive(Debug, Deserialize)]
struct SetManifestTable {
    /// CSV filename relative to the set directory.
    file: String,
    /// Categorical labels: `Gender = "M"` or `Risk_Class = ["SPF", "PF", "NS"]`.
    #[serde(flatten)]
    labels: HashMap<String, SetLabelValue>,
}

/// A label value: a single string, or a list aliasing several combos to one table.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum SetLabelValue {
    One(String),
    Many(Vec<String>),
}

impl SetLabelValue {
    fn values(&self) -> Vec<String> {
        match self {
            SetLabelValue::One(v) => vec![v.clone()],
            SetLabelValue::Many(vs) => vs.clone(),
        }
    }
}

// ============================================================================
// Rate Table Registry
// ============================================================================

/// A registry that loads and indexes `RateTableSet`s by logical name.
///
/// The registry bridges product configuration (which references tables by name)
/// and the actual rate data loaded from CSV files.
///
/// # Loading patterns
///
/// 1. **Directory loading**: `load_directory("data/")` scans for `.csv` files,
///    loads each as a `RateTableSet`, and indexes by file stem (e.g., `coi.csv`
///    becomes logical name `"coi"`).
///
/// 2. **Single file**: `load_file("data/coi.csv")` loads one file, indexed by stem.
///
/// 3. **Named insertion**: `insert("custom_name", set)` for programmatically
///    constructed tables.
///
/// # Resolving product tables
///
/// Product TOML files map roles to logical table names via `resolved_tables`.
/// The registry resolves these to actual `&RateTable` references:
///
/// ```rust,ignore
/// let registry = RateTableRegistry::from_directory("data/")?;
///
/// // Product config says COI role → "coi" table, with characteristics Gender=M, Risk_Class=NS
/// let table = registry.resolve("coi", &[("Gender", "M"), ("Risk_Class", "NS")])?;
/// let monthly_coi = table.get(&[35, 1]);  // issue_age=35, policy_year=1
/// ```
///
/// For tables without categorical dimensions (e.g., corridor factors):
/// ```rust,ignore
/// let table = registry.resolve_single("corridor_factors")?;
/// let factor = table.get(&[45]);  // attained_age=45
/// ```
#[derive(Debug)]
pub struct RateTableRegistry {
    sets: std::sync::Arc<HashMap<String, RateTableSet>>,
    access_log: Option<std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>>,
}

/// Raw file captured while loading a [`RateTableRegistry`] directory so callers
/// can hash and pin the exact bytes read at open time without rescanning disk.
#[derive(Debug, Clone)]
pub struct ReadRateTableFile {
    pub path: std::path::PathBuf,
    pub bytes: Vec<u8>,
    /// Logical registry key this file populates (`Some(stem)` for standalone CSVs,
    /// `Some(set_name)` for `set.toml` and every member CSV, `None` for skipped CSVs).
    pub table_name: Option<String>,
    /// `true` if the file was loaded into the registry (including `set.toml` and
    /// its member CSVs); `false` if skipped (e.g., a non-rate-table CSV lacking
    /// a `Rate` column, which is still hashed by `ManifestInputs`).
    pub loaded: bool,
}

impl RateTableRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            sets: std::sync::Arc::new(HashMap::new()),
            access_log: None,
        }
    }

    /// Return a zero-copy handle sharing the same loaded tables with an isolated
    /// per-handle access log for replay dependency narrowing (`#856`).
    pub fn with_access_tracking(&self) -> Self {
        Self {
            sets: std::sync::Arc::clone(&self.sets),
            access_log: Some(std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::BTreeSet::new(),
            ))),
        }
    }

    /// Snapshot of logical table names successfully looked up through this handle.
    pub fn accessed_tables(&self) -> std::collections::BTreeSet<String> {
        self.access_log
            .as_ref()
            .and_then(|log| log.lock().ok().map(|guard| guard.clone()))
            .unwrap_or_default()
    }

    fn record_access(&self, name: &str) {
        if let Some(ref log) = self.access_log
            && let Ok(mut guard) = log.lock()
        {
            guard.insert(name.to_string());
        }
    }

    /// Load all `.csv` files from a directory into the registry.
    ///
    /// Each file is indexed by its stem (filename without extension).
    /// Existing entries with the same name are overwritten.
    pub fn from_directory(dir: impl AsRef<Path>) -> ActuarialResult<Self> {
        let mut registry = Self::new();
        registry.load_directory(dir)?;
        Ok(registry)
    }

    /// Load all `.csv` files and `set.toml` directories from `dir`, returning
    /// the raw bytes of every file read at open time (including skipped
    /// non-rate-table CSVs with `loaded: false`).
    pub fn from_directory_with_bytes(
        dir: impl AsRef<Path>,
    ) -> ActuarialResult<(Self, Vec<ReadRateTableFile>)> {
        let mut registry = Self::new();
        let mut recorded = Vec::new();
        registry.load_directory_inner(dir.as_ref(), &mut |file| recorded.push(file))?;
        Ok((registry, recorded))
    }

    /// Load all `.csv` files from a directory and its subdirectories,
    /// adding to existing entries.
    ///
    /// Recurses into subdirectories so rate tables can be organized by
    /// purpose (e.g., `tables/coi/`, `tables/lapse/`, `tables/mortality/`).
    /// Table names are derived from the file stem regardless of directory depth.
    ///
    /// A subdirectory containing a `set.toml` manifest is loaded as a single
    /// logical `RateTableSet` via [`Self::load_set_directory`] — its CSVs are
    /// not stem-indexed individually and recursion stops at that directory.
    ///
    /// Files that don't have a "Rate" column (i.e., aren't valid rate tables)
    /// are silently skipped. Use `load_file()` for strict loading of individual files.
    pub fn load_directory(&mut self, dir: impl AsRef<Path>) -> ActuarialResult<()> {
        self.load_directory_inner(dir.as_ref(), &mut |_| {})
    }

    fn load_directory_inner(
        &mut self,
        dir: &Path,
        on_read: &mut impl FnMut(ReadRateTableFile),
    ) -> ActuarialResult<()> {
        let mut csv_files = Vec::new();
        let mut set_dirs = Vec::new();
        Self::collect_entries(dir, &mut csv_files, &mut set_dirs)?;

        // Sort for deterministic load order
        csv_files.sort();
        set_dirs.sort();

        for path in csv_files {
            match self.load_file_inner(&path, true, on_read) {
                Ok(()) => {}
                Err(ActuarialError::MissingData(msg)) if msg.contains("no 'Rate' column") => {
                    // Skip non-rate-table CSVs (e.g., contract files)
                    continue;
                }
                Err(e) => return Err(e),
            }
        }

        for path in set_dirs {
            self.load_set_directory_inner(&path, on_read)?;
        }

        Ok(())
    }

    /// Recursively collect `.csv` file paths under a directory, stopping at
    /// (and collecting) any directory that contains a `set.toml` manifest.
    fn collect_entries(
        dir: &Path,
        csv_out: &mut Vec<std::path::PathBuf>,
        set_out: &mut Vec<std::path::PathBuf>,
    ) -> ActuarialResult<()> {
        if dir.join(SET_MANIFEST_FILE).is_file() {
            set_out.push(dir.to_path_buf());
            return Ok(());
        }

        let entries = std::fs::read_dir(dir).map_err(|e| {
            ActuarialError::MissingData(format!("Cannot read directory '{}': {}", dir.display(), e))
        })?;

        for entry in entries {
            let entry = entry.map_err(|e| {
                ActuarialError::MissingData(format!("Failed to read directory entry: {}", e))
            })?;
            let path = entry.path();
            if path.is_dir() {
                Self::collect_entries(&path, csv_out, set_out)?;
            } else if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"))
            {
                csv_out.push(path);
            }
        }

        Ok(())
    }

    /// Load a single CSV file into the registry, indexed by file stem.
    pub fn load_file(&mut self, path: impl AsRef<Path>) -> ActuarialResult<()> {
        self.load_file_inner(path.as_ref(), false, &mut |_| {})
    }

    fn load_file_inner(
        &mut self,
        path: &Path,
        record_skipped: bool,
        on_read: &mut impl FnMut(ReadRateTableFile),
    ) -> ActuarialResult<()> {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "Cannot determine file stem for '{}'",
                    path.display()
                ))
            })?
            .to_string();

        let bytes = std::fs::read(path).map_err(|e| {
            ActuarialError::MissingData(format!("Cannot read '{}': {}", path.display(), e))
        })?;
        let content = std::str::from_utf8(&bytes).map_err(|e| {
            ActuarialError::MissingData(format!("Cannot read '{}': {}", path.display(), e))
        })?;

        match load_rate_table_from_csv(&stem, content) {
            Ok(set) => {
                on_read(ReadRateTableFile {
                    path: path.to_path_buf(),
                    bytes,
                    table_name: Some(stem.clone()),
                    loaded: true,
                });
                std::sync::Arc::make_mut(&mut self.sets).insert(stem, set);
                Ok(())
            }
            Err(ActuarialError::MissingData(msg))
                if record_skipped && msg.contains("no 'Rate' column") =>
            {
                on_read(ReadRateTableFile {
                    path: path.to_path_buf(),
                    bytes,
                    table_name: None,
                    loaded: false,
                });
                Err(ActuarialError::MissingData(msg))
            }
            Err(e) => Err(e),
        }
    }

    /// Load a directory containing a `set.toml` manifest as one `RateTableSet`.
    ///
    /// The manifest names the logical set, declares its categorical dimensions,
    /// and maps each member CSV to one or more categorical combinations:
    ///
    /// ```toml
    /// name = "coi"                          # registry key (default: directory name)
    /// categorical = ["Gender", "Risk_Class"]
    ///
    /// [[table]]
    /// file = "m_ns.csv"
    /// Gender = "M"
    /// Risk_Class = ["SPF", "PF", "NS"]      # list = alias: 3 combos share this table
    /// ```
    ///
    /// Member CSVs must contain only numeric dimensions plus a `Rate` column
    /// (e.g., `Issue_Age,Policy_Year,Rate`) — categorical selection lives in
    /// the manifest, not the data files.
    pub fn load_set_directory(&mut self, dir: impl AsRef<Path>) -> ActuarialResult<()> {
        self.load_set_directory_inner(dir.as_ref(), &mut |_| {})
    }

    fn load_set_directory_inner(
        &mut self,
        dir: &Path,
        on_read: &mut impl FnMut(ReadRateTableFile),
    ) -> ActuarialResult<()> {
        let manifest_path = dir.join(SET_MANIFEST_FILE);
        let manifest_bytes = std::fs::read(&manifest_path).map_err(|e| {
            ActuarialError::MissingData(format!("Cannot read '{}': {}", manifest_path.display(), e))
        })?;
        let manifest_text = std::str::from_utf8(&manifest_bytes).map_err(|e| {
            ActuarialError::MissingData(format!("Cannot read '{}': {}", manifest_path.display(), e))
        })?;
        let manifest: SetManifest = toml::from_str(manifest_text).map_err(|e| {
            ActuarialError::Validation(format!(
                "Invalid set manifest '{}': {}",
                manifest_path.display(),
                e
            ))
        })?;

        let name = match manifest.name {
            Some(ref n) => n.clone(),
            None => dir
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_string)
                .ok_or_else(|| {
                    ActuarialError::Validation(format!(
                        "Set manifest '{}': no `name` and directory name is not valid UTF-8",
                        manifest_path.display()
                    ))
                })?,
        };
        on_read(ReadRateTableFile {
            path: manifest_path.clone(),
            bytes: manifest_bytes,
            table_name: Some(name.clone()),
            loaded: true,
        });

        if manifest.categorical.is_empty() {
            return Err(ActuarialError::Validation(format!(
                "Set '{}': `categorical` must list at least one dimension",
                name
            )));
        }
        if manifest.tables.is_empty() {
            return Err(ActuarialError::Validation(format!(
                "Set '{}': manifest declares no [[table]] entries",
                name
            )));
        }

        let mut set = RateTableSet::new(&name, manifest.categorical.clone());
        let mut listed_files: Vec<String> = Vec::new();

        for entry in &manifest.tables {
            listed_files.push(entry.file.clone());

            // Label keys must exactly match the declared categorical dimensions.
            for key in entry.labels.keys() {
                if !manifest.categorical.contains(key) {
                    return Err(ActuarialError::Validation(format!(
                        "Set '{}': table '{}' has label '{}' not in categorical {:?}",
                        name, entry.file, key, manifest.categorical
                    )));
                }
            }

            let path = dir.join(&entry.file);
            let bytes = std::fs::read(&path).map_err(|e| {
                ActuarialError::MissingData(format!("Cannot read '{}': {}", path.display(), e))
            })?;
            let content = std::str::from_utf8(&bytes).map_err(|e| {
                ActuarialError::MissingData(format!("Cannot read '{}': {}", path.display(), e))
            })?;
            let stem = Path::new(&entry.file)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(entry.file.as_str());
            let loaded = load_rate_table_from_csv(format!("{}[{}]", name, stem), content)?;
            on_read(ReadRateTableFile {
                path,
                bytes,
                table_name: Some(name.clone()),
                loaded: true,
            });
            if !loaded.categorical_names().is_empty() {
                return Err(ActuarialError::Validation(format!(
                    "Set '{}': file '{}' has categorical column(s) {:?}; \
                     set-member CSVs must have only numeric dimensions plus Rate \
                     (categorical selection belongs in set.toml)",
                    name,
                    entry.file,
                    loaded.categorical_names()
                )));
            }
            let table = loaded.single().cloned().ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "Set '{}': file '{}' produced no table",
                    name, entry.file
                ))
            })?;

            // Cartesian expansion of (possibly list-valued) labels, in
            // categorical order. A list value aliases several combos to
            // the same physical table.
            let mut combos: Vec<Vec<String>> = vec![Vec::new()];
            for dim in &manifest.categorical {
                let values = entry
                    .labels
                    .get(dim)
                    .ok_or_else(|| {
                        ActuarialError::Validation(format!(
                            "Set '{}': table '{}' is missing label '{}'",
                            name, entry.file, dim
                        ))
                    })?
                    .values();
                if values.is_empty() {
                    return Err(ActuarialError::Validation(format!(
                        "Set '{}': table '{}' has empty label list for '{}'",
                        name, entry.file, dim
                    )));
                }
                combos = combos
                    .iter()
                    .flat_map(|combo| {
                        values.iter().map(move |v| {
                            let mut next = combo.clone();
                            next.push(v.clone());
                            next
                        })
                    })
                    .collect();
            }

            for combo in combos {
                if set
                    .find_index_by_iter(combo.len(), combo.iter().map(String::as_str))
                    .is_some()
                {
                    return Err(ActuarialError::Validation(format!(
                        "Set '{}': duplicate combination {:?} (file '{}')",
                        name, combo, entry.file
                    )));
                }
                set.insert(combo, table.clone());
            }
        }

        // Catch forgotten [[table]] entries: every CSV in a set directory
        // must be accounted for in the manifest.
        let dir_entries = std::fs::read_dir(dir).map_err(|e| {
            ActuarialError::MissingData(format!("Cannot read directory '{}': {}", dir.display(), e))
        })?;
        for entry in dir_entries {
            let entry = entry.map_err(|e| {
                ActuarialError::MissingData(format!("Failed to read directory entry: {}", e))
            })?;
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("csv"))
            {
                let file_name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                if !listed_files.contains(&file_name) {
                    return Err(ActuarialError::Validation(format!(
                        "Set '{}': CSV '{}' is not listed in {}",
                        name,
                        file_name,
                        manifest_path.display()
                    )));
                }
            }
        }

        std::sync::Arc::make_mut(&mut self.sets).insert(name, set);
        Ok(())
    }

    /// Insert a pre-built `RateTableSet` under a logical name.
    pub fn insert(&mut self, name: impl Into<String>, set: RateTableSet) {
        std::sync::Arc::make_mut(&mut self.sets).insert(name.into(), set);
    }

    /// Get a `RateTableSet` by logical name.
    pub fn get_set(&self, name: &str) -> Option<&RateTableSet> {
        let found = self.sets.get(name);
        if found.is_some() {
            self.record_access(name);
        }
        found
    }

    /// Insert a single `RateTable` into the registry (no categorical dimensions).
    ///
    /// The table is wrapped in a `RateTableSet` with no categories and indexed
    /// by its name. Useful for programmatic table construction in tests.
    pub fn add_table(&mut self, table: RateTable) {
        let name = table.name.clone();
        let mut set = RateTableSet::new(&name, vec![]);
        set.insert(vec![], table);
        std::sync::Arc::make_mut(&mut self.sets).insert(name, set);
    }

    /// Resolve a specific `RateTable` by logical name and categorical label pairs.
    ///
    /// For tables with categorical dimensions (e.g., COI rates by Gender/Risk_Class),
    /// pass the matching label pairs. For tables without categories, pass an empty slice
    /// or use `resolve_single()`.
    pub fn resolve(&self, name: &str, label_pairs: &[(&str, &str)]) -> ActuarialResult<&RateTable> {
        let set = self.sets.get(name).ok_or_else(|| {
            ActuarialError::MissingData(format!(
                "Rate table '{}' not found in registry. Available: [{}]",
                name,
                self.names().collect::<Vec<_>>().join(", ")
            ))
        })?;
        self.record_access(name);

        // If no categorical dimensions, return the single table
        if set.categorical_names().is_empty() {
            return set.single().ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "Rate table '{}' has no categorical dimensions but contains no tables",
                    name
                ))
            });
        }

        set.get(label_pairs).ok_or_else(|| {
            let labels: Vec<String> = label_pairs
                .iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect();
            ActuarialError::MissingData(format!(
                "Rate table '{}' has no entry for [{}]. Categories: [{}]",
                name,
                labels.join(", "),
                set.categorical_names().join(", ")
            ))
        })
    }

    /// Resolve a table that has no categorical dimensions (single table in the set).
    pub fn resolve_single(&self, name: &str) -> ActuarialResult<&RateTable> {
        let set = self.sets.get(name).ok_or_else(|| {
            ActuarialError::MissingData(format!(
                "Rate table '{}' not found in registry. Available: [{}]",
                name,
                self.names().collect::<Vec<_>>().join(", ")
            ))
        })?;
        self.record_access(name);

        set.single().ok_or_else(|| {
            ActuarialError::MissingData(format!(
                "Rate table '{}' has {} categorical tables — use resolve() with label pairs",
                name,
                set.len()
            ))
        })
    }

    /// Resolve a table using a registry key and policy characteristics.
    ///
    /// This is the primary method for bridging product configuration with
    /// loaded rate data. The `table_name` is a registry key (typically a file
    /// stem like `"coi"`). For sets with categorical dimensions, the
    /// `characteristics` map provides the selection values.
    ///
    /// # Categorical matching
    ///
    /// The characteristics keys are matched against the set's categorical
    /// dimension names (case-sensitive). For example, if the set has
    /// dimensions `["Gender", "Risk_Class"]`, the characteristics should
    /// contain entries like `("Gender", "M")` and `("Risk_Class", "NS")`.
    ///
    /// For sets without categorical dimensions, characteristics are ignored.
    pub fn resolve_with_characteristics(
        &self,
        table_name: &str,
        characteristics: &HashMap<String, String>,
    ) -> ActuarialResult<&RateTable> {
        let set = self.sets.get(table_name).ok_or_else(|| {
            ActuarialError::MissingData(format!(
                "Rate table '{}' not found in registry. Available: [{}]",
                table_name,
                self.names().collect::<Vec<_>>().join(", ")
            ))
        })?;
        self.record_access(table_name);

        // No categorical dimensions → return the single table
        if set.categorical_names().is_empty() {
            return set.single().ok_or_else(|| {
                ActuarialError::MissingData(format!(
                    "Rate table '{}' has no categorical dimensions but contains no tables",
                    table_name
                ))
            });
        }

        // Build label pairs from characteristics matching the set's categorical names
        let label_pairs: Vec<(&str, &str)> = set
            .categorical_names()
            .iter()
            .map(|dim_name| {
                let value = characteristics.get(dim_name).ok_or_else(|| {
                    ActuarialError::MissingData(format!(
                        "Rate table '{}' requires characteristic '{}' but it was not provided. \
                         Available characteristics: {:?}",
                        table_name,
                        dim_name,
                        characteristics.keys().collect::<Vec<_>>()
                    ))
                })?;
                Ok((dim_name.as_str(), value.as_str()))
            })
            .collect::<ActuarialResult<Vec<_>>>()?;

        set.get(&label_pairs).ok_or_else(|| {
            let labels: Vec<String> = label_pairs
                .iter()
                .map(|(k, v)| format!("{}={}", k, v))
                .collect();
            ActuarialError::MissingData(format!(
                "Rate table '{}' has no entry for [{}]",
                table_name,
                labels.join(", "),
            ))
        })
    }

    /// Iterator over all logical names in the registry.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.sets.keys().map(|s| s.as_str())
    }

    /// Number of table sets in the registry.
    pub fn len(&self) -> usize {
        self.sets.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }
}

impl Default for RateTableRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Display for RateTableRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RateTableRegistry({} sets: [", self.sets.len())?;
        let mut names: Vec<_> = self.sets.keys().collect();
        names.sort();
        for (i, name) in names.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}", name)?;
        }
        write!(f, "])")
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // --- RateTable tests ---

    #[test]
    fn test_1d_numeric() {
        let table = RateTableBuilder::new("corridor")
            .add_dimension("Attained_Age", 0, 4)
            .build(vec![2.5, 2.5, 2.4, 2.3, 2.2])
            .unwrap();

        assert_eq!(table.get(&[0]), Some(2.5));
        assert_eq!(table.get(&[2]), Some(2.4));
        assert_eq!(table.get(&[4]), Some(2.2));
        assert_eq!(table.get(&[5]), None); // out of bounds
        assert_eq!(table.ndim(), 1);
        assert_eq!(table.total_size(), 5);
    }

    #[test]
    fn test_2d_issue_age_duration() {
        let rates = vec![
            0.10, 0.11, 0.12, // issue age 30, durations 1-3
            0.15, 0.16, 0.17, // issue age 31, durations 1-3
            0.20, 0.21, 0.22, // issue age 32, durations 1-3
        ];
        let table = RateTableBuilder::new("test_2d")
            .add_dimension("Issue_Age", 30, 32)
            .add_dimension("Duration", 1, 3)
            .build(rates)
            .unwrap();

        assert_eq!(table.get(&[30, 1]), Some(0.10));
        assert_eq!(table.get(&[31, 2]), Some(0.16));
        assert_eq!(table.get(&[32, 3]), Some(0.22));
        assert_eq!(table.get(&[29, 1]), None);
        assert_eq!(table.get(&[30, 4]), None);
    }

    #[test]
    fn test_slice_1d() {
        let rates = vec![
            0.10, 0.11, 0.12, // issue age 30, durations 1-3
            0.15, 0.16, 0.17, // issue age 31, durations 1-3
        ];
        let table = RateTableBuilder::new("test_slice")
            .add_dimension("Issue_Age", 30, 31)
            .add_dimension("Duration", 1, 3)
            .build(rates)
            .unwrap();

        let slice = table.slice_1d(&[31]).unwrap();
        assert_eq!(slice, &[0.15, 0.16, 0.17]);

        let slice = table.slice_1d(&[30]).unwrap();
        assert_eq!(slice, &[0.10, 0.11, 0.12]);

        assert!(table.slice_1d(&[29]).is_none()); // out of bounds
    }

    #[test]
    fn test_map_rates() {
        let table = RateTableBuilder::new("base")
            .add_dimension("Duration", 1, 3)
            .build(vec![0.10, 0.20, 0.30])
            .unwrap();

        let adjusted = table.map_rates(|r| r * 1.5);
        assert!((adjusted.get(&[1]).unwrap() - 0.15).abs() < 1e-10);
        assert!((adjusted.get(&[2]).unwrap() - 0.30).abs() < 1e-10);
        assert!((adjusted.get(&[3]).unwrap() - 0.45).abs() < 1e-10);
    }

    #[test]
    fn test_zip_with() {
        let base = RateTableBuilder::new("base")
            .add_dimension("Duration", 1, 3)
            .build(vec![0.10, 0.20, 0.30])
            .unwrap();

        let multiplier = RateTableBuilder::new("adj")
            .add_dimension("Duration", 1, 3)
            .build(vec![0.80, 0.90, 1.00])
            .unwrap();

        let result = base.zip_with(&multiplier, |b, m| b * m).unwrap();
        assert!((result.get(&[1]).unwrap() - 0.08).abs() < 1e-10);
        assert!((result.get(&[2]).unwrap() - 0.18).abs() < 1e-10);
        assert!((result.get(&[3]).unwrap() - 0.30).abs() < 1e-10);
    }

    #[test]
    fn test_build_wrong_size() {
        let result = RateTableBuilder::new("bad")
            .add_dimension("Duration", 1, 3)
            .build(vec![0.10, 0.20]); // 2 rates for 3-cell table
        assert!(result.is_err());
    }

    #[test]
    fn test_too_many_dimensions() {
        let result = RateTableBuilder::new("overkill")
            .add_dimension("d1", 0, 1)
            .add_dimension("d2", 0, 1)
            .add_dimension("d3", 0, 1)
            .add_dimension("d4", 0, 1)
            .add_dimension("d5", 0, 1)
            .add_dimension("d6", 0, 1)
            .add_dimension("d7", 0, 1) // 7th — over the limit
            .build_with_fill(0.0);

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("7 dimensions exceeds maximum of 6"), "{}", err);
    }

    #[test]
    fn test_too_many_cells() {
        let result = RateTableBuilder::new("huge")
            .add_dimension("X", 0, 4999)
            .add_dimension("Y", 0, 4999)
            .build_with_fill(0.0);

        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("exceeds maximum"), "{}", err);
    }

    #[test]
    fn test_six_dimensions_ok() {
        let result = RateTableBuilder::new("six_d")
            .add_dimension("d1", 0, 1)
            .add_dimension("d2", 0, 1)
            .add_dimension("d3", 0, 1)
            .add_dimension("d4", 0, 1)
            .add_dimension("d5", 0, 1)
            .add_dimension("d6", 0, 1)
            .build_with_fill(0.0);

        assert!(result.is_ok());
        assert_eq!(result.unwrap().total_size(), 64);
    }

    #[test]
    fn test_no_dimensions_error() {
        let result = RateTableBuilder::new("empty").build_with_fill(0.0);
        assert!(result.is_err());
    }

    #[test]
    fn test_display() {
        let table = RateTableBuilder::new("test")
            .add_dimension("Issue_Age", 18, 80)
            .add_dimension("Duration", 1, 120)
            .build_with_fill(0.0)
            .unwrap();

        let display = format!("{}", table);
        assert!(display.contains("test"));
        assert!(display.contains("Issue_Age[18..=80]"));
        assert!(display.contains("Duration[1..=120]"));
        assert!(display.contains("7560 cells"));
    }

    #[test]
    fn test_dimension_display() {
        let dim = Dimension::new("Age", 0, 120);
        assert_eq!(format!("{}", dim), "Age[0..=120]");
    }

    // --- CSV loading → RateTableSet tests ---

    #[test]
    fn test_csv_1d_numeric() {
        let csv = "\
Attained_Age,Rate
0,2.5
1,2.5
2,2.4
3,2.3
4,2.2";

        let set = load_rate_table_from_csv("corridor", csv).unwrap();
        assert!(set.categorical_names().is_empty());
        assert_eq!(set.len(), 1);

        let table = set.single().unwrap();
        assert_eq!(table.ndim(), 1);
        assert_eq!(table.get(&[0]), Some(2.5));
        assert_eq!(table.get(&[4]), Some(2.2));
    }

    #[test]
    fn test_csv_2d_numeric() {
        let csv = "\
Issue_Age,Policy_Year,Rate
30,1,0.10
30,2,0.11
31,1,0.15
31,2,0.16";

        let set = load_rate_table_from_csv("unit_load", csv).unwrap();
        assert_eq!(set.len(), 1);

        let table = set.single().unwrap();
        assert_eq!(table.ndim(), 2);
        assert_eq!(table.get(&[30, 1]), Some(0.10));
        assert_eq!(table.get(&[31, 2]), Some(0.16));
    }

    #[test]
    fn test_csv_with_categorical() {
        let csv = "\
Gender,Issue_Age,Duration,Rate
M,30,1,0.50
M,30,2,0.55
F,30,1,0.40
F,30,2,0.45";

        let set = load_rate_table_from_csv("coi", csv).unwrap();
        assert_eq!(set.categorical_names(), &["Gender"]);
        assert_eq!(set.len(), 2);

        let m_table = set.get(&[("Gender", "M")]).unwrap();
        assert_eq!(m_table.ndim(), 2);
        assert_eq!(m_table.get(&[30, 1]), Some(0.50));
        assert_eq!(m_table.get(&[30, 2]), Some(0.55));

        let f_table = set.get(&[("Gender", "F")]).unwrap();
        assert_eq!(f_table.get(&[30, 1]), Some(0.40));
        assert_eq!(f_table.get(&[30, 2]), Some(0.45));
    }

    #[test]
    fn test_csv_4d_coi_becomes_2_cat_2_num() {
        let csv = "\
Gender,Risk_Class,Issue_Age,Policy_Year,Rate
M,NS,30,1,0.50
M,NS,30,2,0.55
M,SM,30,1,0.80
F,NS,30,1,0.40";

        let set = load_rate_table_from_csv("coi_4d", csv).unwrap();
        assert_eq!(set.categorical_names(), &["Gender", "Risk_Class"]);
        assert_eq!(set.len(), 3); // M/NS, M/SM, F/NS

        let m_ns = set.get(&[("Gender", "M"), ("Risk_Class", "NS")]).unwrap();
        assert_eq!(m_ns.ndim(), 2); // Issue_Age, Policy_Year
        assert_eq!(m_ns.get(&[30, 1]), Some(0.50));
        assert_eq!(m_ns.get(&[30, 2]), Some(0.55));

        let m_sm = set.get(&[("Gender", "M"), ("Risk_Class", "SM")]).unwrap();
        assert_eq!(m_sm.get(&[30, 1]), Some(0.80));

        let f_ns = set.get(&[("Gender", "F"), ("Risk_Class", "NS")]).unwrap();
        assert_eq!(f_ns.get(&[30, 1]), Some(0.40));

        // F/SM has no data
        assert!(set.get(&[("Gender", "F"), ("Risk_Class", "SM")]).is_none());
    }

    #[test]
    fn test_rate_table_set_get_by_values() {
        let csv = "\
Gender,Issue_Age,Rate
M,30,0.50
F,30,0.40";

        let set = load_rate_table_from_csv("test", csv).unwrap();

        let table = set.get_by_values(&["M"]).unwrap();
        assert_eq!(table.get(&[30]), Some(0.50));

        let table = set.get_by_values(&["F"]).unwrap();
        assert_eq!(table.get(&[30]), Some(0.40));

        assert!(set.get_by_values(&["X"]).is_none());
    }

    #[test]
    fn test_rate_table_set_display() {
        let csv = "\
Gender,Issue_Age,Rate
M,30,0.50
F,30,0.40";

        let set = load_rate_table_from_csv("test", csv).unwrap();
        let display = format!("{}", set);
        assert!(display.contains("test"));
        assert!(display.contains("2 tables"));
        assert!(display.contains("Gender"));
    }

    #[test]
    fn test_rate_table_set_display_no_categories() {
        let csv = "\
Age,Rate
30,0.50";

        let set = load_rate_table_from_csv("simple", csv).unwrap();
        let display = format!("{}", set);
        assert!(display.contains("no categories"));
    }

    #[test]
    fn test_rate_table_set_map_all() {
        let csv = "\
Gender,Duration,Rate
M,1,0.10
M,2,0.20
F,1,0.30
F,2,0.40";

        let set = load_rate_table_from_csv("test", csv).unwrap();
        let doubled = set.map_all_rates(|r| r * 2.0);

        let m = doubled.get_by_values(&["M"]).unwrap();
        assert!((m.get(&[1]).unwrap() - 0.20).abs() < 1e-10);
        assert!((m.get(&[2]).unwrap() - 0.40).abs() < 1e-10);

        let f = doubled.get_by_values(&["F"]).unwrap();
        assert!((f.get(&[1]).unwrap() - 0.60).abs() < 1e-10);
    }

    // ========================================================================
    // RateTableRegistry tests
    // ========================================================================

    #[test]
    fn registry_load_directory() {
        let registry = RateTableRegistry::from_directory("../starter/data/tables").unwrap();

        assert!(
            registry.len() >= 3,
            "Expected at least 3 table sets, got {}",
            registry.len()
        );

        // Check specific tables exist
        assert!(registry.get_set("coi").is_some(), "coi table not loaded");
        assert!(
            registry.get_set("corridor_factors").is_some(),
            "corridor_factors not loaded"
        );
        assert!(
            registry.get_set("unit_load").is_some(),
            "unit_load not loaded"
        );
    }

    #[test]
    fn registry_resolve_single_table() {
        let registry = RateTableRegistry::from_directory("../starter/data/tables").unwrap();

        // corridor_factors has no categorical dimensions — 1D by Attained_Age
        let table = registry.resolve_single("corridor_factors").unwrap();
        let factor = table.get(&[45]).unwrap();
        assert!(factor > 1.0, "Corridor factor at age 45 should be > 1.0");
    }

    #[test]
    fn registry_resolve_categorical_table() {
        let registry = RateTableRegistry::from_directory("../starter/data/tables").unwrap();

        // coi has Gender and Risk_Class categorical dimensions
        let table = registry
            .resolve("coi", &[("Gender", "M"), ("Risk_Class", "NS")])
            .unwrap();
        let rate = table.get(&[35, 1]).unwrap();
        assert!(rate > 0.0, "COI rate for M/NS age 35 year 1 should be > 0");
    }

    #[test]
    fn registry_resolve_missing_name_errors() {
        let registry = RateTableRegistry::new();
        let err = registry.resolve("nonexistent", &[]).unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("not found in registry"), "Got: {}", msg);
    }

    #[test]
    fn registry_resolve_wrong_labels_errors() {
        let registry = RateTableRegistry::from_directory("../starter/data/tables").unwrap();
        let err = registry
            .resolve("coi", &[("Gender", "X"), ("Risk_Class", "NS")])
            .unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("no entry for"), "Got: {}", msg);
    }

    #[test]
    fn registry_resolve_single_on_categorical_errors() {
        let registry = RateTableRegistry::from_directory("../starter/data/tables").unwrap();
        let err = registry.resolve_single("coi").unwrap_err();
        let msg = format!("{}", err);
        assert!(msg.contains("categorical tables"), "Got: {}", msg);
    }

    #[test]
    fn registry_load_single_file() {
        let mut registry = RateTableRegistry::new();
        registry
            .load_file("../starter/data/tables/corridor/corridor_factors.csv")
            .unwrap();
        assert_eq!(registry.len(), 1);
        assert!(registry.get_set("corridor_factors").is_some());
    }

    #[test]
    fn registry_insert_programmatic() {
        let mut registry = RateTableRegistry::new();
        let table = RateTableBuilder::new("custom")
            .add_dimension("Age", 0, 10)
            .build_with_fill(0.5)
            .unwrap();
        let mut set = RateTableSet::new("custom", vec![]);
        set.insert(vec![], table);
        registry.insert("my_custom_table", set);

        let t = registry.resolve_single("my_custom_table").unwrap();
        assert!((t.get(&[5]).unwrap() - 0.5).abs() < 1e-10);
    }

    #[test]
    fn registry_display() {
        let registry = RateTableRegistry::from_directory("../starter/data/tables").unwrap();
        let display = format!("{}", registry);
        assert!(display.contains("RateTableRegistry("));
        assert!(display.contains("coi"));
    }

    #[test]
    fn registry_unit_load_no_categories() {
        let registry = RateTableRegistry::from_directory("../starter/data/tables").unwrap();
        // unit_load is 2D (Issue_Age, Policy_Year) with no categorical columns
        let table = registry.resolve_single("unit_load").unwrap();
        let rate = table.get(&[35, 1]).unwrap();
        assert!(rate >= 0.0, "Unit load rate should be non-negative");
    }

    // ========================================================================
    // Directory-as-set (set.toml) tests
    // ========================================================================

    fn write_set_dir(dir: &Path, manifest: &str, files: &[(&str, &str)]) {
        std::fs::write(dir.join(SET_MANIFEST_FILE), manifest).unwrap();
        for (name, content) in files {
            std::fs::write(dir.join(name), content).unwrap();
        }
    }

    const SET_CSV_M: &str = "Issue_Age,Policy_Year,Rate\n35,1,0.10\n35,2,0.11\n";
    const SET_CSV_F: &str = "Issue_Age,Policy_Year,Rate\n35,1,0.20\n35,2,0.21\n";

    #[test]
    fn set_directory_loads_under_logical_name() {
        let tmp = tempfile::tempdir().unwrap();
        let set_dir = tmp.path().join("rates");
        std::fs::create_dir(&set_dir).unwrap();
        write_set_dir(
            &set_dir,
            r#"
name = "coi_test"
categorical = ["Gender"]

[[table]]
file = "m.csv"
Gender = "M"

[[table]]
file = "f.csv"
Gender = "F"
"#,
            &[("m.csv", SET_CSV_M), ("f.csv", SET_CSV_F)],
        );

        let registry = RateTableRegistry::from_directory(tmp.path()).unwrap();
        // Registered under manifest name, not file stems or dir name
        assert!(registry.get_set("coi_test").is_some());
        assert!(registry.get_set("m").is_none());
        assert!(registry.get_set("rates").is_none());

        let m = registry.resolve("coi_test", &[("Gender", "M")]).unwrap();
        let f = registry.resolve("coi_test", &[("Gender", "F")]).unwrap();
        assert!((m.get(&[35, 1]).unwrap() - 0.10).abs() < 1e-12);
        assert!((f.get(&[35, 1]).unwrap() - 0.20).abs() < 1e-12);
    }

    #[test]
    fn set_directory_name_defaults_to_dir_name() {
        let tmp = tempfile::tempdir().unwrap();
        let set_dir = tmp.path().join("my_set");
        std::fs::create_dir(&set_dir).unwrap();
        write_set_dir(
            &set_dir,
            "categorical = [\"Gender\"]\n\n[[table]]\nfile = \"m.csv\"\nGender = \"M\"\n",
            &[("m.csv", SET_CSV_M)],
        );

        let registry = RateTableRegistry::from_directory(tmp.path()).unwrap();
        assert!(registry.get_set("my_set").is_some());
    }

    #[test]
    fn set_directory_alias_combos_share_table() {
        let tmp = tempfile::tempdir().unwrap();
        let set_dir = tmp.path().join("cso");
        std::fs::create_dir(&set_dir).unwrap();
        write_set_dir(
            &set_dir,
            r#"
name = "cso_test"
categorical = ["Gender", "Risk_Class"]

[[table]]
file = "m.csv"
Gender = "M"
Risk_Class = ["SPF", "PF", "NS"]

[[table]]
file = "f.csv"
Gender = "F"
Risk_Class = ["SPF", "PF", "NS"]
"#,
            &[("m.csv", SET_CSV_M), ("f.csv", SET_CSV_F)],
        );

        let registry = RateTableRegistry::from_directory(tmp.path()).unwrap();
        let set = registry.get_set("cso_test").unwrap();
        assert_eq!(set.len(), 6, "3 aliases × 2 files = 6 combos");

        // All aliased combos resolve to identical rates
        let mut chars = HashMap::new();
        chars.insert("Gender".to_string(), "M".to_string());
        for rc in ["SPF", "PF", "NS"] {
            chars.insert("Risk_Class".to_string(), rc.to_string());
            let t = registry
                .resolve_with_characteristics("cso_test", &chars)
                .unwrap();
            assert!(
                (t.get(&[35, 2]).unwrap() - 0.11).abs() < 1e-12,
                "class {}",
                rc
            );
        }
    }

    #[test]
    fn set_directory_rejects_categorical_columns_in_member_csv() {
        let tmp = tempfile::tempdir().unwrap();
        let set_dir = tmp.path().join("bad");
        std::fs::create_dir(&set_dir).unwrap();
        write_set_dir(
            &set_dir,
            "name = \"bad\"\ncategorical = [\"Gender\"]\n\n[[table]]\nfile = \"m.csv\"\nGender = \"M\"\n",
            &[("m.csv", "Gender,Issue_Age,Rate\nM,35,0.1\n")],
        );

        let err = RateTableRegistry::from_directory(tmp.path()).unwrap_err();
        assert!(format!("{}", err).contains("categorical column"), "{}", err);
    }

    #[test]
    fn set_directory_rejects_missing_label_and_duplicates_and_unlisted() {
        // Missing label
        let tmp = tempfile::tempdir().unwrap();
        let set_dir = tmp.path().join("s1");
        std::fs::create_dir(&set_dir).unwrap();
        write_set_dir(
            &set_dir,
            "name = \"s1\"\ncategorical = [\"Gender\", \"Risk_Class\"]\n\n[[table]]\nfile = \"m.csv\"\nGender = \"M\"\n",
            &[("m.csv", SET_CSV_M)],
        );
        let err = RateTableRegistry::from_directory(tmp.path()).unwrap_err();
        assert!(format!("{}", err).contains("missing label"), "{}", err);

        // Duplicate combo
        let tmp = tempfile::tempdir().unwrap();
        let set_dir = tmp.path().join("s2");
        std::fs::create_dir(&set_dir).unwrap();
        write_set_dir(
            &set_dir,
            "name = \"s2\"\ncategorical = [\"Gender\"]\n\n[[table]]\nfile = \"m.csv\"\nGender = \"M\"\n\n[[table]]\nfile = \"f.csv\"\nGender = \"M\"\n",
            &[("m.csv", SET_CSV_M), ("f.csv", SET_CSV_F)],
        );
        let err = RateTableRegistry::from_directory(tmp.path()).unwrap_err();
        assert!(
            format!("{}", err).contains("duplicate combination"),
            "{}",
            err
        );

        // Unlisted CSV in the set directory
        let tmp = tempfile::tempdir().unwrap();
        let set_dir = tmp.path().join("s3");
        std::fs::create_dir(&set_dir).unwrap();
        write_set_dir(
            &set_dir,
            "name = \"s3\"\ncategorical = [\"Gender\"]\n\n[[table]]\nfile = \"m.csv\"\nGender = \"M\"\n",
            &[("m.csv", SET_CSV_M), ("stray.csv", SET_CSV_F)],
        );
        let err = RateTableRegistry::from_directory(tmp.path()).unwrap_err();
        assert!(format!("{}", err).contains("not listed"), "{}", err);
    }

    #[test]
    fn plain_directories_unaffected_by_set_support() {
        // A directory without set.toml keeps stem-indexing its CSVs.
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("plain");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("alpha.csv"), SET_CSV_M).unwrap();
        std::fs::write(sub.join("beta.csv"), SET_CSV_F).unwrap();

        let registry = RateTableRegistry::from_directory(tmp.path()).unwrap();
        assert!(registry.get_set("alpha").is_some());
        assert!(registry.get_set("beta").is_some());
    }

    #[test]
    fn csv_loader_rejects_malformed_rows_and_non_finite_rates_and_tracks_missing_cells() {
        // Malformed row with wrong column count must error instead of silently skipping.
        let malformed = "Age,Rate\n30,0.01\n31\n32,0.03\n";
        let err = load_rate_table_from_csv("bad_cols", malformed)
            .unwrap_err()
            .to_string();
        assert!(err.contains("line 3") && err.contains("malformed"), "{err}");

        // Non-finite rates (NaN, inf, -inf) must be rejected.
        for bad_val in ["NaN", "inf", "-inf"] {
            let csv = format!("Age,Rate\n30,0.01\n31,{bad_val}\n");
            let err = load_rate_table_from_csv("nonfinite", &csv)
                .unwrap_err()
                .to_string();
            assert!(err.contains("non-finite"), "{bad_val}: {err}");
        }

        // Sparse/triangular CSV must return None (not 0.0) for unpopulated cells.
        let sparse = "Issue_Age,Policy_Year,Rate\n30,1,0.01\n30,2,0.02\n31,1,0.03\n";
        let set = load_rate_table_from_csv("sparse", sparse).unwrap();
        let t = set.single().unwrap();
        assert_eq!(t.get(&[30, 1]), Some(0.01));
        assert_eq!(t.get(&[30, 2]), Some(0.02));
        assert_eq!(t.get(&[31, 1]), Some(0.03));
        assert_eq!(t.get(&[31, 2]), None);
    }

    #[test]
    fn zip_with_rejects_mismatched_dimensions_even_with_equal_total_size() {
        let a = RateTableBuilder::new("a")
            .add_dimension("X", 0, 1)
            .add_dimension("Y", 0, 5)
            .build_with_fill(1.0)
            .unwrap();
        let b = RateTableBuilder::new("b")
            .add_dimension("X", 0, 2)
            .add_dimension("Y", 0, 3)
            .build_with_fill(2.0)
            .unwrap();
        assert_eq!(a.total_size(), b.total_size());
        assert!(a.zip_with(&b, |x, y| x * y).is_err());

        // Same shape but shifted bounds also rejected.
        let c = RateTableBuilder::new("c")
            .add_dimension("X", 1, 2)
            .add_dimension("Y", 0, 5)
            .build_with_fill(2.0)
            .unwrap();
        assert!(a.zip_with(&c, |x, y| x * y).is_err());
    }

    #[test]
    fn access_tracking_shares_storage_and_isolates_handles() {
        let mut reg = RateTableRegistry::new();
        reg.add_table(
            RateTableBuilder::new("t1")
                .add_dimension("Age", 30, 31)
                .build_with_fill(0.01)
                .unwrap(),
        );
        reg.add_table(
            RateTableBuilder::new("t2")
                .add_dimension("Age", 30, 31)
                .build_with_fill(0.02)
                .unwrap(),
        );

        let h1 = reg.with_access_tracking();
        let h2 = reg.with_access_tracking();
        assert!(std::sync::Arc::ptr_eq(&reg.sets, &h1.sets));
        assert!(std::sync::Arc::ptr_eq(&reg.sets, &h2.sets));
        assert!(h1.resolve_single("t1").is_ok());
        assert!(h1.get_set("missing").is_none());
        assert!(h2.get_set("t2").is_some());

        assert_eq!(
            h1.accessed_tables().into_iter().collect::<Vec<_>>(),
            vec!["t1".to_string()]
        );
        assert_eq!(
            h2.accessed_tables().into_iter().collect::<Vec<_>>(),
            vec!["t2".to_string()]
        );
        assert!(reg.accessed_tables().is_empty());
    }
}
