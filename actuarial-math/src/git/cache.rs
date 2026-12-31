//! Cache directory management for git source checkouts.
//!
//! Manages the `~/.rips/git-cache/` directory structure where git repositories
//! are checked out at specific commits for reproducible data loading.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use super::error::{GitError, GitResult};

/// Metadata stored in each cache directory to track checkout information.
///
/// Written as `.rips-meta.json` in each repository cache directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheMetadata {
    /// Name of the repository
    pub repo_name: String,

    /// Commit SHA that is checked out
    pub commit_sha: String,

    /// Original source repository path
    pub source_path: PathBuf,

    /// Timestamp when this checkout was created
    pub checked_out_at: DateTime<Utc>,

    /// Version of the cache format (for future compatibility)
    pub cache_version: u32,
}

impl CacheMetadata {
    /// Create new cache metadata.
    pub fn new(repo_name: String, commit_sha: String, source_path: PathBuf) -> Self {
        Self {
            repo_name,
            commit_sha,
            source_path,
            checked_out_at: Utc::now(),
            cache_version: 1,
        }
    }

    /// Write metadata to a file.
    pub fn write_to_file(&self, path: &Path) -> GitResult<()> {
        let json = serde_json::to_string_pretty(self)?;
        fs::write(path, json)?;
        Ok(())
    }

    /// Read metadata from a file.
    pub fn read_from_file(path: &Path) -> GitResult<Self> {
        let json = fs::read_to_string(path)?;
        let metadata: CacheMetadata = serde_json::from_str(&json)?;
        Ok(metadata)
    }
}

/// Manages the cache directory structure.
///
/// Cache location: `~/.rips/git-cache/{repo_name}/`
#[derive(Debug)]
pub struct CacheManager {
    /// Base cache directory (`~/.rips/git-cache/`)
    base_dir: PathBuf,
}

impl CacheManager {
    /// Create a new cache manager.
    ///
    /// # Errors
    ///
    /// Returns `GitError::HomeDirectoryNotFound` if the home directory cannot be determined.
    pub fn new() -> GitResult<Self> {
        let home_dir = directories::BaseDirs::new()
            .ok_or(GitError::HomeDirectoryNotFound)?
            .home_dir()
            .to_path_buf();

        let base_dir = home_dir.join(".rips").join("git-cache");

        Ok(Self { base_dir })
    }

    /// Create a cache manager with a custom base directory (for testing).
    #[cfg(test)]
    pub(crate) fn new_with_base_dir(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }

    /// Get the base cache directory path.
    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    /// Get the cache directory for a specific repository.
    pub fn repo_cache_dir(&self, repo_name: &str) -> PathBuf {
        self.base_dir.join(repo_name)
    }

    /// Ensure the base cache directory exists with proper permissions.
    pub fn ensure_base_dir(&self) -> GitResult<()> {
        if !self.base_dir.exists() {
            fs::create_dir_all(&self.base_dir).map_err(|e| GitError::CacheError {
                path: self.base_dir.clone(),
                message: format!("Failed to create cache directory: {}", e),
            })?;
        }
        Ok(())
    }

    /// Ensure a repository cache directory exists.
    pub fn ensure_repo_cache_dir(&self, repo_name: &str) -> GitResult<PathBuf> {
        self.ensure_base_dir()?;
        let repo_dir = self.repo_cache_dir(repo_name);

        if !repo_dir.exists() {
            fs::create_dir_all(&repo_dir).map_err(|e| GitError::CacheError {
                path: repo_dir.clone(),
                message: format!("Failed to create repository cache directory: {}", e),
            })?;
        }

        Ok(repo_dir)
    }

    /// Get the metadata file path for a repository cache.
    pub fn metadata_file_path(&self, repo_name: &str) -> PathBuf {
        self.repo_cache_dir(repo_name).join(".rips-meta.json")
    }

    /// Write metadata for a repository cache.
    pub fn write_metadata(&self, metadata: &CacheMetadata) -> GitResult<()> {
        let metadata_path = self.metadata_file_path(&metadata.repo_name);
        metadata.write_to_file(&metadata_path)
    }

    /// Read metadata for a repository cache.
    pub fn read_metadata(&self, repo_name: &str) -> GitResult<Option<CacheMetadata>> {
        let metadata_path = self.metadata_file_path(repo_name);

        if !metadata_path.exists() {
            return Ok(None);
        }

        let metadata = CacheMetadata::read_from_file(&metadata_path)?;
        Ok(Some(metadata))
    }

