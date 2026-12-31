//! Git source manager for reproducible data loading.
//!
//! Manages git repository checkouts at specific commits and resolves git:// paths
//! to filesystem locations.

use git2::{Oid, Repository, build::CheckoutBuilder};
use std::path::{Path, PathBuf};

use super::cache::{CacheManager, CacheMetadata};
use super::config::{GitRepoConfig, GitRepoConfigs};
use super::error::{GitError, GitResult};
use super::provenance::SourceProvenance;

/// Manages git repository checkouts and path resolution.
///
/// The GitSourceManager ensures that all configured repositories are checked out
/// at their specified commit SHAs in the cache directory, enabling reproducible
/// data loading through git:// paths.
///
/// # Example
///
/// ```rust,ignore
/// use actuarial_math::git::{GitSourceManager, GitRepoConfig, GitRepoConfigs};
/// use std::path::PathBuf;
///
/// let mut configs = GitRepoConfigs::new();
/// configs.add(GitRepoConfig::new(
///     "mortality-tables",
///     PathBuf::from("/path/to/repo"),
///     "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0".to_string(),
/// )?);
///
/// let manager = GitSourceManager::from_config(configs)?;
/// manager.ensure_all_checkouts()?;
///
/// let path = manager.resolve_path("git://mortality-tables/SOA/2015VBT.csv")?;
/// ```
#[derive(Debug)]
pub struct GitSourceManager {
    /// Repository configurations
    configs: GitRepoConfigs,

    /// Cache directory manager
    cache: CacheManager,
}

impl GitSourceManager {
    /// Create a new GitSourceManager from repository configurations.
    ///
    /// # Errors
    ///
    /// Returns an error if the cache directory cannot be initialized.
    pub fn from_config(configs: GitRepoConfigs) -> GitResult<Self> {
        let cache = CacheManager::new()?;
        Ok(Self { configs, cache })
    }

    /// Create a GitSourceManager with a custom cache manager (for testing).
    #[cfg(test)]
    pub(crate) fn new_for_test(configs: GitRepoConfigs, cache: CacheManager) -> Self {
        Self { configs, cache }
    }

    /// Ensure all configured repositories are checked out at their specified commits.
    ///
    /// For each repository:
    /// 1. Check if a valid cache exists for the commit SHA
    /// 2. If not, remove any existing cache and perform a fresh checkout
    /// 3. Write cache metadata
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Any repository path is invalid
    /// - Any commit SHA is not found in its repository
    /// - Checkout operations fail
    /// - Cache operations fail
    pub fn ensure_all_checkouts(&self) -> GitResult<()> {
        self.cache.ensure_base_dir()?;

        for config in self.configs.all() {
            self.ensure_checkout(config)?;
        }

        Ok(())
    }

    /// Ensure a single named repository is checked out at its configured commit.
    pub fn ensure_checkout_by_name(&self, repo_name: &str) -> GitResult<()> {
        let config =
            self.configs
                .get(repo_name)
                .ok_or_else(|| GitError::RepositoryNotConfigured {
                    name: repo_name.to_string(),
                })?;
        self.cache.ensure_base_dir()?;
        self.ensure_checkout(config)
    }

    /// Ensure a single repository is checked out.
    fn ensure_checkout(&self, config: &GitRepoConfig) -> GitResult<()> {
        // Check if valid cache already exists
        if self
            .cache
            .is_cache_valid(&config.name, &config.commit_sha)?
        {
            return Ok(());
        }

        // Remove any existing cache
        self.cache.remove_cache(&config.name)?;

        // Open the source repository
        let repo = Repository::open(&config.path).map_err(|_| GitError::RepositoryNotFound {
            path: config.path.clone(),
        })?;

        // Parse and find the commit
        let oid = Oid::from_str(&config.commit_sha).map_err(|_| GitError::InvalidCommitSha {
            sha: config.commit_sha.clone(),
        })?;

        let commit = repo
            .find_commit(oid)
            .map_err(|_| GitError::CommitNotFound {
                sha: config.commit_sha.clone(),
                path: config.path.clone(),
            })?;

        // Prepare cache directory
        let cache_dir = self.cache.ensure_repo_cache_dir(&config.name)?;

        // Perform checkout using git2
        self.checkout_commit_to_directory(&repo, &commit, &cache_dir, config)?;

        // Write metadata
        let metadata = CacheMetadata::new(
            config.name.clone(),
            config.commit_sha.clone(),
            config.path.clone(),
        );
        self.cache.write_metadata(&metadata)?;

        Ok(())
    }

