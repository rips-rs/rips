//! RIPS Data Management CLI
//!
//! Command-line tool for managing git-backed data sources, cache maintenance,
//! and data provenance verification.
//!
//! # Commands
//!
//! - `status`: Show status of all configured git-backed data sources
//! - `refresh`: Refresh git repository checkouts
//! - `clean`: Clean cached data
//! - `validate`: Validate configuration and data paths
//! - `provenance`: Show provenance information for a specific path
//!
//! # Usage
//!
//! ```bash
//! # Show status of all data sources
//! rips-data status
//!
//! # Refresh a specific repository
//! rips-data refresh mortality-tables
//!
//! # Refresh all repositories
//! rips-data refresh --all
//!
//! # Clean cache for a repository
//! rips-data clean mortality-tables
//!
//! # Clean all caches
//! rips-data clean --all
//!
//! # Validate configuration
//! rips-data validate
//!
//! # Show provenance for a git:// path
//! rips-data provenance git://mortality-tables/SOA/2015VBT.csv
//! ```

use actuarial_math::config::load_data_paths;
use actuarial_math::git::{CacheManager, GitError};
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};
use std::process;

#[derive(Parser)]
#[command(name = "rips-data")]
#[command(about = "RIPS Data Management CLI - Manage git-backed data sources and caches", long_about = None)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Show status of all git-backed data sources
    Status,

    /// Refresh git repository checkouts
    Refresh {
        /// Repository name to refresh (omit to use --all)
        repo: Option<String>,

        /// Refresh all repositories
        #[arg(short, long)]
        all: bool,
    },

    /// Clean cached data
    Clean {
        /// Repository name to clean (omit to use --all)
        repo: Option<String>,

        /// Clean all cached repositories
        #[arg(short, long)]
        all: bool,
    },

    /// Validate configuration and show summary
    Validate,

    /// Show provenance information for a git:// path
    Provenance {
        /// Git path (e.g., git://mortality-tables/SOA/2015VBT.csv)
        path: String,
    },
}

fn main() {
    let cli = Cli::parse();

    let result = match cli.command {
        Commands::Status => cmd_status(),
        Commands::Refresh { repo, all } => cmd_refresh(repo, all),
        Commands::Clean { repo, all } => cmd_clean(repo, all),
        Commands::Validate => match cmd_validate() {
            Ok(true) => Ok(()),
            Ok(false) => process::exit(1),
            Err(e) => Err(e),
        },
        Commands::Provenance { path } => cmd_provenance(path),
    };

    if let Err(e) = result {
        eprintln!("Error: {}", e);
        process::exit(1);
    }
}

fn cmd_status() -> Result<(), GitError> {
    print_header("GIT-BACKED DATA SOURCES STATUS");

    let paths = load_data_paths()?;

    if let Some(manager) = paths.git_manager() {
        let configs = manager.configs();

        if configs.is_empty() {
            println!("No git-backed data sources configured.");
            println!();
            println!("Configure repositories in .rips-local.toml:");
            println!();
            println!("  [data.git_repos]");
            println!("  mortality = {{ path = \"/path/to/repo.git\", commit = \"abc123...\" }}");
            return Ok(());
        }

        println!("Repository Status:");
        println!();

        for config in configs.all() {
            print_repo_status(&config.name, &config.path, &config.commit_sha, manager)?;
        }

        // Summary
        println!("─────────────────────────────────────────────────────────────────");
        println!("Total repositories: {}", configs.len());
        println!();
    } else {
        println!("No git-backed data sources configured.");
        println!();
        println!("To use git-backed data sources, add git_repos to .rips-local.toml:");
        println!();
        println!("  [data.git_repos]");
        println!("  mortality = {{ path = \"/path/to/repo.git\", commit = \"abc123...\" }}");
        println!();
    }

    Ok(())
}

