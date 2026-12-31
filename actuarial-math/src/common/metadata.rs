//! Metadata structures for actuarial tables

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Metadata for an actuarial table
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableMetadata {
    /// Table name or identifier
    pub name: String,
    /// Table description
    pub description: Option<String>,
    /// Source of the table (e.g., "SOA", "Company Experience")
    pub source: Option<String>,
    /// Version or effective date
    pub version: Option<String>,
    /// When this metadata was created
    pub created_at: DateTime<Utc>,
    /// Additional key-value metadata
    pub attributes: HashMap<String, String>,
}

impl TableMetadata {
    /// Create new metadata with just a name
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            source: None,
            version: None,
            created_at: Utc::now(),
            attributes: HashMap::new(),
        }
    }

    /// Set the description
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Set the source
    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Set the version
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Add an attribute
    pub fn with_attribute(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }
}

impl Default for TableMetadata {
    fn default() -> Self {
        Self::new("unnamed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metadata_builder() {
        let meta = TableMetadata::new("CSO_2017_Male")
            .with_description("2017 CSO Male Non-Smoker")
            .with_source("SOA")
            .with_version("2017")
            .with_attribute("select_period", "25");

        assert_eq!(meta.name, "CSO_2017_Male");
        assert_eq!(
            meta.description,
            Some("2017 CSO Male Non-Smoker".to_string())
        );
        assert_eq!(
            meta.attributes.get("select_period"),
            Some(&"25".to_string())
        );
    }
}