    /// Checkout a specific commit to a directory using git2 library.
    ///
    /// This creates a working directory copy of the repository at the specified commit,
    /// without the .git directory (similar to git archive or git checkout-index).
    fn checkout_commit_to_directory(
        &self,
        repo: &Repository,
        commit: &git2::Commit,
        target_dir: &Path,
        config: &GitRepoConfig,
    ) -> GitResult<()> {
        // Get the tree for this commit
        let tree = commit.tree().map_err(|e| GitError::CheckoutFailed {
            repo: config.name.clone(),
            sha: config.commit_sha.clone(),
            message: format!("Failed to get tree: {}", e),
        })?;

        // Use checkout builder to extract files
        let mut checkout_builder = CheckoutBuilder::new();
        checkout_builder
            .force()
            .target_dir(target_dir)
            .remove_untracked(true)
            .remove_ignored(true);

        repo.checkout_tree(tree.as_object(), Some(&mut checkout_builder))
            .map_err(|e| GitError::CheckoutFailed {
                repo: config.name.clone(),
                sha: config.commit_sha.clone(),
                message: format!("Checkout failed: {}", e),
            })?;

        Ok(())
    }

    /// Resolve a git:// path to a filesystem path.
    ///
    /// # Path Format
    ///
    /// Git paths have the format: `git://<repo-name>/<file-path>`
    ///
    /// For example: `git://mortality-tables/SOA/2015VBT.csv`
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The path format is invalid
    /// - The repository name is not found in configuration
    /// - The repository has not been checked out
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let path = manager.resolve_path("git://mortality-tables/SOA/2015VBT.csv")?;
    /// // Returns: ~/.rips/git-cache/mortality-tables/SOA/2015VBT.csv
    /// ```
    pub fn resolve_path(&self, git_path: &str) -> GitResult<PathBuf> {
        // Parse git:// path
        let (repo_name, file_path) = self.parse_git_path(git_path)?;

        // Get repository configuration
        let config =
            self.configs
                .get(repo_name)
                .ok_or_else(|| GitError::RepositoryNotConfigured {
                    name: repo_name.to_string(),
                })?;

        // Verify cache exists and is valid
        if !self
            .cache
            .is_cache_valid(&config.name, &config.commit_sha)?
        {
            return Err(GitError::CacheError {
                path: self.cache.repo_cache_dir(&config.name),
                message: format!(
                    "Cache not found or invalid for repository '{}'. Call ensure_all_checkouts() first.",
                    config.name
                ),
            });
        }

        // Construct filesystem path
        let cache_dir = self.cache.repo_cache_dir(&config.name);
        let resolved_path = cache_dir.join(file_path);

        Ok(resolved_path)
    }

    /// Get source provenance for a git:// path.
    ///
    /// This extracts complete provenance metadata including git commit information
    /// and file hash for audit trails.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The path format is invalid
    /// - The repository is not configured
    /// - The repository has not been checked out
    /// - The file does not exist
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// let provenance = manager.get_provenance("git://mortality-tables/SOA/2015VBT.csv")?;
    /// println!("Loaded from commit: {}", provenance.git.unwrap().commit);
    /// println!("File hash: {}", provenance.file_hash);
    /// ```
    pub fn get_provenance(&self, git_path: &str) -> GitResult<SourceProvenance> {
        // Parse git:// path
        let (repo_name, file_path) = self.parse_git_path(git_path)?;

        // Get repository configuration
        let config =
            self.configs
                .get(repo_name)
                .ok_or_else(|| GitError::RepositoryNotConfigured {
                    name: repo_name.to_string(),
                })?;

        // Resolve to actual filesystem path
        let actual_file_path = self.resolve_path(git_path)?;

        // Extract provenance with git metadata
        SourceProvenance::from_git(
            &config.path,
            &config.commit_sha,
            file_path,
            &actual_file_path,
        )
    }