fn print_repo_status(
    name: &str,
    repo_path: &Path,
    commit_sha: &str,
    manager: &actuarial_math::git::GitSourceManager,
) -> Result<(), GitError> {
    let cache_dir = manager.cache_dir(name);
    let cache_exists = cache_dir.exists();

    println!("  Repository: {}", name);
    println!("    Path:       {}", repo_path.display());
    println!(
        "    Commit:     {} ({})",
        commit_sha.get(..8).unwrap_or(commit_sha),
        commit_sha.get(8..).unwrap_or("")
    );

    if cache_exists {
        // Check if cache is valid
        let cache_manager = CacheManager::new()?;
        let is_valid = cache_manager.is_cache_valid(name, commit_sha)?;

        if is_valid {
            // Get file count and size
            let (file_count, total_bytes) = count_files_in_dir(&cache_dir);

            println!("    Cache:      Valid");
            println!(
                "                {} files ({})",
                file_count,
                format_bytes(total_bytes)
            );
            println!("                {}", cache_dir.display());
        } else {
            println!("    Cache:      STALE (commit mismatch)");
            println!("                {}", cache_dir.display());
            println!("                Run 'rips-data refresh {}' to update", name);
        }
    } else {
        println!("    Cache:      Not checked out");
        println!(
            "                Run 'rips-data refresh {}' to checkout",
            name
        );
    }

    println!();

    Ok(())
}

fn count_files_in_dir(dir: &PathBuf) -> (usize, u64) {
    let mut file_count = 0;
    let mut total_bytes = 0u64;

    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Ok(metadata) = entry.metadata() {
                if metadata.is_file() && entry.file_name() != ".rips-meta.json" {
                    file_count += 1;
                    total_bytes += metadata.len();
                } else if metadata.is_dir() {
                    let (sub_count, sub_bytes) = count_files_in_dir(&entry.path());
                    file_count += sub_count;
                    total_bytes += sub_bytes;
                }
            }
        }
    }

    (file_count, total_bytes)
}

fn cmd_refresh(repo: Option<String>, all: bool) -> Result<(), GitError> {
    if !all && repo.is_none() {
        eprintln!("Error: Must specify either a repository name or --all");
        eprintln!();
        eprintln!("Usage:");
        eprintln!("  rips-data refresh <repo>");
        eprintln!("  rips-data refresh --all");
        process::exit(1);
    }

    print_header("REFRESHING GIT REPOSITORIES");

    let paths = load_data_paths()?;

    let manager = paths.git_manager().ok_or_else(|| GitError::CacheError {
        path: PathBuf::new(),
        message: "No git-backed data sources configured".to_string(),
    })?;

    if all {
        println!("Refreshing all repositories...");
        println!();

        for config in manager.configs().all() {
            refresh_repo(&config.name, manager)?;
        }

        println!("─────────────────────────────────────────────────────────────────");
        println!("All repositories refreshed successfully.");
    } else if let Some(repo_name) = repo {
        // Verify repo exists
        if manager.configs().get(&repo_name).is_none() {
            return Err(GitError::RepositoryNotConfigured { name: repo_name });
        }

        refresh_repo(&repo_name, manager)?;
        println!("Repository '{}' refreshed successfully.", repo_name);
    }

    println!();
    Ok(())
}

fn refresh_repo(
    repo_name: &str,
    manager: &actuarial_math::git::GitSourceManager,
) -> Result<(), GitError> {
    let config =
        manager
            .configs()
            .get(repo_name)
            .ok_or_else(|| GitError::RepositoryNotConfigured {
                name: repo_name.to_string(),
            })?;

    println!("  [{}]", repo_name);
    println!(
        "    Checking out commit {}...",
        config.commit_sha.get(..8).unwrap_or(&config.commit_sha)
    );

    // Force re-checkout by cleaning cache first
    let cache_manager = CacheManager::new()?;
    cache_manager.remove_cache(repo_name)?;

    // Checkout only the target repository so `--all` is O(N) instead of O(N^2)
    // and single-repo refresh does not touch unrelated repositories.
    manager.ensure_checkout_by_name(repo_name)?;

    let cache_dir = manager.cache_dir(repo_name);
    let (file_count, total_bytes) = count_files_in_dir(&cache_dir);

    println!(
        "    Checked out {} files ({})",
        file_count,
        format_bytes(total_bytes)
    );
    println!();

    Ok(())
}

