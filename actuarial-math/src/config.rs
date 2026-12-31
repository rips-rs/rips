//! RIPS Data Configuration
//!
//! Provides flexible configuration for actuarial data file locations.
//! Users define their own directory structure with arbitrary names and paths.
//!
//! # Configuration File
//!
//! Configuration is read from `.rips-local.toml` in the project root:
//!
//! ```toml
//! [data]
//! # Root data directory (optional - paths can be absolute)
//! data_dir = "/path/to/data"
//!
//! # User-defined paths - any names, any structure
//! [data.paths]
//! soa_tables = "mortality/soa"           # relative to data_dir
//! company_mort = "/other/drive/tables"   # absolute path (ignores data_dir)
//! lapse = "assumptions/persistency"
//! coi_rates = "ul_product/coi"
//!
//! # Git repositories for versioned data (Phase 2: Git Source Provenance)
//! [data.git_repos]
//! assumptions_2024q1 = { path = "/repos/assumptions.git", commit = "abc123..." }
//! mortality_tables = { path = "/repos/mortality.git", commit = "def456..." }
//! ```
//!
//! # Git Path Resolution
//!
//! Paths can reference git repositories using the `git://` prefix:
//!
//! ```toml
//! [data.paths]
//! soa_tables = "git://mortality_tables/SOA"
//! assumptions = "git://assumptions_2024q1/tables"
//! ```
//!
//! # Flexibility
//!
//! - **No enforced structure**: Organize data however you prefer
//! - **Arbitrary names**: Use names that match your internal conventions
//! - **Mixed paths**: Combine relative paths (under data_dir) with absolute paths
//! - **Any depth**: Flat or deeply nested structures both work
//! - **Git integration**: Reference versioned data from git repositories
//!
//! # Example Usage
//!
//! ```rust,ignore
//! use actuarial_math::config::load_data_paths;
//!
//! // Load configuration
//! let paths = load_data_paths();
//!
//! // Get a specific path by name
//! if let Some(soa_dir) = paths.get("soa_tables") {
//!     println!("SOA tables: {}", soa_dir.display());
//! }
//!
//! // Iterate over all configured paths
//! for (name, path) in paths.iter() {
//!     println!("{}: {}", name, path.display());
//! }
//!
//! // Validate all paths (including git repositories)
//! let report = paths.validate();
//! println!("{}", report);
//! ```

use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::git::{GitError, GitRepoConfig, GitRepoConfigs, GitSourceManager, SourceProvenance};

/// Raw git repository configuration from TOML
#[derive(Debug, Clone, Deserialize)]
pub struct GitRepoConfigRaw {
    /// Local filesystem path to the git repository
    pub path: String,
    /// Full 40-character commit SHA
    pub commit: String,
}

/// Raw configuration as read from .rips-local.toml
#[derive(Debug, Clone, Deserialize, Default)]
pub struct RipsConfig {
    /// Data paths configuration
    #[serde(default)]
    pub data: DataConfigRaw,
}

/// Raw data configuration from TOML file
#[derive(Debug, Clone, Deserialize, Default)]
pub struct DataConfigRaw {
    /// Root data directory (optional)
    /// Relative paths in `paths` are resolved against this directory
    pub data_dir: Option<String>,

    /// User-defined paths
    /// Keys are arbitrary names, values are paths (relative to data_dir or absolute)
    #[serde(default)]
    pub paths: HashMap<String, String>,

    /// Git repository configurations (Phase 2: Git Source Provenance)
    /// Keys are repository names, values contain path and commit SHA
    #[serde(default)]
    pub git_repos: HashMap<String, GitRepoConfigRaw>,

    // Legacy field for backward compatibility
    /// Legacy: SOA tables directory (use paths.soa_tables instead)
    #[serde(default)]
    pub soa_tables_dir: Option<String>,
}

/// Resolved data paths with all directories computed
#[derive(Debug, Clone)]
pub struct DataPaths {
    /// Root data directory (if configured)
    root: Option<PathBuf>,

    /// All resolved paths: name -> absolute path
    paths: HashMap<String, PathBuf>,