    /// Check if a repository cache exists and is valid for the given commit.
    pub fn is_cache_valid(&self, repo_name: &str, commit_sha: &str) -> GitResult<bool> {
        let repo_dir = self.repo_cache_dir(repo_name);

        if !repo_dir.exists() {
            return Ok(false);
        }

        // Check if metadata exists and matches
        match self.read_metadata(repo_name)? {
            Some(metadata) => Ok(metadata.commit_sha == commit_sha),
            None => Ok(false),
        }
    }

    /// Remove a repository cache directory (for cleanup or re-checkout).
    pub fn remove_cache(&self, repo_name: &str) -> GitResult<()> {
        let repo_dir = self.repo_cache_dir(repo_name);

        if repo_dir.exists() {
            fs::remove_dir_all(&repo_dir).map_err(|e| GitError::CacheError {
                path: repo_dir.clone(),
                message: format!("Failed to remove cache directory: {}", e),
            })?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn create_test_cache_manager(temp_dir: &TempDir) -> CacheManager {
        CacheManager::new_with_base_dir(temp_dir.path().join("git-cache"))
    }

    #[test]
    fn test_cache_manager_paths() {
        let temp_dir = TempDir::new().unwrap();
        let manager = create_test_cache_manager(&temp_dir);

        let base = manager.base_dir();
        assert!(base.ends_with("git-cache"));

        let repo_dir = manager.repo_cache_dir("test-repo");
        assert!(repo_dir.ends_with("git-cache/test-repo"));

        let meta_path = manager.metadata_file_path("test-repo");
        assert!(meta_path.ends_with("git-cache/test-repo/.rips-meta.json"));
    }

    #[test]
    fn test_ensure_directories() {
        let temp_dir = TempDir::new().unwrap();
        let manager = create_test_cache_manager(&temp_dir);

        assert!(!manager.base_dir().exists());

        manager.ensure_base_dir().unwrap();
        assert!(manager.base_dir().exists());

        let repo_dir = manager.ensure_repo_cache_dir("test-repo").unwrap();
        assert!(repo_dir.exists());
    }

    #[test]
    fn test_metadata_operations() {
        let temp_dir = TempDir::new().unwrap();
        let manager = create_test_cache_manager(&temp_dir);

        manager.ensure_repo_cache_dir("test-repo").unwrap();

        let metadata = CacheMetadata::new(
            "test-repo".to_string(),
            "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0".to_string(),
            PathBuf::from("/source/path"),
        );

        // Write metadata
        manager.write_metadata(&metadata).unwrap();

        // Read metadata back
        let read_meta = manager.read_metadata("test-repo").unwrap();
        assert!(read_meta.is_some());

        let read_meta = read_meta.unwrap();
        assert_eq!(read_meta.repo_name, "test-repo");
        assert_eq!(
            read_meta.commit_sha,
            "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0"
        );
        assert_eq!(read_meta.cache_version, 1);
    }

    #[test]
    fn test_cache_validation() {
        let temp_dir = TempDir::new().unwrap();
        let manager = create_test_cache_manager(&temp_dir);

        // Non-existent cache is invalid
        assert!(
            !manager
                .is_cache_valid("test-repo", "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0")
                .unwrap()
        );

        // Create cache with metadata
        manager.ensure_repo_cache_dir("test-repo").unwrap();
        let metadata = CacheMetadata::new(
            "test-repo".to_string(),
            "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0".to_string(),
            PathBuf::from("/source/path"),
        );
        manager.write_metadata(&metadata).unwrap();

        // Cache is valid for matching commit
        assert!(
            manager
                .is_cache_valid("test-repo", "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0")
                .unwrap()
        );

        // Cache is invalid for different commit
        assert!(
            !manager
                .is_cache_valid("test-repo", "0000000000000000000000000000000000000000")
                .unwrap()
        );
    }

    #[test]
    fn test_remove_cache() {
        let temp_dir = TempDir::new().unwrap();
        let manager = create_test_cache_manager(&temp_dir);

        let repo_dir = manager.ensure_repo_cache_dir("test-repo").unwrap();
        assert!(repo_dir.exists());

        manager.remove_cache("test-repo").unwrap();
        assert!(!repo_dir.exists());

        // Removing non-existent cache should not error
        manager.remove_cache("non-existent").unwrap();
    }
}