fn cmd_clean(repo: Option<String>, all: bool) -> Result<(), GitError> {
    if !all && repo.is_none() {
        eprintln!("Error: Must specify either a repository name or --all");
        eprintln!();
        eprintln!("Usage:");
        eprintln!("  rips-data clean <repo>");
        eprintln!("  rips-data clean --all");
        process::exit(1);
    }

    print_header("CLEANING GIT CACHES");

    let cache_manager = CacheManager::new()?;

    if all {
        println!("Cleaning all repository caches...");
        println!();

        let cache_base = cache_manager.base_dir();

        if cache_base.exists()
            && let Ok(entries) = std::fs::read_dir(cache_base)
        {
            for entry in entries.flatten() {
                if entry.metadata().map(|m| m.is_dir()).unwrap_or(false) {
                    let repo_name = entry.file_name().to_string_lossy().to_string();
                    clean_repo_cache(&repo_name, &cache_manager)?;
                }
            }
        }

        println!("─────────────────────────────────────────────────────────────────");
        println!("All caches cleaned.");
    } else if let Some(repo_name) = repo {
        clean_repo_cache(&repo_name, &cache_manager)?;
        println!("Cache for '{}' cleaned.", repo_name);
    }

    println!();
    Ok(())
}

fn clean_repo_cache(repo_name: &str, cache_manager: &CacheManager) -> Result<(), GitError> {
    let cache_dir = cache_manager.repo_cache_dir(repo_name);

    if cache_dir.exists() {
        let (file_count, total_bytes) = count_files_in_dir(&cache_dir);

        println!("  [{}]", repo_name);
        println!(
            "    Removing {} files ({})",
            file_count,
            format_bytes(total_bytes)
        );

        cache_manager.remove_cache(repo_name)?;
        println!("    Cleaned.");
    } else {
        println!("  [{}] - No cache exists", repo_name);
    }

    println!();
    Ok(())
}

fn cmd_validate() -> Result<bool, GitError> {
    print_header("CONFIGURATION VALIDATION");

    let paths = load_data_paths()?;

    // Validate all paths
    let report = paths.validate();

    // Print git repositories
    if !report.git_repos.is_empty() {
        println!("Git Repositories:");
        println!();

        for repo in &report.git_repos {
            let status = if repo.accessible && repo.error.is_none() {
                "OK"
            } else {
                "ERROR"
            };

            println!("  [{}] {}", status, repo.name);
            println!("      Path:   {}", repo.path.display());
            println!(
                "      Commit: {}",
                repo.commit_sha.get(..8).unwrap_or(&repo.commit_sha)
            );

            if let Some(ref error) = repo.error {
                println!("      Error:  {}", error);
            }

            if repo.cache_exists {
                let cache_manager = CacheManager::new()?;
                let cache_dir = cache_manager.repo_cache_dir(&repo.name);
                let (file_count, total_bytes) = count_files_in_dir(&cache_dir);
                println!(
                    "      Cache:  {} files ({})",
                    file_count,
                    format_bytes(total_bytes)
                );
            } else {
                println!("      Cache:  Not checked out");
            }

            println!();
        }
    }

    // Print filesystem paths
    if !report.valid.is_empty() {
        println!("Data Paths (Valid):");
        println!();

        for path in &report.valid {
            let git_marker = if path.is_git_path { " [git]" } else { "" };
            let file_count = path.file_count.unwrap_or(0);
            let total_bytes = path.total_bytes.unwrap_or(0);

            println!("  [OK] {}{}", path.name, git_marker);
            println!(
                "       {} files ({})",
                file_count,
                format_bytes(total_bytes)
            );
            println!("       {}", path.path.display());
            println!();
        }
    }

    if !report.missing.is_empty() {
        println!("Data Paths (Missing):");
        println!();

        for path in &report.missing {
            let git_marker = if path.is_git_path { " [git]" } else { "" };
            println!("  [MISSING] {}{}", path.name, git_marker);
            println!("            {}", path.path.display());
            println!();
        }
    }

    if !report.errors.is_empty() {
        println!("Data Paths (Errors):");
        println!();

        for path in &report.errors {
            let git_marker = if path.is_git_path { " [git]" } else { "" };
            let error = path.error.as_deref().unwrap_or("Unknown error");

            println!("  [ERROR] {}{}", path.name, git_marker);
            println!("          {}", error);
            println!("          {}", path.path.display());
            println!();
        }
    }

    // Summary
    println!("─────────────────────────────────────────────────────────────────");

    if report.is_valid() {
        println!("STATUS: All configured paths are valid");
    } else {
        println!("STATUS: Configuration has issues");

        if !report.missing.is_empty() {
            println!("  - {} missing paths", report.missing.len());
        }
        if !report.errors.is_empty() {
            println!("  - {} paths with errors", report.errors.len());
        }
        if !report.git_repos_valid() {
            println!("  - Git repository issues detected");
        }
    }

    println!("  - {} valid paths", report.valid.len());
    println!("  - {} total files", report.total_files());
    println!("  - {} total size", format_bytes(report.total_bytes()));
    println!();

    Ok(report.is_valid())
}