    /// Git source manager for git:// path resolution (optional)
    git_manager: Option<Arc<GitSourceManager>>,
}

impl DataPaths {
    /// Create DataPaths from raw configuration
    pub fn from_config(config: &DataConfigRaw) -> Result<Self, GitError> {
        let root = config.data_dir.as_ref().map(PathBuf::from);

        // Initialize git manager if git repositories are configured
        let git_manager = if !config.git_repos.is_empty() {
            let mut git_configs = GitRepoConfigs::new();

            for (name, raw_config) in &config.git_repos {
                let repo_config = GitRepoConfig::new(
                    name.clone(),
                    PathBuf::from(&raw_config.path),
                    raw_config.commit.clone(),
                )?;
                git_configs.add(repo_config);
            }

            let manager = GitSourceManager::from_config(git_configs)?;
            Some(Arc::new(manager))
        } else {
            None
        };

        let mut paths = HashMap::new();

        // Process user-defined paths
        for (name, path_str) in &config.paths {
            // Preserve `git://` URIs verbatim: `PathBuf::is_relative()` is true
            // for URI strings and joining onto `root` would corrupt the scheme.
            if path_str.starts_with("git://") {
                paths.insert(name.clone(), PathBuf::from(path_str));
                continue;
            }

            let path = PathBuf::from(path_str);

            // If path is relative and we have a root, join them
            let resolved = if path.is_relative() {
                if let Some(ref root_dir) = root {
                    root_dir.join(&path)
                } else {
                    path
                }
            } else {
                path
            };

            paths.insert(name.clone(), resolved);
        }

        // Handle legacy soa_tables_dir for backward compatibility
        if let Some(ref soa_dir) = config.soa_tables_dir {
            // Only add if not already defined in paths
            if !paths.contains_key("soa_tables") && !paths.contains_key("mortality/soa") {
                paths.insert("soa_tables".to_string(), PathBuf::from(soa_dir));
            }
        }

        // If no paths defined but we have a root, add it as default
        if paths.is_empty()
            && let Some(ref root_dir) = root
        {
            paths.insert("data".to_string(), root_dir.clone());
        }

        Ok(Self {
            root,
            paths,
            git_manager,
        })
    }

    /// Get the root data directory (if configured)
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Get a path by name, resolving git:// paths if necessary
    ///
    /// # Git Path Resolution
    ///
    /// If the configured path starts with `git://`, it will be resolved through
    /// the GitSourceManager. The git repository must be checked out first using
    /// `ensure_git_checkouts()`.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// // Configuration: soa_tables = "git://mortality_tables/SOA"
    /// let path = paths.get("soa_tables")?;
    /// // Returns: ~/.rips/git-cache/mortality_tables/SOA
    /// ```
    pub fn get(&self, name: &str) -> Option<PathBuf> {
        let path = self.paths.get(name)?;

        // Check if this is a git:// path
        if let Some(git_path_str) = path.to_str()
            && git_path_str.starts_with("git://")
        {
            // Resolve through git manager
            if let Some(ref manager) = self.git_manager {
                return manager.resolve_path(git_path_str).ok();
            }
        }

        // Return filesystem path as-is
        Some(path.clone())
    }

    /// Check if a path is a git:// path
    pub fn is_git_path(&self, name: &str) -> bool {
        if let Some(path) = self.paths.get(name)
            && let Some(path_str) = path.to_str()
        {
            return path_str.starts_with("git://");
        }
        false
    }

    /// Ensure all configured git repositories are checked out
    ///
    /// This should be called before accessing any git:// paths to ensure
    /// the repositories are available in the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if any git checkout fails.
    pub fn ensure_git_checkouts(&self) -> Result<(), GitError> {
        if let Some(ref manager) = self.git_manager {
            manager.ensure_all_checkouts()?;
        }
        Ok(())
    }

    /// Get a reference to the git source manager (if configured)
    pub fn git_manager(&self) -> Option<&GitSourceManager> {
        self.git_manager.as_ref().map(|arc| arc.as_ref())
    }

