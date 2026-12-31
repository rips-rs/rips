//! Table Lineage Tracking
//!
//! Provides audit trails for table construction with SHA-256 fingerprinting.
//! This is critical for regulatory compliance and reproducibility.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;

use crate::AdjustmentOrder;
use crate::git::SourceProvenance;

/// A cryptographic fingerprint for tamper-evident audit trails
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Fingerprint(String);

impl Fingerprint {
    /// Create a new fingerprint from bytes
    pub fn from_bytes(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let result = hasher.finalize();
        Self(hex::encode(result))
    }

    /// Create a fingerprint from a string
    pub fn from_string(s: &str) -> Self {
        Self::from_bytes(s.as_bytes())
    }

    /// Get the hex-encoded fingerprint string
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Get the first N characters for display
    pub fn short(&self, n: usize) -> &str {
        &self.0[..n.min(self.0.len())]
    }
}

impl std::fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

// Simple hex encoding since we don't want to add another dependency
mod hex {
    pub fn encode(bytes: impl AsRef<[u8]>) -> String {
        bytes
            .as_ref()
            .iter()
            .map(|b| format!("{:02x}", b))
            .collect()
    }
}

/// Reference to a component used in table construction
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComponentReference {
    /// Unique identifier for this component
    pub id: String,
    /// Human-readable name
    pub name: String,
    /// Version or date of the component
    pub version: Option<String>,
    /// Additional metadata
    pub metadata: HashMap<String, String>,
}

impl ComponentReference {
    /// Create a new component reference
    pub fn new(id: impl Into<String>, name: impl Into<String>, version: Option<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            version,
            metadata: HashMap::new(),
        }
    }

    /// Add metadata to this component reference
    pub fn with_metadata(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.metadata.insert(key.into(), value.into());
        self
    }

    /// Compute fingerprint of this component reference.
    ///
    /// Includes id, name, version, and all metadata (sorted by key for
    /// determinism). This means that embedding a file content hash as
    /// metadata makes it part of the tamper-evident chain.
    pub fn fingerprint(&self) -> Fingerprint {
        let mut hasher = sha2::Sha256::new();
        hasher.update(self.id.as_bytes());
        hasher.update(b":");
        hasher.update(self.name.as_bytes());
        hasher.update(b":");
        if let Some(ref v) = self.version {
            hasher.update(v.as_bytes());
        }
        if !self.metadata.is_empty() {
            // Sort keys for deterministic hashing
            let mut keys: Vec<&String> = self.metadata.keys().collect();
            keys.sort();
            for key in keys {
                hasher.update(b"\n");
                hasher.update(key.as_bytes());
                hasher.update(b"=");
                hasher.update(self.metadata[key].as_bytes());
            }
        }
        let result = hasher.finalize();
        Fingerprint(hex::encode(result))
    }
}

/// Complete audit trail for how a table was constructed
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableLineage {
    /// Name of the resulting table
    pub name: String,
    /// When this lineage was created
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Base table reference
    pub base: Option<ComponentReference>,
    /// Multiplicative adjustments applied
    pub multiplicative_adjustments: Vec<ComponentReference>,
    /// Additive adjustments applied
    pub additive_adjustments: Vec<ComponentReference>,
    /// Order in which adjustments were applied
    pub adjustment_order: AdjustmentOrder,
    /// Additional notes
    pub notes: Option<String>,
    /// Source provenance (git commit, file hash, etc.)
    pub source_provenance: Option<SourceProvenance>,
}

impl TableLineage {
    /// Compute the fingerprint of this entire lineage
    ///
    /// The fingerprint includes source provenance if available, ensuring
    /// that tables loaded from different sources or commits have different fingerprints.
    pub fn fingerprint(&self) -> Fingerprint {
        let mut hasher = Sha256::new();

        hasher.update(self.name.as_bytes());
        hasher.update(self.adjustment_order.name().as_bytes());

        if let Some(ref base) = self.base {
            hasher.update(base.fingerprint().as_str().as_bytes());
        }

        for adj in &self.multiplicative_adjustments {
            hasher.update(b"mult:");
            hasher.update(adj.fingerprint().as_str().as_bytes());
        }

        for adj in &self.additive_adjustments {
            hasher.update(b"add:");
            hasher.update(adj.fingerprint().as_str().as_bytes());
        }

        // Include source provenance in fingerprint
        if let Some(ref prov) = self.source_provenance {
            hasher.update(b"provenance:");
            hasher.update(prov.fingerprint().as_bytes());
        }

        let result = hasher.finalize();
        Fingerprint(hex::encode(result))
    }

