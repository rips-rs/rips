//! Git repository configuration types.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

use super::error::{GitError, GitResult};

/// Configuration for a git repository source.
///
/// Specifies the local path to a git repository and the exact commit SHA
/// to use. Only full 40-character commit SHAs are accepted to ensure
/// immutable references.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRepoConfig {
    /// Name identifier for this repository (used in git:// paths)
    pub name: String,

    /// Local filesystem path to the git repository
    pub path: PathBuf,

    /// Full 40-character commit SHA (immutable reference)
    pub commit_sha: String,
}

impl GitRepoConfig {
    /// Create a new git repository configuration.
    ///
    /// # Arguments
    ///
    /// * `name` - Repository identifier (e.g., "mortality-tables")
    /// * `path` - Local path to the git repository
    /// * `commit_sha` - Full 40-character commit SHA
    ///
    /// # Errors
    ///
    /// Returns `GitError::InvalidCommitSha` if the SHA is not exactly 40 hex characters.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use actuarial_math::git::GitRepoConfig;
    /// use std::path::PathBuf;
    ///
    /// let config = GitRepoConfig::new(
    ///     "mortality-tables",
    ///     PathBuf::from("/path/to/repo"),
    ///     "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0".to_string(),
    /// )?;
    /// ```
    pub fn new(name: impl Into<String>, path: PathBuf, commit_sha: String) -> GitResult<Self> {
        let name = name.into();
        Self::validate_commit_sha(&commit_sha)?;
        Ok(Self {
            name,
            path,
            commit_sha,
        })
    }

    /// Validate that a commit SHA is exactly 40 hexadecimal characters.
    fn validate_commit_sha(sha: &str) -> GitResult<()> {
        if sha.len() != 40 {
            return Err(GitError::InvalidCommitSha {
                sha: sha.to_string(),
            });
        }

        if !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(GitError::InvalidCommitSha {
                sha: sha.to_string(),
            });
        }

        Ok(())
    }
}

/// Collection of git repository configurations.
///
/// Maintains a mapping from repository names to their configurations,
/// allowing resolution of git:// paths to filesystem locations.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitRepoConfigs {
    /// Map from repository name to configuration
    repositories: HashMap<String, GitRepoConfig>,
}

impl GitRepoConfigs {
    /// Create a new empty configuration collection.
    pub fn new() -> Self {
        Self {
            repositories: HashMap::new(),
        }
    }

    /// Add a repository configuration.
    ///
    /// If a configuration with the same name already exists, it will be replaced.
    pub fn add(&mut self, config: GitRepoConfig) {
        self.repositories.insert(config.name.clone(), config);
    }

    /// Get a repository configuration by name.
    pub fn get(&self, name: &str) -> Option<&GitRepoConfig> {
        self.repositories.get(name)
    }

    /// Get all repository configurations.
    pub fn all(&self) -> impl Iterator<Item = &GitRepoConfig> {
        self.repositories.values()
    }

    /// Get the number of configured repositories.
    pub fn len(&self) -> usize {
        self.repositories.len()
    }

    /// Check if there are no configured repositories.
    pub fn is_empty(&self) -> bool {
        self.repositories.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_commit_sha() {
        let config = GitRepoConfig::new(
            "test-repo",
            PathBuf::from("/path/to/repo"),
            "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0".to_string(),
        );
        assert!(config.is_ok());
    }

    #[test]
    fn test_invalid_commit_sha_too_short() {
        let config = GitRepoConfig::new(
            "test-repo",
            PathBuf::from("/path/to/repo"),
            "a1b2c3d4".to_string(),
        );
        assert_matches!(config, Err(GitError::InvalidCommitSha { .. }));
    }

    #[test]
    fn test_invalid_commit_sha_non_hex() {
        let config = GitRepoConfig::new(
            "test-repo",
            PathBuf::from("/path/to/repo"),
            "g1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0".to_string(),
        );
        assert_matches!(config, Err(GitError::InvalidCommitSha { .. }));
    }

    #[test]
    fn test_repo_configs_operations() {
        let mut configs = GitRepoConfigs::new();
        assert_eq!(configs.len(), 0);
        assert!(configs.is_empty());

        let config = GitRepoConfig::new(
            "repo1",
            PathBuf::from("/path/1"),
            "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0".to_string(),
        )
        .unwrap();

        configs.add(config.clone());
        assert_eq!(configs.len(), 1);
        assert!(!configs.is_empty());

        let retrieved = configs.get("repo1");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().name, "repo1");

        let missing = configs.get("repo2");
        assert!(missing.is_none());
    }
}