    /// Get source provenance for a configured path.
    ///
    /// This extracts complete provenance metadata including git commit information
    /// (for git:// paths) or file hash (for filesystem paths).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The path name is not found in configuration
    /// - For git:// paths: git repository is not configured or checkout failed
    /// - The file does not exist
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let paths = load_data_paths()?;
    /// paths.ensure_git_checkouts()?;
    ///
    /// // Get provenance for a path (works for both git:// and filesystem paths)
    /// let provenance = paths.get_provenance("soa_tables")?;
    /// println!("File hash: {}", provenance.file_hash);
    /// if let Some(git) = provenance.git {
    ///     println!("From commit: {}", git.commit);
    /// }
    /// ```
    pub fn get_provenance(&self, name: &str) -> Result<SourceProvenance, GitError> {
        let path = self.paths.get(name).ok_or_else(|| GitError::CacheError {
            path: PathBuf::new(),
            message: format!("Path '{}' not found in configuration", name),
        })?;

        // Check if this is a git:// path
        if let Some(path_str) = path.to_str()
            && path_str.starts_with("git://")
        {
            // Get provenance from git manager
            if let Some(ref manager) = self.git_manager {
                return manager.get_provenance(path_str);
            } else {
                return Err(GitError::CacheError {
                    path: PathBuf::new(),
                    message: "Git paths configured but no git manager available".to_string(),
                });
            }
        }

        // Filesystem path - compute file hash only
        let resolved_path = self.get(name).ok_or_else(|| GitError::CacheError {
            path: PathBuf::new(),
            message: format!("Could not resolve path for '{}'", name),
        })?;

        SourceProvenance::from_file(&resolved_path)
    }

    /// Check if a path exists by name
    pub fn contains(&self, name: &str) -> bool {
        self.paths.contains_key(name)
    }

    /// Get all path names
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.paths.keys().map(|s| s.as_str())
    }

    /// Iterate over all paths (returns raw configured paths, not resolved)
    ///
    /// Note: For git:// paths, this returns the git:// path string, not the
    /// resolved filesystem path. Use `get()` to resolve paths.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Path)> {
        self.paths.iter().map(|(k, v)| (k.as_str(), v.as_path()))
    }

    /// Get the number of configured paths
    pub fn len(&self) -> usize {
        self.paths.len()
    }

    /// Check if no paths are configured
    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Get all paths as a HashMap (raw configured paths, not resolved)
    pub fn all_paths(&self) -> &HashMap<String, PathBuf> {
        &self.paths
    }

    /// Validate all configured paths and return a report
    ///
    /// This checks:
    /// - Filesystem paths exist and are accessible
    /// - Git repositories are configured and can be checked out
    /// - Git paths can be resolved
    pub fn validate(&self) -> ValidationReport {
        let mut report = ValidationReport::new();

        // Validate git repositories if configured
        if let Some(ref manager) = self.git_manager {
            for config in manager.configs().all() {
                report.check_git_repo(config);
            }
        }

        // Validate paths
        for (name, path) in &self.paths {
            // Check if this is a git path
            if let Some(path_str) = path.to_str()
                && path_str.starts_with("git://")
            {
                report.check_git_path(name, path_str, self.git_manager.as_ref());
                continue;
            }

            // Regular filesystem path
            report.check_path(name, path);
        }

        report
    }
}

/// Result of validating data paths
#[derive(Debug, Clone, Default)]
pub struct ValidationReport {
    /// Paths that exist and are accessible
    pub valid: Vec<PathStatus>,
    /// Paths that don't exist
    pub missing: Vec<PathStatus>,
    /// Paths that exist but have issues (permissions, not a directory, etc.)
    pub errors: Vec<PathStatus>,
    /// Git repository status
    pub git_repos: Vec<GitRepoStatus>,
}

/// Status of a single path
#[derive(Debug, Clone)]
pub struct PathStatus {
    /// Name/category of this path
    pub name: String,
    /// The path being checked
    pub path: PathBuf,
    /// Number of files found (if directory exists)
    pub file_count: Option<usize>,
    /// Total size in bytes (if directory exists)
    pub total_bytes: Option<u64>,
    /// Error message if any
    pub error: Option<String>,
    /// Whether this is a git:// path
    pub is_git_path: bool,
}