    /// Generate a human-readable audit report
    ///
    /// This includes complete lineage information plus source provenance
    /// for regulatory compliance and reproducibility.
    pub fn audit_report(&self) -> String {
        let mut report = String::new();

        report.push_str("=== Table Lineage Audit Report ===\n\n");
        report.push_str(&format!("Table Name: {}\n", self.name));
        report.push_str(&format!("Created At: {}\n", self.created_at));
        report.push_str(&format!("Adjustment Order: {:?}\n", self.adjustment_order));

        if let Some(ref base) = self.base {
            report.push_str("\nBase Table:\n");
            report.push_str(&format!("  ID: {}\n", base.id));
            report.push_str(&format!("  Name: {}\n", base.name));
            if let Some(ref ver) = base.version {
                report.push_str(&format!("  Version: {}\n", ver));
            }
        }

        if !self.multiplicative_adjustments.is_empty() {
            report.push_str(&format!(
                "\nMultiplicative Adjustments ({}):\n",
                self.multiplicative_adjustments.len()
            ));
            for (i, adj) in self.multiplicative_adjustments.iter().enumerate() {
                report.push_str(&format!("  {}. {} ({})\n", i + 1, adj.name, adj.id));
            }
        }

        if !self.additive_adjustments.is_empty() {
            report.push_str(&format!(
                "\nAdditive Adjustments ({}):\n",
                self.additive_adjustments.len()
            ));
            for (i, adj) in self.additive_adjustments.iter().enumerate() {
                report.push_str(&format!("  {}. {} ({})\n", i + 1, adj.name, adj.id));
            }
        }

        if let Some(ref notes) = self.notes {
            report.push_str(&format!("\nNotes:\n{}\n", notes));
        }

        // Include source provenance
        if let Some(ref prov) = self.source_provenance {
            report.push_str(&format!("\n{}", prov.audit_report()));
        }

        report.push_str(&format!("\nLineage Fingerprint: {}\n", self.fingerprint()));

        report
    }
}

/// Builder for constructing table lineage
#[derive(Debug, Default)]
pub struct TableLineageBuilder {
    name: String,
    base: Option<ComponentReference>,
    multiplicative_adjustments: Vec<ComponentReference>,
    additive_adjustments: Vec<ComponentReference>,
    adjustment_order: AdjustmentOrder,
    notes: Option<String>,
    source_provenance: Option<SourceProvenance>,
}

