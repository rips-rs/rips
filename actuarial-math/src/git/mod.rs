//! Git source provenance tracking for reproducible data loading.
//!
//! This module provides infrastructure for loading actuarial data from git repositories
//! at specific commit SHAs, ensuring reproducibility and audit trails.
//!
//! # Overview
//!
//! The git module enables:
//! - **Immutable Data References**: Only full 40-character commit SHAs are accepted
//! - **Reproducible Loading**: Same commit SHA always returns identical data
//! - **Cache Management**: Efficient local caching in `~/.rips/git-cache/`
//! - **git:// Path Resolution**: Simple path format for loading versioned data
//! - **Source Provenance**: Complete tracking of data origin including commit metadata
//!
//! # Architecture
//!
//! ## Phase 1: Core Infrastructure
//!
//! - `GitRepoConfig`: Configuration for repository sources
//! - `GitSourceManager`: Manages checkouts and path resolution
//! - `CacheManager`: Handles cache directory operations
//! - Metadata tracking with `.rips-meta.json`
//!
//! ## Phase 2: Configuration Integration
//!
//! - Integration with `.rips-local.toml` configuration
//! - Support for git:// paths in data configuration
//! - Automatic checkout management
//!
//! ## Phase 3: Source Provenance (Current)
//!
//! - `SourceProvenance`: Complete tracking of data origin
//! - `GitProvenance`: Git commit metadata extraction
//! - File hash computation for tamper detection
//! - Integration with table lineage system
//!
//! ## Future Phases
//!
//! - **Phase 4**: Automatic updates and change detection
//! - **Phase 5**: Multi-repository dependency resolution
//!
//! # Usage Example
//!
//! ```rust,ignore
//! use actuarial_math::git::{GitSourceManager, GitRepoConfig, GitRepoConfigs};
//! use actuarial_math::git::provenance::SourceProvenance;
//! use std::path::PathBuf;
//!
//! // Configure repositories
//! let mut configs = GitRepoConfigs::new();
//! configs.add(GitRepoConfig::new(
//!     "mortality-tables",
//!     PathBuf::from("/path/to/mortality-tables-repo"),
//!     "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0".to_string(),
//! )?);
//!
//! // Initialize manager and ensure checkouts
//! let manager = GitSourceManager::from_config(configs)?;
//! manager.ensure_all_checkouts()?;
//!
//! // Resolve git:// paths to filesystem paths
//! let csv_path = manager.resolve_path("git://mortality-tables/SOA/2015VBT.csv")?;
//!
//! // Extract provenance for audit trail
//! let provenance = manager.get_provenance("git://mortality-tables/SOA/2015VBT.csv")?;
//! println!("Data loaded from commit: {}", provenance.git.unwrap().commit);
//!
//! // Load data from the resolved path
//! let mortality_table = MortalityTable::from_csv(&csv_path)?;
//! ```
//!
//! # Cache Structure
//!
//! ```text
//! ~/.rips/git-cache/
//! ├── mortality-tables/
//! │   ├── .rips-meta.json    # Cache metadata
//! │   ├── SOA/
//! │   │   ├── 2015VBT.csv
//! │   │   └── ...
//! │   └── ...
//! └── other-repo/
//!     └── ...
//! ```
//!
//! # Metadata Format
//!
//! Each cached repository includes a `.rips-meta.json` file:
//!
//! ```json
//! {
//!   "repo_name": "mortality-tables",
//!   "commit_sha": "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0",
//!   "source_path": "/path/to/source/repo",
//!   "checked_out_at": "2026-01-24T10:30:00Z",
//!   "cache_version": 1
//! }
//! ```
//!
//! # Error Handling
//!
//! All operations return `GitResult<T>` which wraps `GitError`:
//!
//! - `InvalidCommitSha`: SHA not 40 hex characters
//! - `RepositoryNotFound`: Source repository path invalid
//! - `CommitNotFound`: SHA not found in repository
//! - `CacheError`: Cache operation failed
//! - `InvalidGitPath`: Malformed git:// path
//! - `RepositoryNotConfigured`: Unknown repository name
//!
//! # Design Principles
//!
//! 1. **Immutability**: Only full commit SHAs (no branches, tags, or short SHAs)
//! 2. **Fail Fast**: Clear error messages for configuration issues
//! 3. **Cache Efficiency**: Reuse existing checkouts when possible
//! 4. **Audit Trails**: Metadata tracks what was loaded from where
//! 5. **Separation of Concerns**: No database dependencies in this module

pub mod cache;
pub mod config;
pub mod error;
pub mod manager;
pub mod provenance;

// Re-export primary types for convenience
pub use cache::{CacheManager, CacheMetadata};
pub use config::{GitRepoConfig, GitRepoConfigs};
pub use error::{GitError, GitResult};
pub use manager::GitSourceManager;
pub use provenance::{
    GitProvenance, SourceProvenance, SourceType, compute_data_hash, compute_file_hash,
};