/// Status of a git repository
#[derive(Debug, Clone)]
pub struct GitRepoStatus {
    /// Repository name
    pub name: String,
    /// Repository path
    pub path: PathBuf,
    /// Commit SHA
    pub commit_sha: String,
    /// Whether the repository is accessible
    pub accessible: bool,
    /// Whether the cache exists
    pub cache_exists: bool,
    /// Error message if any
    pub error: Option<String>,
}

impl ValidationReport {
    fn new() -> Self {
        Self::default()
    }

    fn check_git_repo(&mut self, config: &GitRepoConfig) {
        let mut status = GitRepoStatus {
            name: config.name.clone(),
            path: config.path.clone(),
            commit_sha: config.commit_sha.clone(),
            accessible: false,
            cache_exists: false,
            error: None,
        };

        // Check if repository path exists
        if !config.path.exists() {
            status.error = Some("Repository path does not exist".to_string());
            self.git_repos.push(status);
            return;
        }

        // Try to open the repository
        match git2::Repository::open(&config.path) {
            Ok(repo) => {
                status.accessible = true;

                // Check if commit exists
                if let Ok(oid) = git2::Oid::from_str(&config.commit_sha) {
                    if repo.find_commit(oid).is_err() {
                        status.error = Some(format!("Commit {} not found", config.commit_sha));
                    }
                } else {
                    status.error = Some("Invalid commit SHA format".to_string());
                }
            }
            Err(e) => {
                status.error = Some(format!("Cannot open repository: {}", e));
            }
        }

        self.git_repos.push(status);
    }

    fn check_git_path(
        &mut self,
        name: &str,
        git_path: &str,
        manager: Option<&Arc<GitSourceManager>>,
    ) {
        let mut status = PathStatus {
            name: name.to_string(),
            path: PathBuf::from(git_path),
            file_count: None,
            total_bytes: None,
            error: None,
            is_git_path: true,
        };

        // Try to resolve the git path
        if let Some(manager) = manager {
            match manager.resolve_path(git_path) {
                Ok(resolved_path) => {
                    status.path = resolved_path.clone();

                    // Now check the resolved path
                    if !resolved_path.exists() {
                        status.error = Some(
                            "Git path resolves but does not exist (checkout may be needed)"
                                .to_string(),
                        );
                        self.missing.push(status);
                    } else {
                        // Check if it's a directory and count files
                        if let Ok(entries) = fs::read_dir(&resolved_path) {
                            let mut file_count = 0;
                            let mut total_bytes = 0u64;

                            for entry in entries.flatten() {
                                if let Ok(metadata) = entry.metadata()
                                    && metadata.is_file()
                                {
                                    file_count += 1;
                                    total_bytes += metadata.len();
                                }
                            }

                            status.file_count = Some(file_count);
                            status.total_bytes = Some(total_bytes);
                            self.valid.push(status);
                        } else {
                            // Not a directory or can't read - could be a file
                            if resolved_path.is_file() {
                                if let Ok(metadata) = fs::metadata(&resolved_path) {
                                    status.file_count = Some(1);
                                    status.total_bytes = Some(metadata.len());
                                    self.valid.push(status);
                                } else {
                                    status.error = Some("Cannot read file metadata".to_string());
                                    self.errors.push(status);
                                }
                            } else {
                                status.error = Some(
                                    "Path exists but is neither file nor directory".to_string(),
                                );
                                self.errors.push(status);
                            }
                        }
                    }
                }
                Err(e) => {
                    status.error = Some(format!("Cannot resolve git path: {}", e));
                    self.errors.push(status);
                }
            }
        } else {
            status.error = Some("Git paths configured but no git manager available".to_string());
            self.errors.push(status);
        }
    }