impl TableLineageBuilder {
    /// Create a new builder with the given table name
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Default::default()
        }
    }

    /// Set the base table reference
    pub fn base(mut self, base: ComponentReference) -> Self {
        self.base = Some(base);
        self
    }

    /// Add a multiplicative adjustment
    pub fn add_multiplicative(mut self, adjustment: ComponentReference) -> Self {
        self.multiplicative_adjustments.push(adjustment);
        self
    }

    /// Add an additive adjustment
    pub fn add_additive(mut self, adjustment: ComponentReference) -> Self {
        self.additive_adjustments.push(adjustment);
        self
    }

    /// Set the adjustment order
    pub fn adjustment_order(mut self, order: AdjustmentOrder) -> Self {
        self.adjustment_order = order;
        self
    }

    /// Add notes
    pub fn notes(mut self, notes: impl Into<String>) -> Self {
        self.notes = Some(notes.into());
        self
    }

    /// Set source provenance
    pub fn source_provenance(mut self, provenance: SourceProvenance) -> Self {
        self.source_provenance = Some(provenance);
        self
    }

    /// Build the table lineage
    pub fn build(self) -> TableLineage {
        TableLineage {
            name: self.name,
            created_at: chrono::Utc::now(),
            base: self.base,
            multiplicative_adjustments: self.multiplicative_adjustments,
            additive_adjustments: self.additive_adjustments,
            adjustment_order: self.adjustment_order,
            notes: self.notes,
            source_provenance: self.source_provenance,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fingerprint_consistency() {
        let fp1 = Fingerprint::from_string("test data");
        let fp2 = Fingerprint::from_string("test data");
        assert_eq!(fp1, fp2);
    }

    #[test]
    fn test_sha256_known_answer_vectors() {
        assert_eq!(
            Fingerprint::from_string("").as_str(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            Fingerprint::from_string("test data").as_str(),
            "916f0027a575074ce72a331777c3478d6513f786a591bd892da1a577bf2335f9"
        );
        assert_eq!(
            crate::common::sha256_hex(b"test data"),
            "916f0027a575074ce72a331777c3478d6513f786a591bd892da1a577bf2335f9"
        );
        let comp = ComponentReference::new("CSO_2017", "2017 CSO Male", Some("2017".to_string()))
            .with_metadata("source", "SOA");
        assert_eq!(
            comp.fingerprint().as_str(),
            "2473528cdc8a6b511c1afc558c75b95397e5a076bcb53328e06faf39a6d617bd"
        );
    }

    #[test]
    fn test_fingerprint_different_input() {
        let fp1 = Fingerprint::from_string("test data 1");
        let fp2 = Fingerprint::from_string("test data 2");
        assert_ne!(fp1, fp2);
    }

    #[test]
    fn test_component_reference() {
        let comp = ComponentReference::new("CSO_2017", "2017 CSO Male", Some("2017".to_string()))
            .with_metadata("source", "SOA");

        assert_eq!(comp.id, "CSO_2017");
        assert_eq!(comp.metadata.get("source"), Some(&"SOA".to_string()));
    }

    #[test]
    fn test_lineage_builder() {
        let base = ComponentReference::new("CSO_2017", "Base Table", None);
        let adj = ComponentReference::new(
            "EXP_2023",
            "Experience Adjustment",
            Some("2023Q4".to_string()),
        );

        let lineage = TableLineageBuilder::new("Statutory_2023Q4")
            .base(base)
            .add_multiplicative(adj)
            .adjustment_order(AdjustmentOrder::MultiplicativeFirst)
            .build();

        assert_eq!(lineage.name, "Statutory_2023Q4");
        assert!(lineage.base.is_some());
        assert_eq!(lineage.multiplicative_adjustments.len(), 1);

        // Fingerprint should be consistent
        let fp1 = lineage.fingerprint();
        let fp2 = lineage.fingerprint();
        assert_eq!(fp1, fp2);
    }

    #[test]
    fn test_lineage_with_source_provenance() {
        use crate::git::SourceProvenance;

        let base = ComponentReference::new("CSO_2017", "Base Table", None);

        // Create provenance from generated data
        let provenance = SourceProvenance::from_generated("test", b"test data");

        let lineage = TableLineageBuilder::new("Test_Table")
            .base(base)
            .source_provenance(provenance)
            .build();

        assert!(lineage.source_provenance.is_some());

        // Fingerprint should include provenance
        let fp_with_prov = lineage.fingerprint();

        // Lineage without provenance should have different fingerprint
        let lineage_no_prov = TableLineageBuilder::new("Test_Table")
            .base(ComponentReference::new("CSO_2017", "Base Table", None))
            .build();

        let fp_no_prov = lineage_no_prov.fingerprint();

        assert_ne!(fp_with_prov, fp_no_prov);
    }

    #[test]
    fn test_audit_report() {
        let base = ComponentReference::new("CSO_2017", "2017 CSO", Some("1.0".to_string()));
        let adj = ComponentReference::new("EXP", "Experience", Some("2024Q1".to_string()));

        let provenance = crate::git::SourceProvenance::from_embedded("test-table", b"sample");

        let lineage = TableLineageBuilder::new("Test_Table")
            .base(base)
            .add_multiplicative(adj)
            .notes("Test table for validation")
            .source_provenance(provenance)
            .build();

        let report = lineage.audit_report();

        assert!(report.contains("Table Name: Test_Table"));
        assert!(report.contains("Base Table:"));
        assert!(report.contains("2017 CSO"));
        assert!(report.contains("Multiplicative Adjustments"));
        assert!(report.contains("Experience"));
        assert!(report.contains("Notes:"));
        assert!(report.contains("Source Type: Embedded"));
        assert!(report.contains("Lineage Fingerprint:"));
    }
}
