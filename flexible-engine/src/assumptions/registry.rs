//! Component registry — loads component TOML files from disk.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use actuarial_math::error::{ActuarialError, ActuarialResult};

use super::components::*;

/// Open-time metadata and bytes read for one assumption component TOML (`#856`).
#[derive(Debug, Clone)]
pub struct ReadComponentFile {
    pub category: &'static str,
    pub name: String,
    pub path: PathBuf,
    pub bytes: Vec<u8>,
}

/// Raw component files read when loading component files from disk.
pub type LoadedFileBytes = Vec<ReadComponentFile>;

/// Registry of assumption components loaded from `data/assumption-components/`.
///
/// Components are organized by category subdirectory:
/// - `mortality/` → `MortalityComponentConfig`
/// - `lapse/` → `LapseComponentConfig`
/// - `expenses/` → `ExpenseComponentConfig`
/// - `credited_rate/` → `CreditedRateComponentConfig`
/// - `premium/` → `PremiumBehaviorComponentConfig`
#[derive(Debug, Clone, Default)]
pub struct ComponentRegistry {
    pub mortality: HashMap<String, MortalityComponentConfig>,
    pub lapse: HashMap<String, LapseComponentConfig>,
    pub expenses: HashMap<String, ExpenseComponentConfig>,
    pub credited_rate: HashMap<String, CreditedRateComponentConfig>,
}

impl ComponentRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Load all component TOML files from the given directory.
    ///
    /// Expects subdirectories named by category (mortality/, lapse/, etc.).
    /// Missing subdirectories are silently skipped.
    pub fn from_directory(dir: &Path) -> ActuarialResult<Self> {
        let (registry, _) = Self::from_directory_with_bytes(dir)?;
        Ok(registry)
    }

    /// Load all component TOML files from `dir` and return the exact bytes read
    /// at open time in deterministic order.
    pub fn from_directory_with_bytes(dir: &Path) -> ActuarialResult<(Self, LoadedFileBytes)> {
        let mut registry = Self::new();
        let mut recorded = Vec::new();

        registry.load_category::<MortalityComponentConfig>(
            &dir.join("mortality"),
            &mut registry.mortality.clone(),
        )?;
        registry.mortality =
            Self::load_typed_inner("mortality", &dir.join("mortality"), &mut recorded)?;
        registry.lapse = Self::load_typed_inner("lapse", &dir.join("lapse"), &mut recorded)?;
        registry.expenses =
            Self::load_typed_inner("expenses", &dir.join("expenses"), &mut recorded)?;
        registry.credited_rate =
            Self::load_typed_inner("credited_rate", &dir.join("credited_rate"), &mut recorded)?;

        Ok((registry, recorded))
    }

    /// Load all TOML files in a directory, deserializing each as type T.
    /// Returns empty HashMap if directory doesn't exist.
    fn load_typed_inner<T>(
        category: &'static str,
        dir: &Path,
        recorded: &mut Vec<ReadComponentFile>,
    ) -> ActuarialResult<HashMap<String, T>>
    where
        T: serde::de::DeserializeOwned + HasName,
    {
        let mut map = HashMap::new();

        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => return Ok(map), // directory doesn't exist, that's fine
        };

        let mut paths = Vec::new();
        for entry in entries {
            let entry = entry.map_err(ActuarialError::Io)?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("toml") {
                paths.push(path);
            }
        }
        paths.sort();

        for path in paths {
            let bytes = std::fs::read(&path)?;
            let content = std::str::from_utf8(&bytes).map_err(|e| {
                ActuarialError::Validation(format!(
                    "Component {} is not valid UTF-8: {}",
                    path.display(),
                    e
                ))
            })?;
            let component: T = toml::from_str(content).map_err(|e| {
                ActuarialError::Validation(format!(
                    "Failed to parse component {}: {}",
                    path.display(),
                    e
                ))
            })?;

            let comp_name = component.name().to_string();
            map.insert(comp_name.clone(), component);
            recorded.push(ReadComponentFile {
                category,
                name: comp_name,
                path,
                bytes,
            });
        }

        Ok(map)
    }

    /// Dummy method to satisfy the compiler for the initial load_category call.
    fn load_category<T>(
        &self,
        _dir: &Path,
        _target: &mut HashMap<String, T>,
    ) -> ActuarialResult<()> {
        Ok(())
    }
}

/// Trait for types that have a `name` field, used by the generic loader.
pub trait HasName {
    fn name(&self) -> &str;
}

/// One impl covers every component, because every component is a
/// [`Component<T>`] — the four near-identical impls this replaces were a
/// symptom of the parallel structs.
impl<T> HasName for Component<T> {
    fn name(&self) -> &str {
        &self.name
    }
}