    fn check_path(&mut self, name: &str, path: &Path) {
        let mut status = PathStatus {
            name: name.to_string(),
            path: path.to_path_buf(),
            file_count: None,
            total_bytes: None,
            error: None,
            is_git_path: false,
        };

        if !path.exists() {
            self.missing.push(status);
            return;
        }

        if !path.is_dir() {
            status.error = Some("Not a directory".to_string());
            self.errors.push(status);
            return;
        }

        // Try to read directory contents
        match fs::read_dir(path) {
            Ok(entries) => {
                let mut file_count = 0;
                let mut total_bytes = 0u64;

                for entry in entries.flatten() {
                    if let Ok(metadata) = entry.metadata()
                        && metadata.is_file()
                    {
                        file_count += 1;
                        total_bytes += metadata.len();
                    }
                }

                status.file_count = Some(file_count);
                status.total_bytes = Some(total_bytes);
                self.valid.push(status);
            }
            Err(e) => {
                status.error = Some(format!("Cannot read directory: {}", e));
                self.errors.push(status);
            }
        }
    }

    /// Check if all paths are valid (no missing or errors)
    pub fn is_valid(&self) -> bool {
        self.missing.is_empty() && self.errors.is_empty() && self.git_repos_valid()
    }

    /// Check if all git repositories are valid
    pub fn git_repos_valid(&self) -> bool {
        self.git_repos
            .iter()
            .all(|r| r.accessible && r.error.is_none())
    }

    /// Check if at least one path has data
    pub fn has_data(&self) -> bool {
        self.valid.iter().any(|s| s.file_count.unwrap_or(0) > 0)
    }

    /// Get total number of files across all valid paths
    pub fn total_files(&self) -> usize {
        self.valid.iter().filter_map(|s| s.file_count).sum()
    }

    /// Get total size across all valid paths
    pub fn total_bytes(&self) -> u64 {
        self.valid.iter().filter_map(|s| s.total_bytes).sum()
    }

    /// Get paths that have files
    pub fn paths_with_data(&self) -> impl Iterator<Item = &PathStatus> {
        self.valid.iter().filter(|s| s.file_count.unwrap_or(0) > 0)
    }
}

impl fmt::Display for ValidationReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Git repositories
        if !self.git_repos.is_empty() {
            writeln!(f, "Git Repositories:")?;
            for repo in &self.git_repos {
                let status = if repo.accessible && repo.error.is_none() {
                    "[OK]"
                } else {
                    "[ERROR]"
                };
                write!(f, "  {} {} - {}", status, repo.name, &repo.commit_sha[..8])?;
                if let Some(ref err) = repo.error {
                    write!(f, " ({})", err)?;
                }
                writeln!(f)?;
            }
            writeln!(f)?;
        }

        // Valid paths
        if !self.valid.is_empty() {
            writeln!(f, "Valid paths:")?;
            for status in &self.valid {
                let size = status.total_bytes.map(format_bytes).unwrap_or_default();
                let count = status
                    .file_count
                    .map(|c| format!("{} files", c))
                    .unwrap_or_default();
                let git_marker = if status.is_git_path { " [git]" } else { "" };
                writeln!(
                    f,
                    "  [OK] {}{} - {} {}",
                    status.name, git_marker, count, size
                )?;
            }
        }

        if !self.missing.is_empty() {
            writeln!(f, "\nMissing paths:")?;
            for status in &self.missing {
                let git_marker = if status.is_git_path { " [git]" } else { "" };
                writeln!(
                    f,
                    "  [MISSING] {}{} - {}",
                    status.name,
                    git_marker,
                    status.path.display()
                )?;
            }
        }

        if !self.errors.is_empty() {
            writeln!(f, "\nPaths with errors:")?;
            for status in &self.errors {
                let err = status.error.as_deref().unwrap_or("Unknown error");
                let git_marker = if status.is_git_path { " [git]" } else { "" };
                writeln!(f, "  [ERROR] {}{} - {}", status.name, git_marker, err)?;
            }
        }

        Ok(())
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("({} B)", bytes)
    } else if bytes < 1024 * 1024 {
        format!("({:.1} KB)", bytes as f64 / 1024.0)
    } else {
        format!("({:.2} MB)", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Load RIPS configuration from .rips-local.toml
///
/// Searches for the config file in the following order:
/// 1. Current working directory
/// 2. Project root (walks up from cwd looking for Cargo.toml)
///
/// Returns default config if file is not found.
pub fn load_rips_config() -> RipsConfig {
    // Try current directory first
    if let Some(config) = try_load_config_from(Path::new(".rips-local.toml")) {
        return config;
    }

    // Try to find project root by walking up directories
    if let Ok(cwd) = env::current_dir() {
        let mut dir = cwd.as_path();
        while let Some(parent) = dir.parent() {
            let config_path = parent.join(".rips-local.toml");
            if let Some(config) = try_load_config_from(&config_path) {
                return config;
            }
            // Stop if we found a Cargo.toml (project root)
            if parent.join("Cargo.toml").exists() {
                break;
            }
            dir = parent;
        }
    }

    RipsConfig::default()
}

fn try_load_config_from(path: &Path) -> Option<RipsConfig> {
    let content = match fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "failed to read RIPS config file");
            return None;
        }
    };
    match toml::from_str(&content) {
        Ok(cfg) => Some(cfg),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "failed to parse RIPS config TOML");
            None
        }
    }
}

