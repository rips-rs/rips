//! Source provenance tracking for actuarial data files.
//!
//! This module provides comprehensive tracking of where data came from, including
//! git commit metadata, file hashes, and load timestamps. This is critical for
//! regulatory compliance and reproducibility.

use chrono::{DateTime, Utc};
use git2::{Oid, Repository};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

use super::error::{GitError, GitResult};

/// Complete source provenance for a data file.
///
/// This captures all information needed to reproduce the exact data load,
/// including git metadata when available and cryptographic file hashes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SourceProvenance {
    /// Type of source (git, filesystem, embedded, or generated)
    pub source_type: SourceType,

    /// Git provenance metadata (if loaded from git repository)
    pub git: Option<GitProvenance>,

    /// SHA-256 hash of the file content
    pub file_hash: String,

    /// Timestamp when the data was loaded
    pub loaded_at: DateTime<Utc>,
}

impl SourceProvenance {
    /// Create provenance for a filesystem file (no git metadata).
    pub fn from_file(file_path: &Path) -> GitResult<Self> {
        let file_hash = compute_file_hash(file_path)?;

        Ok(Self {
            source_type: SourceType::Filesystem,
            git: None,
            file_hash,
            loaded_at: Utc::now(),
        })
    }

    /// Create provenance from git repository metadata.
    ///
    /// This extracts full git metadata including commit author, timestamp, and message.
    pub fn from_git(
        repo_path: &Path,
        commit_sha: &str,
        file_path: &str,
        actual_file_path: &Path,
    ) -> GitResult<Self> {
        let file_hash = compute_file_hash(actual_file_path)?;

        let git_provenance = GitProvenance::extract(repo_path, commit_sha, file_path)?;

        Ok(Self {
            source_type: SourceType::Git,
            git: Some(git_provenance),
            file_hash,
            loaded_at: Utc::now(),
        })
    }

    /// Create provenance for embedded data (data compiled into binary).
    pub fn from_embedded(_identifier: &str, data: &[u8]) -> Self {
        let file_hash = compute_data_hash(data);

        Self {
            source_type: SourceType::Embedded,
            git: None,
            file_hash,
            loaded_at: Utc::now(),
        }
    }

    /// Create provenance for generated data (computed at runtime).
    pub fn from_generated(_description: &str, data: &[u8]) -> Self {
        let file_hash = compute_data_hash(data);

        Self {
            source_type: SourceType::Generated,
            git: None,
            file_hash,
            loaded_at: Utc::now(),
        }
    }

    /// Get a short display string for the provenance.
    pub fn short_description(&self) -> String {
        match self.source_type {
            SourceType::Git => {
                if let Some(ref git) = self.git {
                    format!("git:{}", &git.commit[..8])
                } else {
                    "git:unknown".to_string()
                }
            }
            SourceType::Filesystem => format!("file:{}", &self.file_hash[..8]),
            SourceType::Embedded => format!("embedded:{}", &self.file_hash[..8]),
            SourceType::Generated => format!("generated:{}", &self.file_hash[..8]),
        }
    }

    /// Generate a detailed audit report for this provenance.
    pub fn audit_report(&self) -> String {
        let mut report = String::new();

        report.push_str(&format!("Source Type: {:?}\n", self.source_type));
        report.push_str(&format!("File Hash (SHA-256): {}\n", self.file_hash));
        report.push_str(&format!("Loaded At: {}\n", self.loaded_at));

        if let Some(ref git) = self.git {
            report.push_str("\nGit Metadata:\n");
            report.push_str(&format!("  Repository: {}\n", git.repo_path));
            report.push_str(&format!("  Commit: {}\n", git.commit));
            report.push_str(&format!("  File Path: {}\n", git.file_path));
            report.push_str(&format!("  Commit Timestamp: {}\n", git.commit_timestamp));
            report.push_str(&format!("  Commit Author: {}\n", git.commit_author));
            report.push_str(&format!("  Commit Subject: {}\n", git.commit_subject));
        }

        report
    }

    /// Compute a fingerprint hash that includes provenance data.
    ///
    /// This combines the file hash with git metadata to create a unique
    /// identifier for this specific data load.
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();

        hasher.update(format!("{:?}", self.source_type).as_bytes());
        hasher.update(self.file_hash.as_bytes());

        if let Some(ref git) = self.git {
            hasher.update(git.commit.as_bytes());
            hasher.update(git.file_path.as_bytes());
        }

        let result = hasher.finalize();
        hex::encode(result)
    }
}