fn cmd_provenance(git_path: String) -> Result<(), GitError> {
    print_header("SOURCE PROVENANCE");

    println!("Path: {}", git_path);
    println!();

    let paths = load_data_paths()?;

    // Ensure checkouts
    paths.ensure_git_checkouts()?;

    // Get manager
    let manager = paths.git_manager().ok_or_else(|| GitError::CacheError {
        path: PathBuf::new(),
        message: "No git-backed data sources configured".to_string(),
    })?;

    // Get provenance
    let provenance = manager.get_provenance(&git_path)?;

    // Display provenance
    println!("Source Type:      {:?}", provenance.source_type);
    println!("File Hash:        {}", provenance.file_hash);
    println!("Loaded At:        {}", provenance.loaded_at);
    println!();

    if let Some(ref git) = provenance.git {
        println!("Git Metadata:");
        println!("  Repository:     {}", git.repo_path);
        println!("  Commit SHA:     {}", git.commit);
        println!("  File Path:      {}", git.file_path);
        println!("  Commit Time:    {}", git.commit_timestamp);
        println!("  Author:         {}", git.commit_author);
        println!("  Subject:        {}", git.commit_subject);
        println!();
    }

    // Fingerprint
    println!("Fingerprint:      {}", provenance.fingerprint());
    println!();

    // Resolved path
    let resolved = manager.resolve_path(&git_path)?;
    println!("Resolved Path:    {}", resolved.display());

    if resolved.exists()
        && let Ok(metadata) = std::fs::metadata(&resolved)
    {
        println!("File Size:        {}", format_bytes(metadata.len()));
    }

    println!();

    Ok(())
}

fn print_header(title: &str) {
    let line = "═".repeat(66);
    println!("╔{}╗", line);
    println!("║ {:<64} ║", title);
    println!("╚{}╝", line);
    println!();
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use actuarial_math::config::{DataConfigRaw, DataPaths};
    use std::collections::HashMap;

    #[test]
    fn validate_report_marks_missing_required_paths_invalid() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DataConfigRaw {
            data_dir: Some(dir.path().to_string_lossy().to_string()),
            paths: HashMap::from([("mortality".to_string(), "nonexistent-mortality".to_string())]),
            ..Default::default()
        };
        let paths = DataPaths::from_config(&cfg).unwrap();
        let report = paths.validate();
        assert!(
            !report.is_valid(),
            "missing configured paths must make validate report invalid so rips-data exits non-zero"
        );
    }
}
