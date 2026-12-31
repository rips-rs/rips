//! TOML configuration loading for reinsurance treaties.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::ActuarialError;

use super::treaty::{Treaty, TreatyAssignment};

/// Top-level reinsurance configuration, loadable from TOML.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReinsuranceConfig {
    /// Treaty definitions.
    pub treaties: Vec<Treaty>,
    /// Treaty-to-product assignments.
    #[serde(default)]
    pub assignments: Vec<TreatyAssignment>,
}

impl ReinsuranceConfig {
    /// Load from a TOML file.
    pub fn from_file(path: &Path) -> Result<Self, ActuarialError> {
        let content = std::fs::read_to_string(path).map_err(|e| {
            ActuarialError::Validation(format!(
                "Failed to read reinsurance config {}: {}",
                path.display(),
                e
            ))
        })?;
        Self::parse(&content)
    }

    /// Parse from a TOML string.
    pub fn parse(toml_content: &str) -> Result<Self, ActuarialError> {
        toml::from_str(toml_content).map_err(|e| {
            ActuarialError::Validation(format!("Failed to parse reinsurance config: {}", e))
        })
    }

    /// Validate all treaties and assignments loudly (`spec/reinsurance-engine-wiring` REQ-104).
    ///
    /// Rejects duplicate/empty treaty IDs, out-of-range or non-finite parameters,
    /// inverted date windows (`expiry_date < effective_date`), dangling assignment
    /// treaty IDs, and duplicate or overlapping wildcard product assignments.
    pub fn validate(&self) -> Result<(), ActuarialError> {
        let mut seen_treaties = HashSet::with_capacity(self.treaties.len());
        for treaty in &self.treaties {
            let id = treaty.id();
            if id.trim().is_empty() {
                return Err(ActuarialError::Validation(
                    "reinsurance treaty_id must be non-empty".into(),
                ));
            }
            if !seen_treaties.insert(id) {
                return Err(ActuarialError::Validation(format!(
                    "duplicate reinsurance treaty_id '{id}'"
                )));
            }
            if let Some(exp) = treaty.expiry_date()
                && exp < treaty.effective_date()
            {
                return Err(ActuarialError::Validation(format!(
                    "reinsurance treaty '{id}': expiry_date ({exp}) precedes effective_date ({})",
                    treaty.effective_date()
                )));
            }
            match treaty {
                Treaty::Coinsurance(c) => {
                    if !c.ceded_percentage.is_finite() || !(0.0..=1.0).contains(&c.ceded_percentage)
                    {
                        return Err(ActuarialError::Validation(format!(
                            "coinsurance treaty '{id}': ceded_percentage ({}) must be finite and in [0.0, 1.0]",
                            c.ceded_percentage
                        )));
                    }
                    if let Some(cr) = c.commission_rate
                        && (!cr.is_finite() || !(0.0..=1.0).contains(&cr))
                    {
                        return Err(ActuarialError::Validation(format!(
                            "coinsurance treaty '{id}': commission_rate ({cr}) must be finite and in [0.0, 1.0]"
                        )));
                    }
                }
                Treaty::Yrt(y) => {
                    if !y.retention.is_finite() || y.retention < 0.0 {
                        return Err(ActuarialError::Validation(format!(
                            "YRT treaty '{id}': retention ({}) must be finite and >= 0.0",
                            y.retention
                        )));
                    }
                    if y.yrt_rates.is_empty() {
                        return Err(ActuarialError::Validation(format!(
                            "YRT treaty '{id}': yrt_rates table must not be empty"
                        )));
                    }
                    for (idx, &rate) in y.yrt_rates.iter().enumerate() {
                        if !rate.is_finite() || rate < 0.0 {
                            let age = y.min_age.saturating_add(idx as u32);
                            return Err(ActuarialError::Validation(format!(
                                "YRT treaty '{id}': invalid rate ({rate}) at attained age {age}"
                            )));
                        }
                    }
                }
            }
        }

        let mut wildcard_treaty: Option<&str> = None;
        let mut seen_products: HashSet<&str> = HashSet::new();
        for assignment in &self.assignments {
            if !seen_treaties.contains(assignment.treaty_id.as_str()) {
                return Err(ActuarialError::Validation(format!(
                    "reinsurance assignment references unknown treaty_id '{}'",
                    assignment.treaty_id
                )));
            }
            if assignment.product_codes.is_empty() {
                if let Some(prev) = wildcard_treaty {
                    return Err(ActuarialError::Validation(format!(
                        "ambiguous wildcard reinsurance assignments: both '{prev}' and '{}' apply to all products (v1 permits one treaty per product)",
                        assignment.treaty_id
                    )));
                }
                if !seen_products.is_empty() {
                    return Err(ActuarialError::Validation(format!(
                        "ambiguous wildcard reinsurance assignment '{}' overlaps product-specific assignments (v1 permits one treaty per product)",
                        assignment.treaty_id
                    )));
                }
                wildcard_treaty = Some(assignment.treaty_id.as_str());
            } else {
                if let Some(prev) = wildcard_treaty {
                    return Err(ActuarialError::Validation(format!(
                        "ambiguous reinsurance assignment '{}' overlaps wildcard assignment '{prev}' (v1 permits one treaty per product)",
                        assignment.treaty_id
                    )));
                }
                for code in &assignment.product_codes {
                    if code.trim().is_empty() {
                        return Err(ActuarialError::Validation(format!(
                            "reinsurance assignment for treaty '{}' contains empty product_code",
                            assignment.treaty_id
                        )));
                    }
                    if !seen_products.insert(code.as_str()) {
                        return Err(ActuarialError::Validation(format!(
                            "product '{code}' is matched by multiple reinsurance assignments (v1 permits one treaty per product)"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Look up a treaty definition by its ID.
    pub fn treaty_by_id(&self, treaty_id: &str) -> Option<&Treaty> {
        self.treaties.iter().find(|t| t.id() == treaty_id)
    }

    /// Distinct explicit product codes listed across all treaty assignments.
    pub fn assigned_product_codes(&self) -> Vec<&str> {
        let mut codes: Vec<&str> = self
            .assignments
            .iter()
            .flat_map(|a| a.product_codes.iter().map(String::as_str))
            .collect();
        codes.sort_unstable();
        codes.dedup();
        codes
    }

    /// Find the treaty assigned to a given product code.
    /// Returns the first matching treaty, or None.
    pub fn find_treaty_for(&self, product_code: &str) -> Option<&Treaty> {
        for assignment in &self.assignments {
            if assignment.product_codes.is_empty()
                || assignment.product_codes.iter().any(|c| c == product_code)
            {
                return self.treaty_by_id(&assignment.treaty_id);
            }
        }
        None
    }
}