/// Git-specific provenance metadata.
///
/// Captures complete information about the git commit from which data was loaded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GitProvenance {
    /// Path to the git repository on the local filesystem
    pub repo_path: String,

    /// Full 40-character commit SHA
    pub commit: String,

    /// Path to the file within the repository
    pub file_path: String,

    /// Timestamp of the commit
    pub commit_timestamp: DateTime<Utc>,

    /// Author name and email from the commit
    pub commit_author: String,

    /// First line of the commit message
    pub commit_subject: String,
}

impl GitProvenance {
    /// Extract git provenance metadata from a repository.
    pub fn extract(repo_path: &Path, commit_sha: &str, file_path: &str) -> GitResult<Self> {
        let repo = Repository::open(repo_path).map_err(|_| GitError::RepositoryNotFound {
            path: repo_path.to_path_buf(),
        })?;

        let oid = Oid::from_str(commit_sha).map_err(|_| GitError::InvalidCommitSha {
            sha: commit_sha.to_string(),
        })?;

        let commit = repo
            .find_commit(oid)
            .map_err(|_| GitError::CommitNotFound {
                sha: commit_sha.to_string(),
                path: repo_path.to_path_buf(),
            })?;

        // Extract commit metadata
        let commit_timestamp =
            DateTime::from_timestamp(commit.time().seconds(), 0).unwrap_or_else(Utc::now);

        let author = commit.author();
        let commit_author = format!(
            "{} <{}>",
            author.name().unwrap_or("Unknown"),
            author.email().unwrap_or("unknown@example.com")
        );

        let message = commit.message().unwrap_or("");
        let commit_subject = message.lines().next().unwrap_or("").to_string();

        Ok(Self {
            repo_path: repo_path.to_string_lossy().to_string(),
            commit: commit_sha.to_string(),
            file_path: file_path.to_string(),
            commit_timestamp,
            commit_author,
            commit_subject,
        })
    }
}

/// Type of data source.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SourceType {
    /// Data loaded from a git repository
    Git,

    /// Data loaded from the filesystem
    Filesystem,

    /// Data embedded in the binary
    Embedded,

    /// Data generated at runtime
    Generated,
}

/// Compute SHA-256 hash of a file's contents.
///
/// # Errors
///
/// Returns an error if the file cannot be read.
pub fn compute_file_hash(path: &Path) -> GitResult<String> {
    let content = fs::read(path)?;
    Ok(compute_data_hash(&content))
}

