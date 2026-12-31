//! Git-specific error types for source provenance tracking.

use std::path::PathBuf;
use thiserror::Error;

/// Errors that can occur during git source provenance operations.
#[derive(Error, Debug)]
pub enum GitError {
    /// Git repository error from libgit2
    #[error("Git repository error: {0}")]
    Repository(#[from] git2::Error),

    /// Invalid commit SHA format
    #[error("Invalid commit SHA: {sha}. Must be a full 40-character hexadecimal string")]
    InvalidCommitSha { sha: String },

    /// Repository not found at the specified path
    #[error("Repository not found at path: {path}")]
    RepositoryNotFound { path: PathBuf },

    /// Commit not found in the repository
    #[error("Commit {sha} not found in repository at {path}")]
    CommitNotFound { sha: String, path: PathBuf },

    /// Cache directory operation failed
    #[error("Cache directory error at {path}: {message}")]
    CacheError { path: PathBuf, message: String },

    /// I/O error during cache operations
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization/deserialization error
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Invalid git:// path format
    #[error("Invalid git path: {path}. Expected format: git://<repo-name>/<file-path>")]
    InvalidGitPath { path: String },

    /// Repository name not found in configuration
    #[error("Repository '{name}' not found in configuration")]
    RepositoryNotConfigured { name: String },

    /// Home directory could not be determined
    #[error("Could not determine home directory")]
    HomeDirectoryNotFound,

    /// Checkout failed
    #[error("Failed to checkout commit {sha} in repository {repo}: {message}")]
    CheckoutFailed {
        repo: String,
        sha: String,
        message: String,
    },
}

/// Result type for git operations
pub type GitResult<T> = Result<T, GitError>;