/// Load and resolve data paths from configuration
///
/// This is the primary entry point for getting configured data paths.
///
/// # Example
///
/// ```rust,ignore
/// use actuarial_math::config::load_data_paths;
///
/// let paths = load_data_paths().expect("Failed to load config");
///
/// // Ensure git repositories are checked out (if any)
/// paths.ensure_git_checkouts().expect("Git checkout failed");
///
/// // Get a specific path
/// if let Some(soa) = paths.get("soa_tables") {
///     println!("SOA tables: {}", soa.display());
/// }
///
/// // Iterate over all paths
/// for (name, path) in paths.iter() {
///     println!("{}: {}", name, path.display());
/// }
/// ```
pub fn load_data_paths() -> Result<DataPaths, GitError> {
    let config = load_rips_config();
    DataPaths::from_config(&config.data)
}

/// Get the SOA tables directory (convenience function for backward compatibility)
///
/// Looks for paths named "soa_tables", "mortality/soa", or falls back to legacy config.
pub fn get_soa_tables_dir() -> Option<PathBuf> {
    let paths = load_data_paths().ok()?;

    // Try common names
    if let Some(path) = paths.get("soa_tables") {
        return Some(path);
    }
    if let Some(path) = paths.get("mortality/soa") {
        return Some(path);
    }
    if let Some(path) = paths.get("soa") {
        return Some(path);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_empty_config() {
        let config = DataConfigRaw::default();
        let paths = DataPaths::from_config(&config).unwrap();

        assert!(paths.is_empty() || paths.root().is_none());
    }

    #[test]
    fn test_paths_only() {
        let mut config = DataConfigRaw::default();
        config
            .paths
            .insert("tables".to_string(), "/data/tables".to_string());
        config
            .paths
            .insert("rates".to_string(), "/data/rates".to_string());

        let paths = DataPaths::from_config(&config).unwrap();

        assert_eq!(paths.len(), 2);
        assert_eq!(paths.get("tables"), Some(PathBuf::from("/data/tables")));
        assert_eq!(paths.get("rates"), Some(PathBuf::from("/data/rates")));
    }

    #[test]
    fn test_relative_paths_with_root() {
        let mut config = DataConfigRaw {
            data_dir: Some("/base/data".to_string()),
            ..Default::default()
        };
        config
            .paths
            .insert("tables".to_string(), "mortality/soa".to_string());

        let paths = DataPaths::from_config(&config).unwrap();

        assert_eq!(
            paths.get("tables"),
            Some(PathBuf::from("/base/data/mortality/soa"))
        );
    }

    #[test]
    fn test_absolute_paths_ignore_root() {
        let mut config = DataConfigRaw {
            data_dir: Some("/base/data".to_string()),
            ..Default::default()
        };
        config
            .paths
            .insert("tables".to_string(), "/absolute/path".to_string());

        let paths = DataPaths::from_config(&config).unwrap();

        assert_eq!(paths.get("tables"), Some(PathBuf::from("/absolute/path")));
    }

    #[test]
    fn test_legacy_soa_tables_dir() {
        let config = DataConfigRaw {
            soa_tables_dir: Some("/legacy/soa".to_string()),
            ..Default::default()
        };

        let paths = DataPaths::from_config(&config).unwrap();

        assert_eq!(paths.get("soa_tables"), Some(PathBuf::from("/legacy/soa")));
    }

    #[test]
    fn test_paths_override_legacy() {
        let mut config = DataConfigRaw {
            soa_tables_dir: Some("/legacy/soa".to_string()),
            ..Default::default()
        };
        config
            .paths
            .insert("soa_tables".to_string(), "/new/soa".to_string());

        let paths = DataPaths::from_config(&config).unwrap();

        // Explicit path should win over legacy
        assert_eq!(paths.get("soa_tables"), Some(PathBuf::from("/new/soa")));
    }

    #[test]
    fn test_iter() {
        let mut config = DataConfigRaw::default();
        config.paths.insert("a".to_string(), "/path/a".to_string());
        config.paths.insert("b".to_string(), "/path/b".to_string());

        let paths = DataPaths::from_config(&config).unwrap();
        let names: Vec<&str> = paths.names().collect();

        assert!(names.contains(&"a"));
        assert!(names.contains(&"b"));
    }

    #[test]
    fn test_git_repos_parsing() {
        let toml_content = r#"
[data]
data_dir = "/base/data"

[data.paths]
mortality = "git://mortality-tables/SOA"

[data.git_repos]
mortality-tables = { path = "/repos/mortality.git", commit = "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0" }
"#;

        let config: RipsConfig = toml::from_str(toml_content).unwrap();

        assert_eq!(config.data.git_repos.len(), 1);
        assert!(config.data.git_repos.contains_key("mortality-tables"));

        let repo = &config.data.git_repos["mortality-tables"];
        assert_eq!(repo.path, "/repos/mortality.git");
        assert_eq!(repo.commit, "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0");
    }

    #[test]
    fn test_git_repos_initialization() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create a test git repository
        let repo = git2::Repository::init(&repo_dir).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test User").unwrap();
        config.set_str("user.email", "test@example.com").unwrap();

        let test_file = repo_dir.join("data.txt");
        fs::write(&test_file, "test").unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new("data.txt")).unwrap();
        index.write().unwrap();

        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = repo.signature().unwrap();
        let commit_oid = repo
            .commit(Some("HEAD"), &sig, &sig, "Initial", &tree, &[])
            .unwrap();

        let commit_sha = commit_oid.to_string();

        // Create config with git repo
        let mut data_config = DataConfigRaw::default();
        data_config.git_repos.insert(
            "test-repo".to_string(),
            GitRepoConfigRaw {
                path: repo_dir.to_str().unwrap().to_string(),
                commit: commit_sha,
            },
        );

        let paths = DataPaths::from_config(&data_config).unwrap();

        assert!(paths.git_manager.is_some());
    }

    #[test]
    fn test_git_path_detection() {
        let mut config = DataConfigRaw::default();
        config
            .paths
            .insert("regular".to_string(), "/path/to/data".to_string());
        config
            .paths
            .insert("git_path".to_string(), "git://repo/path".to_string());

        let paths = DataPaths::from_config(&config).unwrap();

        assert!(!paths.is_git_path("regular"));
        assert!(paths.is_git_path("git_path"));
        assert!(!paths.is_git_path("nonexistent"));
    }

    #[test]
    fn test_mixed_git_and_filesystem_paths() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create git repo
        let repo = git2::Repository::init(&repo_dir).unwrap();
        let mut git_config = repo.config().unwrap();
        git_config.set_str("user.name", "Test User").unwrap();
        git_config
            .set_str("user.email", "test@example.com")
            .unwrap();

        let test_file = repo_dir.join("mortality.csv");
        fs::write(&test_file, "age,qx\n30,0.001").unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new("mortality.csv")).unwrap();
        index.write().unwrap();

        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = repo.signature().unwrap();
        let commit_oid = repo
            .commit(Some("HEAD"), &sig, &sig, "Add mortality table", &tree, &[])
            .unwrap();

        let commit_sha = commit_oid.to_string();

        // Create filesystem directory
        let fs_dir = temp_dir.path().join("filesystem");
        fs::create_dir(&fs_dir).unwrap();
        fs::write(fs_dir.join("rates.csv"), "rate,value\n0.05,1.0").unwrap();

        // Create config with both git and filesystem paths
        let mut data_config = DataConfigRaw::default();
        data_config.git_repos.insert(
            "mortality-repo".to_string(),
            GitRepoConfigRaw {
                path: repo_dir.to_str().unwrap().to_string(),
                commit: commit_sha,
            },
        );
        data_config.paths.insert(
            "mortality".to_string(),
            "git://mortality-repo/mortality.csv".to_string(),
        );
        data_config
            .paths
            .insert("rates".to_string(), fs_dir.to_str().unwrap().to_string());

        let paths = DataPaths::from_config(&data_config).unwrap();

        // Ensure git checkouts
        paths.ensure_git_checkouts().unwrap();

        // Both paths should be resolvable
        assert!(paths.get("mortality").is_some());
        assert!(paths.get("rates").is_some());

        // Verify git path was resolved
        let mortality_path = paths.get("mortality").unwrap();
        assert!(mortality_path.exists());
        assert!(mortality_path.to_str().unwrap().contains("git-cache"));

        // Verify filesystem path is unchanged
        let rates_path = paths.get("rates").unwrap();
        assert_eq!(rates_path, fs_dir);
    }

    #[test]
    fn test_backward_compatibility_no_git_repos() {
        // Ensure old configs without git_repos still work
        let mut config = DataConfigRaw {
            data_dir: Some("/data".to_string()),
            ..Default::default()
        };
        config
            .paths
            .insert("soa".to_string(), "mortality/soa".to_string());

        let paths = DataPaths::from_config(&config).unwrap();

        assert!(paths.git_manager.is_none());
        assert_eq!(paths.get("soa"), Some(PathBuf::from("/data/mortality/soa")));
    }

    #[test]
    fn test_validation_with_git_repos() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create git repo
        let repo = git2::Repository::init(&repo_dir).unwrap();
        let mut git_config = repo.config().unwrap();
        git_config.set_str("user.name", "Test User").unwrap();
        git_config
            .set_str("user.email", "test@example.com")
            .unwrap();

        let test_file = repo_dir.join("data.txt");
        fs::write(&test_file, "test").unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new("data.txt")).unwrap();
        index.write().unwrap();

        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = repo.signature().unwrap();
        let commit_oid = repo
            .commit(Some("HEAD"), &sig, &sig, "Initial", &tree, &[])
            .unwrap();

        let commit_sha = commit_oid.to_string();

        // Create config
        let mut data_config = DataConfigRaw::default();
        data_config.git_repos.insert(
            "test-repo".to_string(),
            GitRepoConfigRaw {
                path: repo_dir.to_str().unwrap().to_string(),
                commit: commit_sha,
            },
        );

        let paths = DataPaths::from_config(&data_config).unwrap();
        let report = paths.validate();

        // Should have one git repo in the report
        assert_eq!(report.git_repos.len(), 1);
        assert_eq!(report.git_repos[0].name, "test-repo");
        assert!(report.git_repos[0].accessible);
    }

    #[test]
    fn git_uri_paths_are_not_prefixed_with_root() {
        let mut raw = DataConfigRaw {
            data_dir: Some("/srv/rips-data".to_string()),
            ..Default::default()
        };
        raw.paths.insert(
            "soa".to_string(),
            "git://mortality_tables/SOA/2017_cso".to_string(),
        );
        raw.paths
            .insert("local".to_string(), "tables/lapse.csv".to_string());

        let dp = DataPaths::from_config(&raw).unwrap();
        assert!(dp.is_git_path("soa"));
        assert_eq!(
            dp.get("soa").unwrap(),
            PathBuf::from("git://mortality_tables/SOA/2017_cso")
        );
        assert_eq!(
            dp.get("local").unwrap(),
            PathBuf::from("/srv/rips-data/tables/lapse.csv")
        );
    }
}