/// Compute SHA-256 hash of raw data.
pub fn compute_data_hash(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    let result = hasher.finalize();
    hex::encode(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn test_compute_file_hash() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.txt");
        fs::write(&file_path, b"test content").unwrap();

        let hash = compute_file_hash(&file_path).unwrap();

        // Hash should be consistent
        let hash2 = compute_file_hash(&file_path).unwrap();
        assert_eq!(hash, hash2);

        // Hash should be 64 characters (256 bits in hex)
        assert_eq!(hash.len(), 64);
    }

    #[test]
    fn test_compute_data_hash() {
        let data = b"test content";
        let hash = compute_data_hash(data);

        // Hash should be consistent
        let hash2 = compute_data_hash(data);
        assert_eq!(hash, hash2);

        // Different data should produce different hash
        let hash3 = compute_data_hash(b"different content");
        assert_ne!(hash, hash3);
    }

    #[test]
    fn test_source_provenance_from_file() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.txt");
        fs::write(&file_path, b"test content").unwrap();

        let provenance = SourceProvenance::from_file(&file_path).unwrap();

        assert_eq!(provenance.source_type, SourceType::Filesystem);
        assert!(provenance.git.is_none());
        assert_eq!(provenance.file_hash.len(), 64);
    }

    #[test]
    fn test_source_provenance_from_embedded() {
        let data = b"embedded data";
        let provenance = SourceProvenance::from_embedded("test-table", data);

        assert_eq!(provenance.source_type, SourceType::Embedded);
        assert!(provenance.git.is_none());
        assert_eq!(provenance.file_hash.len(), 64);
    }

    #[test]
    fn test_source_provenance_from_generated() {
        let data = b"generated data";
        let provenance = SourceProvenance::from_generated("calculated", data);

        assert_eq!(provenance.source_type, SourceType::Generated);
        assert!(provenance.git.is_none());
        assert_eq!(provenance.file_hash.len(), 64);
    }

    #[test]
    fn test_git_provenance_extraction() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create a test git repository
        let repo = Repository::init(&repo_dir).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test User").unwrap();
        config.set_str("user.email", "test@example.com").unwrap();

        let test_file = repo_dir.join("mortality.csv");
        fs::write(&test_file, "age,qx\n30,0.001").unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new("mortality.csv")).unwrap();
        index.write().unwrap();

        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = repo.signature().unwrap();
        let commit_oid = repo
            .commit(
                Some("HEAD"),
                &sig,
                &sig,
                "Add mortality table\n\nDetailed description here.",
                &tree,
                &[],
            )
            .unwrap();

        let commit_sha = commit_oid.to_string();

        // Extract provenance
        let git_prov = GitProvenance::extract(&repo_dir, &commit_sha, "mortality.csv").unwrap();

        assert_eq!(git_prov.commit, commit_sha);
        assert_eq!(git_prov.file_path, "mortality.csv");
        assert_eq!(git_prov.commit_author, "Test User <test@example.com>");
        assert_eq!(git_prov.commit_subject, "Add mortality table");
    }

    #[test]
    fn test_source_provenance_from_git() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create git repository
        let repo = Repository::init(&repo_dir).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Test User").unwrap();
        config.set_str("user.email", "test@example.com").unwrap();

        let test_file = repo_dir.join("data.txt");
        fs::write(&test_file, "test data").unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new("data.txt")).unwrap();
        index.write().unwrap();

        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = repo.signature().unwrap();
        let commit_oid = repo
            .commit(Some("HEAD"), &sig, &sig, "Initial commit", &tree, &[])
            .unwrap();

        let commit_sha = commit_oid.to_string();

        // Create provenance
        let provenance =
            SourceProvenance::from_git(&repo_dir, &commit_sha, "data.txt", &test_file).unwrap();

        assert_eq!(provenance.source_type, SourceType::Git);
        assert!(provenance.git.is_some());

        let git_prov = provenance.git.unwrap();
        assert_eq!(git_prov.commit, commit_sha);
        assert_eq!(git_prov.file_path, "data.txt");
    }

    #[test]
    fn test_provenance_fingerprint() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.txt");
        fs::write(&file_path, b"test content").unwrap();

        let prov1 = SourceProvenance::from_file(&file_path).unwrap();
        let prov2 = SourceProvenance::from_file(&file_path).unwrap();

        // Fingerprints should be consistent (file hash is same)
        assert_eq!(prov1.file_hash, prov2.file_hash);

        // But loaded_at will differ, so fingerprint won't include timestamp
        let fp1 = prov1.fingerprint();
        let fp2 = prov2.fingerprint();
        assert_eq!(fp1, fp2);
    }

    #[test]
    fn test_provenance_short_description() {
        let data = b"test";
        let prov_fs = SourceProvenance::from_embedded("test", data);
        let desc = prov_fs.short_description();
        assert!(desc.starts_with("embedded:"));
        assert_eq!(desc.len(), 17); // "embedded:" + 8 hex chars
    }

    #[test]
    fn test_provenance_audit_report() {
        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.txt");
        fs::write(&file_path, b"test content").unwrap();

        let provenance = SourceProvenance::from_file(&file_path).unwrap();
        let report = provenance.audit_report();

        assert!(report.contains("Source Type: Filesystem"));
        assert!(report.contains("File Hash (SHA-256):"));
        assert!(report.contains("Loaded At:"));
    }

    #[test]
    fn test_git_provenance_audit_report() {
        let temp_dir = TempDir::new().unwrap();
        let repo_dir = temp_dir.path().join("test-repo");
        fs::create_dir(&repo_dir).unwrap();

        // Create git repository
        let repo = Repository::init(&repo_dir).unwrap();
        let mut config = repo.config().unwrap();
        config.set_str("user.name", "Jane Doe").unwrap();
        config.set_str("user.email", "jane@example.com").unwrap();

        let test_file = repo_dir.join("data.txt");
        fs::write(&test_file, "important data").unwrap();

        let mut index = repo.index().unwrap();
        index.add_path(Path::new("data.txt")).unwrap();
        index.write().unwrap();

        let tree_oid = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_oid).unwrap();
        let sig = repo.signature().unwrap();
        let commit_oid = repo
            .commit(Some("HEAD"), &sig, &sig, "Add important data", &tree, &[])
            .unwrap();

        let commit_sha = commit_oid.to_string();

        let provenance =
            SourceProvenance::from_git(&repo_dir, &commit_sha, "data.txt", &test_file).unwrap();

        let report = provenance.audit_report();

        assert!(report.contains("Source Type: Git"));
        assert!(report.contains("Git Metadata:"));
        assert!(report.contains("Commit:"));
        assert!(report.contains("Jane Doe <jane@example.com>"));
        assert!(report.contains("Add important data"));
    }
}