#[cfg(test)]
mod integration_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Integration test: Full workflow from configuration to path resolution
    #[test]
    fn test_full_workflow() {
        let temp_dir = TempDir::new().unwrap();

        // Create a test git repository
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        let repo = git2::Repository::init(&repo_dir).unwrap();

        // Configure git
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test User").unwrap();
        config.set_str("user.email", "test@example.com").unwrap();

        // Create test directory structure
        let data_dir = repo_dir.join("data");
        fs::create_dir(&data_dir).unwrap();
        let test_file = data_dir.join("mortality.csv");
        fs::write(&test_file, "age,qx\n30,0.001\n31,0.0011").unwrap();

        // Add and commit
        let mut index = repo.index().unwrap();
        index
            .add_path(std::path::Path::new("data/mortality.csv"))
            .unwrap();
        index.write().unwrap();

        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();

        let sig = repo.signature().unwrap();
        let commit_oid = repo
            .commit(Some("HEAD"), &sig, &sig, "Add mortality table", &tree, &[])
            .unwrap();

        let commit_sha = commit_oid.to_string();

        // Configure GitSourceManager with custom cache
        let cache_base = temp_dir.path().join("cache");
        let cache = CacheManager::new_with_base_dir(cache_base.clone());

        let mut configs = GitRepoConfigs::new();
        configs.add(
            GitRepoConfig::new("mortality-data", repo_dir.clone(), commit_sha.clone()).unwrap(),
        );

        let manager = GitSourceManager::new_for_test(configs, cache);

        // Ensure checkouts
        manager.ensure_all_checkouts().unwrap();

        // Verify cache structure
        let cache_dir = cache_base.join("mortality-data");
        assert!(cache_dir.exists());
        assert!(cache_dir.join(".rips-meta.json").exists());
        assert!(cache_dir.join("data/mortality.csv").exists());

        // Resolve git:// path
        let resolved = manager
            .resolve_path("git://mortality-data/data/mortality.csv")
            .unwrap();

        assert!(resolved.exists());

        // Verify content
        let content = fs::read_to_string(&resolved).unwrap();
        assert!(content.contains("age,qx"));
        assert!(content.contains("30,0.001"));

        // Verify metadata
        let metadata_path = cache_dir.join(".rips-meta.json");
        let metadata = CacheMetadata::read_from_file(&metadata_path).unwrap();
        assert_eq!(metadata.repo_name, "mortality-data");
        assert_eq!(metadata.commit_sha, commit_sha);
        assert_eq!(metadata.cache_version, 1);

        // Test idempotency: second checkout should be a no-op
        manager.ensure_all_checkouts().unwrap();
        let metadata2 = CacheMetadata::read_from_file(&metadata_path).unwrap();
        assert_eq!(metadata.checked_out_at, metadata2.checked_out_at);
    }

    /// Test handling of multiple repositories
    #[test]
    fn test_multiple_repositories() {
        let temp_dir = TempDir::new().unwrap();

        // Helper to create a repo with a file
        let create_repo = |name: &str, file_content: &str| -> (std::path::PathBuf, String) {
            let repo_dir = temp_dir.path().join(name);
            fs::create_dir(&repo_dir).unwrap();

            let repo = git2::Repository::init(&repo_dir).unwrap();
            let mut config = repo.config().unwrap();
            config.set_str("user.name", "Test User").unwrap();
            config.set_str("user.email", "test@example.com").unwrap();

            let test_file = repo_dir.join("data.txt");
            fs::write(&test_file, file_content).unwrap();

            let mut index = repo.index().unwrap();
            index.add_path(std::path::Path::new("data.txt")).unwrap();
            index.write().unwrap();

            let tree_oid = index.write_tree().unwrap();
            let tree = repo.find_tree(tree_oid).unwrap();

            let sig = repo.signature().unwrap();
            let commit_oid = repo
                .commit(Some("HEAD"), &sig, &sig, "Initial", &tree, &[])
                .unwrap();

            (repo_dir, commit_oid.to_string())
        };

        let (repo1_dir, repo1_sha) = create_repo("repo1", "data from repo 1");
        let (repo2_dir, repo2_sha) = create_repo("repo2", "data from repo 2");

        // Configure manager
        let cache_base = temp_dir.path().join("cache");
        let cache = CacheManager::new_with_base_dir(cache_base.clone());

        let mut configs = GitRepoConfigs::new();
        configs.add(GitRepoConfig::new("repo1", repo1_dir, repo1_sha).unwrap());
        configs.add(GitRepoConfig::new("repo2", repo2_dir, repo2_sha).unwrap());

        let manager = GitSourceManager::new_for_test(configs, cache);

        // Ensure all checkouts
        manager.ensure_all_checkouts().unwrap();

        // Resolve paths from both repos
        let path1 = manager.resolve_path("git://repo1/data.txt").unwrap();
        let path2 = manager.resolve_path("git://repo2/data.txt").unwrap();

        let content1 = fs::read_to_string(&path1).unwrap();
        let content2 = fs::read_to_string(&path2).unwrap();

        assert_eq!(content1, "data from repo 1");
        assert_eq!(content2, "data from repo 2");
    }
}