    /// Parse a git:// path into repository name and file path components.
    ///
    /// Expected format: `git://<repo-name>/<file-path>`
    fn parse_git_path<'a>(&self, git_path: &'a str) -> GitResult<(&'a str, &'a str)> {
        // Check prefix
        if !git_path.starts_with("git://") {
            return Err(GitError::InvalidGitPath {
                path: git_path.to_string(),
            });
        }

        // Remove prefix
        let remainder = &git_path[6..];

        // Find first slash to separate repo name from file path
        let slash_pos = remainder
            .find('/')
            .ok_or_else(|| GitError::InvalidGitPath {
                path: git_path.to_string(),
            })?;

        let repo_name = &remainder[..slash_pos];
        let file_path = &remainder[slash_pos + 1..];

        if repo_name.is_empty() || file_path.is_empty() {
            return Err(GitError::InvalidGitPath {
                path: git_path.to_string(),
            });
        }

        Ok((repo_name, file_path))
    }

    /// Get the cache directory path for a repository.
    pub fn cache_dir(&self, repo_name: &str) -> PathBuf {
        self.cache.repo_cache_dir(repo_name)
    }

    /// Get a reference to the repository configurations.
    pub fn configs(&self) -> &GitRepoConfigs {
        &self.configs
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    /// Helper to create a test git repository with a commit
    /// Returns the commit SHA
    fn create_test_git_repo(dir: &Path) -> String {
        // Initialize repository
        let repo = Repository::init(dir).unwrap();

        // Configure git (required for commits)
        {
            let mut config = repo.config().unwrap();
            config.set_str("user.name", "Test User").unwrap();
            config.set_str("user.email", "test@example.com").unwrap();
        }

        // Create a test file
        let test_file = dir.join("test.txt");
        fs::write(&test_file, "test content").unwrap();

        // Add file to index
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("test.txt")).unwrap();
        index.write().unwrap();

        // Create tree
        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();

        // Create commit
        let sig = repo.signature().unwrap();
        let commit_oid = repo
            .commit(Some("HEAD"), &sig, &sig, "Initial commit", &tree, &[])
            .unwrap();

        commit_oid.to_string()
    }

    #[test]
    fn test_parse_git_path() {
        let configs = GitRepoConfigs::new();
        let cache = CacheManager::new().unwrap();
        let manager = GitSourceManager::new_for_test(configs, cache);

        // Valid path
        let result = manager.parse_git_path("git://repo-name/path/to/file.csv");
        assert!(result.is_ok());
        let (repo, path) = result.unwrap();
        assert_eq!(repo, "repo-name");
        assert_eq!(path, "path/to/file.csv");

        // Missing git:// prefix
        let result = manager.parse_git_path("repo-name/path/to/file.csv");
        assert_matches!(result, Err(GitError::InvalidGitPath { .. }));

        // Missing file path
        let result = manager.parse_git_path("git://repo-name");
        assert_matches!(result, Err(GitError::InvalidGitPath { .. }));

        // Empty repo name
        let result = manager.parse_git_path("git:///path/to/file.csv");
        assert_matches!(result, Err(GitError::InvalidGitPath { .. }));
    }

    #[test]
    fn test_git_source_manager_checkout() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create test repository
        let commit_sha = create_test_git_repo(&repo_dir);

        // Create cache in temp directory
        let cache_base = temp_dir.path().join("cache");
        let cache = CacheManager::new_with_base_dir(cache_base.clone());

        // Configure manager
        let mut configs = GitRepoConfigs::new();
        configs.add(GitRepoConfig::new("test-repo", repo_dir.clone(), commit_sha.clone()).unwrap());

        let manager = GitSourceManager::new_for_test(configs, cache);

        // Ensure checkout
        manager.ensure_all_checkouts().unwrap();

        // Verify cache directory exists
        let cache_dir = cache_base.join("test-repo");
        assert!(cache_dir.exists());

        // Verify metadata exists
        let meta_file = cache_dir.join(".rips-meta.json");
        assert!(meta_file.exists());

        // Verify test file was checked out
        let test_file = cache_dir.join("test.txt");
        assert!(test_file.exists());
        let content = fs::read_to_string(&test_file).unwrap();
        assert_eq!(content, "test content");

        // Verify metadata content
        let metadata = CacheMetadata::read_from_file(&meta_file).unwrap();
        assert_eq!(metadata.repo_name, "test-repo");
        assert_eq!(metadata.commit_sha, commit_sha);
    }

    #[test]
    fn test_resolve_path() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create test repository
        let commit_sha = create_test_git_repo(&repo_dir);

        // Create cache in temp directory
        let cache_base = temp_dir.path().join("cache");
        let cache = CacheManager::new_with_base_dir(cache_base.clone());

        // Configure manager
        let mut configs = GitRepoConfigs::new();
        configs.add(GitRepoConfig::new("test-repo", repo_dir, commit_sha).unwrap());

        let manager = GitSourceManager::new_for_test(configs, cache);

        // Ensure checkout first
        manager.ensure_all_checkouts().unwrap();

        // Resolve path
        let resolved = manager.resolve_path("git://test-repo/test.txt").unwrap();

        let expected = cache_base.join("test-repo").join("test.txt");
        assert_eq!(resolved, expected);
        assert!(resolved.exists());
    }

    #[test]
    fn test_resolve_path_errors() {
        let configs = GitRepoConfigs::new();
        let cache = CacheManager::new().unwrap();
        let manager = GitSourceManager::new_for_test(configs, cache);

        // Repository not configured
        let result = manager.resolve_path("git://unknown-repo/file.txt");
        assert_matches!(result, Err(GitError::RepositoryNotConfigured { .. }));

        // Invalid path format
        let result = manager.resolve_path("invalid-path");
        assert_matches!(result, Err(GitError::InvalidGitPath { .. }));
    }

    #[test]
    fn test_invalid_commit_sha() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create test repository
        let _commit_sha = create_test_git_repo(&repo_dir);

        // Use invalid commit SHA
        let invalid_sha = "0000000000000000000000000000000000000000".to_string();

        let cache_base = temp_dir.path().join("cache");
        let cache = CacheManager::new_with_base_dir(cache_base);

        let mut configs = GitRepoConfigs::new();
        configs.add(GitRepoConfig::new("test-repo", repo_dir, invalid_sha).unwrap());

        let manager = GitSourceManager::new_for_test(configs, cache);

        // Should fail with commit not found
        let result = manager.ensure_all_checkouts();
        assert_matches!(result, Err(GitError::CommitNotFound { .. }));
    }

    #[test]
    fn test_get_provenance() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create test repository
        let commit_sha = create_test_git_repo(&repo_dir);

        // Create cache in temp directory
        let cache_base = temp_dir.path().join("cache");
        let cache = CacheManager::new_with_base_dir(cache_base);

        // Configure manager
        let mut configs = GitRepoConfigs::new();
        configs.add(GitRepoConfig::new("test-repo", repo_dir.clone(), commit_sha.clone()).unwrap());

        let manager = GitSourceManager::new_for_test(configs, cache);

        // Ensure checkout first
        manager.ensure_all_checkouts().unwrap();

        // Get provenance
        let provenance = manager.get_provenance("git://test-repo/test.txt").unwrap();

        // Verify provenance
        assert_eq!(
            provenance.source_type,
            super::super::provenance::SourceType::Git
        );
        assert!(provenance.git.is_some());

        let git_prov = provenance.git.unwrap();
        assert_eq!(git_prov.commit, commit_sha);
        assert_eq!(git_prov.file_path, "test.txt");
        assert_eq!(git_prov.commit_author, "Test User <test@example.com>");

        // Verify file hash is present
        assert_eq!(provenance.file_hash.len(), 64);
    }

    #[test]
    fn test_ensure_checkout_by_name_only_checks_out_target_repo() {
        let temp_dir = TempDir::new().unwrap();
        let repo_a = temp_dir.path().join("repo-a");
        let repo_b = temp_dir.path().join("repo-b");
        fs::create_dir(&repo_a).unwrap();
        fs::create_dir(&repo_b).unwrap();

        let sha_a = create_test_git_repo(&repo_a);
        let sha_b = create_test_git_repo(&repo_b);

        let cache_base = temp_dir.path().join("cache");
        let cache = CacheManager::new_with_base_dir(cache_base);

        let mut configs = GitRepoConfigs::new();
        configs.add(GitRepoConfig::new("repo-a", repo_a, sha_a).unwrap());
        configs.add(GitRepoConfig::new("repo-b", repo_b, sha_b).unwrap());

        let manager = GitSourceManager::new_for_test(configs, cache);

        manager.ensure_checkout_by_name("repo-a").unwrap();
        assert!(manager.cache_dir("repo-a").join("test.txt").exists());
        assert!(!manager.cache_dir("repo-b").exists());

        assert_matches!(
            manager.ensure_checkout_by_name("missing"),
            Err(GitError::RepositoryNotConfigured { .. })
        );
    }
}
