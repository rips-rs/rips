# Git Source Provenance Specification

**Status:** Draft
**Author:** RIPS Development Team
**Date:** 2026-01-24
**Version:** 0.1.0

## 1. Overview

### 1.1 Purpose

This specification defines the integration of local/internal git repositories as data sources for actuarial tables, with full source provenance tracking integrated into the existing table lineage system.

### 1.2 Goals

1. **Version Control**: Pin actuarial assumptions to immutable git commits
2. **Audit Trail**: Complete chain of custody from source file to computed result
3. **Reproducibility**: Guarantee identical projections given the same commit reference
4. **Simplicity**: Leverage existing infrastructure (NAS, internal git servers)

### 1.3 Non-Goals

- External git hosting (GitHub, GitLab) authentication
- Automatic updates or branch tracking
- Git LFS support
- Sparse checkout
- GPG signature verification (internal trust model assumed)

### 1.4 Design Principles

- **Local-first**: Repositories accessed via filesystem or internal network
- **Immutable references**: Commit SHAs only, no mutable refs (branches/tags)
- **Sync-first**: Git operations are synchronous, performed once at startup or on explicit refresh
- **Fail-safe**: Missing or invalid repos prevent startup with clear error messages

---

## 2. Configuration

### 2.1 TOML Schema

```toml
[data]
# Existing root directory for non-git paths
data_dir = "/path/to/data"

# Git repository definitions
[data.git_repos]

# Local bare repository on NAS
assumptions_2024q1 = {
    path = "/path/to/git-repos/actuarial-assumptions.git",
    commit = "a1b2c3d4e5f6789012345678901234567890abcd"
}

# Internal git server (accessed via filesystem mount)
corporate_tables = {
    path = "/mnt/git/corporate/mortality-tables.git",
    commit = "fedcba9876543210fedcba9876543210fedcba98"
}

# Paths referencing git repositories
[data.paths]
soa_tables = "git://assumptions_2024q1/mortality/soa"
company_mort = "git://assumptions_2024q1/mortality/company"
lapse_base = "git://assumptions_2024q1/lapse/base"
corporate_experience = "git://corporate_tables/experience/2024"

# Non-git paths continue to work unchanged
local_scratch = "/tmp/scratch-tables"
```

### 2.2 Git Repository Configuration Fields

| Field | Type | Required | Description |
|-------|------|----------|-------------|
| `path` | String | Yes | Filesystem path to git repository (bare or working copy) |
| `commit` | String | Yes | Full 40-character SHA-1 commit hash |
| `cache_dir` | String | No | Override cache location (default: `~/.rips/git-cache/{repo_name}`) |

### 2.3 Path Resolution

Paths prefixed with `git://` are resolved as follows:

```
git://repo_name/subpath
       │         │
       │         └── Path within repository working tree
       └── Key from [data.git_repos] section
```

**Resolution Steps:**
1. Parse `repo_name` from path prefix
2. Look up repository config in `[data.git_repos]`
3. Ensure repository is checked out at specified commit (in cache)
4. Return filesystem path: `{cache_dir}/{subpath}`

### 2.4 Validation Rules

- `path` must be an existing git repository (bare or with `.git` directory)
- `commit` must be exactly 40 hexadecimal characters
- `commit` must exist in the repository
- Referenced subpaths must exist in the checked-out commit

---

## 3. Git Operations

### 3.1 Cache Management

**Cache Location:**
```
~/.rips/git-cache/
├── assumptions_2024q1/
│   ├── .rips-meta.json       # Metadata about cached checkout
│   └── ... (checked out files)
└── corporate_tables/
    ├── .rips-meta.json
    └── ...
```

**Metadata File (`.rips-meta.json`):**
```json
{
    "repo_path": "/path/to/git-repos/actuarial-assumptions.git",
    "commit": "a1b2c3d4e5f6789012345678901234567890abcd",
    "checked_out_at": "2024-01-15T10:30:00Z",
    "rips_version": "0.1.0"
}
```

### 3.2 Checkout Process

```
┌─────────────────────────────────────────────────────────────────┐
│                     On Application Startup                       │
└─────────────────────────────────────────────────────────────────┘
                              │
                              ▼
              ┌───────────────────────────────┐
              │  For each git repo in config  │
              └───────────────────────────────┘
                              │
                              ▼
              ┌───────────────────────────────┐
              │  Cache directory exists?      │
              └───────────────────────────────┘
                     │              │
                    Yes             No
                     │              │
                     ▼              ▼
        ┌─────────────────┐  ┌─────────────────┐
        │ Read .rips-meta │  │ Create cache    │
        │ Check commit    │  │ directory       │
        └─────────────────┘  └─────────────────┘
                     │              │
                     ▼              │
        ┌─────────────────┐        │
        │ Commit matches? │        │
        └─────────────────┘        │
              │        │           │
             Yes       No          │
              │        │           │
              ▼        ▼           ▼
        ┌──────┐  ┌─────────────────────┐
        │ Done │  │ Checkout specified  │
        └──────┘  │ commit to cache     │
                  └─────────────────────┘
                              │
                              ▼
                  ┌─────────────────────┐
                  │ Verify checkout     │
                  │ Write .rips-meta    │
                  └─────────────────────┘
```

### 3.3 Git Operations API

```rust
/// Manages git repository checkouts for data sourcing
pub struct GitSourceManager {
    cache_root: PathBuf,
    repos: HashMap<String, GitRepoConfig>,
}

impl GitSourceManager {
    /// Create manager from configuration
    pub fn from_config(config: &DataConfigRaw) -> Result<Self, GitSourceError>;

    /// Ensure all repositories are checked out at their specified commits
    /// Called once at application startup
    pub fn ensure_all_checkouts(&self) -> Result<CheckoutReport, GitSourceError>;

    /// Resolve a git:// path to a filesystem path
    pub fn resolve_path(&self, git_path: &str) -> Result<PathBuf, GitSourceError>;

    /// Get source provenance for a file within a git repo
    pub fn get_provenance(&self, git_path: &str) -> Result<SourceProvenance, GitSourceError>;

    /// Force refresh a specific repository (re-checkout from source)
    pub fn refresh_repo(&self, repo_name: &str) -> Result<(), GitSourceError>;

    /// Clean cache for a specific repository
    pub fn clean_cache(&self, repo_name: &str) -> Result<(), GitSourceError>;
}
```

### 3.4 Error Handling

| Error | Behavior | User Message |
|-------|----------|--------------|
| Repo path not found | Startup fails | "Git repository not found: {path}" |
| Commit not in repo | Startup fails | "Commit {sha} not found in repository {path}" |
| Checkout fails | Startup fails | "Failed to checkout commit {sha}: {reason}" |
| Cache write fails | Startup fails | "Cannot write to cache directory: {path}" |
| Subpath not found | Path resolution fails | "Path '{subpath}' does not exist at commit {sha}" |

---

## 4. Source Provenance

### 4.1 Data Structures

```rust
/// Provenance information for data sourced from a git repository
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceProvenance {
    /// Type of source (Git, Filesystem, Embedded, etc.)
    pub source_type: SourceType,

    /// Git-specific provenance (present when source_type == Git)
    pub git: Option<GitProvenance>,

    /// SHA-256 hash of the raw file content
    pub file_hash: String,

    /// Timestamp when the file was loaded
    pub loaded_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GitProvenance {
    /// Path to the source repository
    pub repo_path: String,

    /// Commit SHA (40 hex characters)
    pub commit: String,

    /// Path within the repository
    pub file_path: String,

    /// Commit timestamp (from git metadata)
    pub commit_timestamp: DateTime<Utc>,

    /// Commit author (from git metadata)
    pub commit_author: String,

    /// Commit message (first line)
    pub commit_subject: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SourceType {
    /// File from git repository
    Git,
    /// File from local filesystem (non-git)
    Filesystem,
    /// Embedded/hardcoded data
    Embedded,
    /// Programmatically generated
    Generated,
}
```

### 4.2 Integration with TableLineage

Extend the existing `TableLineageBuilder` to capture source provenance:

```rust
impl TableLineageBuilder {
    /// Set the source provenance for the base table
    pub fn source_provenance(mut self, provenance: SourceProvenance) -> Self {
        self.source_provenance = Some(provenance);
        self
    }

    // ... existing methods ...
}

impl TableLineage {
    /// Get the source provenance if available
    pub fn source_provenance(&self) -> Option<&SourceProvenance> {
        self.source_provenance.as_ref()
    }

    /// Compute fingerprint including source provenance
    ///
    /// The fingerprint is a SHA-256 hash of:
    /// 1. Source provenance (repo, commit, file hash)
    /// 2. All adjustments applied
    /// 3. Adjustment order
    /// 4. Final computed values
    pub fn fingerprint(&self) -> String {
        let mut hasher = Sha256::new();

        // Include source provenance in fingerprint
        if let Some(prov) = &self.source_provenance {
            hasher.update(prov.source_type.as_str().as_bytes());
            if let Some(git) = &prov.git {
                hasher.update(git.repo_path.as_bytes());
                hasher.update(git.commit.as_bytes());
                hasher.update(git.file_path.as_bytes());
            }
            hasher.update(prov.file_hash.as_bytes());
        }

        // Include adjustments (existing logic)
        for adj in &self.adjustments {
            hasher.update(adj.fingerprint().as_bytes());
        }

        // Include adjustment order
        hasher.update(self.adjustment_order.as_str().as_bytes());

        hex::encode(hasher.finalize())
    }
}
```

### 4.3 Usage Example

```rust
use actuarial_math::config::load_data_paths;
use actuarial_math::mortality::load_mortality_table_from_csv;
use actuarial_math::common::lineage::TableLineageBuilder;

fn load_mortality_table(table_name: &str) -> Result<PrecomputedMortalityTable, Error> {
    let paths = load_data_paths();

    // Get path and provenance for git-sourced file
    let mortality_path = paths.get("mortality_tables")
        .ok_or_else(|| Error::ConfigMissing("mortality_tables"))?;

    let file_path = mortality_path.join(format!("{}.csv", table_name));

    // Get provenance (automatically detected for git:// paths)
    let provenance = paths.get_provenance(&file_path)?;

    // Parse the table
    let table = load_mortality_table_from_csv(&file_path)?;
    let base_table = soa_data.to_mortality_table()?;

    // Build lineage with provenance
    let lineage = TableLineageBuilder::new(format!("SOA_{}", table_id))
        .source_provenance(provenance)
        .base(&base_table)
        .add_multiplicative(company_experience_adjustment)
        .adjustment_order(AdjustmentOrder::MultiplicativeFirst)
        .build();

    // Create precomputed table with lineage
    let table = PrecomputedMortalityTable::from_base_and_adjustments_with_lineage(
        &base_table,
        &adjustments,
        lineage,
    )?;

    // Fingerprint now includes full provenance chain
    println!("Table fingerprint: {}", table.lineage().fingerprint());

    Ok(table)
}
```

### 4.4 Audit Report Format

```rust
impl TableLineage {
    /// Generate human-readable audit report
    pub fn audit_report(&self) -> String {
        let mut report = String::new();

        writeln!(report, "Table: {}", self.name);
        writeln!(report, "Fingerprint: {}", self.fingerprint());
        writeln!(report, "");

        if let Some(prov) = &self.source_provenance {
            writeln!(report, "Source:");
            match prov.source_type {
                SourceType::Git => {
                    let git = prov.git.as_ref().unwrap();
                    writeln!(report, "  Repository: {}", git.repo_path);
                    writeln!(report, "  Commit: {}", git.commit);
                    writeln!(report, "  File: {}", git.file_path);
                    writeln!(report, "  Commit Date: {}", git.commit_timestamp);
                    writeln!(report, "  Commit Author: {}", git.commit_author);
                    writeln!(report, "  Commit Subject: {}", git.commit_subject);
                }
                SourceType::Filesystem => {
                    writeln!(report, "  Type: Local Filesystem");
                }
                // ...
            }
            writeln!(report, "  File Hash: {}", prov.file_hash);
            writeln!(report, "  Loaded At: {}", prov.loaded_at);
        }

        writeln!(report, "");
        writeln!(report, "Adjustments:");
        for (i, adj) in self.adjustments.iter().enumerate() {
            writeln!(report, "  {}. {}", i + 1, adj.description());
        }
        writeln!(report, "Adjustment Order: {:?}", self.adjustment_order);

        report
    }
}
```

**Example Output:**
```
Table: SOA_3292
Fingerprint: 7c9e4f8a2b1d3e5f...

Source:
  Repository: /path/to/git-repos/actuarial-assumptions.git
  Commit: a1b2c3d4e5f6789012345678901234567890abcd
  File: mortality/soa/t3292.csv
  Commit Date: 2024-01-10T14:30:00Z
  Commit Author: Jane Actuary <jane@company.com>
  Commit Subject: Update 2024 VBT tables per SOA release
  File Hash: 8f3a2b4c5d6e7f8a...
  Loaded At: 2024-01-15T10:30:00Z

Adjustments:
  1. Company Experience Factor: 0.85 (multiplicative)
  2. Margin: 0.02 (additive)
Adjustment Order: MultiplicativeFirst
```

---

## 5. File Verification

### 5.1 Hash Computation

All files loaded from git sources have their SHA-256 hash computed and stored in provenance:

```rust
fn compute_file_hash(path: &Path) -> Result<String, Error> {
    let content = fs::read(path)?;
    let hash = Sha256::digest(&content);
    Ok(hex::encode(hash))
}
```

### 5.2 Verification Modes

| Mode | Behavior | Use Case |
|------|----------|----------|
| `compute` (default) | Compute and store hash | Normal operation |
| `verify` | Compute and compare to expected | Production validation |
| `strict` | Fail if hash doesn't match config | Audit/compliance runs |

**Config for strict mode:**
```toml
[data.git_repos.assumptions_2024q1]
path = "/path/to/git-repos/assumptions.git"
commit = "a1b2c3d4..."

# Optional: Expected file hashes for critical files
[data.git_repos.assumptions_2024q1.expected_hashes]
"mortality/soa/t3292.csv" = "8f3a2b4c5d6e7f8a..."
"mortality/company/experience_2024.csv" = "1a2b3c4d5e6f7a8b..."
```

---

## 6. CLI Commands

### 6.1 Command Structure

```bash
# Show status of all git-backed data sources
rips-data status

# Refresh a specific repository (re-fetch and checkout)
rips-data refresh <repo_name>

# Refresh all repositories
rips-data refresh --all

# Clean cache for a repository
rips-data clean <repo_name>

# Clean all cached checkouts
rips-data clean --all

# Validate configuration and show provenance
rips-data validate

# Show detailed provenance for a specific path
rips-data provenance git://repo_name/path/to/file.csv
```

### 6.2 Status Output Example

```
$ rips-data status

Git Data Sources:
─────────────────────────────────────────────────────────────────────

assumptions_2024q1:
  Repository: /path/to/git-repos/actuarial-assumptions.git
  Commit:     a1b2c3d4e5f6789012345678901234567890abcd
  Status:     [OK] Cached and verified
  Cache:      ~/.rips/git-cache/assumptions_2024q1/
  Paths:      3 (soa_tables, company_mort, lapse_base)
  Files:      247 files, 12.3 MB

corporate_tables:
  Repository: /mnt/git/corporate/mortality-tables.git
  Commit:     fedcba9876543210fedcba9876543210fedcba98
  Status:     [STALE] Cache exists but commit differs
  Cached:     fedcba9876543210... (config wants: fedcba9876...)
  Action:     Run 'rips-data refresh corporate_tables'

Summary: 1 OK, 1 needs refresh
```

---

## 7. Security Considerations

### 7.1 Trust Model

This specification assumes an **internal trust model**:

- Git repositories are on trusted infrastructure (NAS, internal servers)
- Access control is handled at the filesystem/network level
- No external network connections required
- No authentication credentials stored in config

### 7.2 Security Controls

| Control | Implementation |
|---------|----------------|
| Path traversal prevention | Canonicalize all paths, verify within cache |
| File type validation | Apply existing `PathSecurityConfig` to cached files |
| File size limits | Apply existing 100MB limit per file |
| Cache isolation | Each repo in separate directory with 0700 permissions |
| Commit verification | Only accept full 40-char SHA, verify exists in repo |

### 7.3 Cache Directory Permissions

```rust
fn create_cache_directory(path: &Path) -> Result<(), Error> {
    fs::create_dir_all(path)?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o700);
        fs::set_permissions(path, perms)?;
    }

    Ok(())
}
```

---

## 8. Implementation Plan

### Phase 1: Core Git Infrastructure (2 weeks)

**Tasks:**
- [ ] Add `git2` dependency to `actuarial-math/Cargo.toml`
- [ ] Create `actuarial-math/src/git/mod.rs` module structure
- [ ] Implement `GitRepoConfig` configuration parsing
- [ ] Implement `GitSourceManager::ensure_all_checkouts()`
- [ ] Implement cache directory management
- [ ] Write `.rips-meta.json` metadata files
- [ ] Unit tests with temporary git repositories

**Deliverables:**
- Git checkout functionality working
- Cache management operational
- Tests passing

### Phase 2: Configuration Integration (1-2 weeks)

**Tasks:**
- [ ] Extend `DataConfigRaw` to parse `[data.git_repos]`
- [ ] Implement `git://` path prefix resolution in `DataPaths`
- [ ] Update `DataPaths::get()` to resolve git paths
- [ ] Update `DataPaths::validate()` to check git repos
- [ ] Maintain backward compatibility for non-git paths
- [ ] Integration tests with mixed git/filesystem paths

**Deliverables:**
- Configuration fully integrated
- Existing paths continue to work
- Git paths resolve correctly

### Phase 3: Source Provenance (1-2 weeks)

**Tasks:**
- [ ] Create `SourceProvenance` and `GitProvenance` types
- [ ] Implement file hash computation
- [ ] Extract commit metadata (author, date, subject) via git2
- [ ] Extend `TableLineageBuilder` with `.source_provenance()`
- [ ] Update `TableLineage::fingerprint()` to include provenance
- [ ] Implement `TableLineage::audit_report()`
- [ ] Unit tests for provenance tracking

**Deliverables:**
- Full provenance captured for git-sourced tables
- Fingerprint includes source information
- Audit reports generate correctly

### Phase 4: CLI & Documentation (1-2 weeks)

**Tasks:**
- [ ] Create `src/bin/rips-data.rs` CLI tool
- [ ] Implement `status`, `refresh`, `clean`, `validate` commands
- [ ] Implement `provenance` command
- [ ] Write user documentation
- [ ] Update `.rips-local.toml.example` with git examples
- [ ] Add troubleshooting guide
- [ ] End-to-end testing

**Deliverables:**
- CLI tool operational
- Documentation complete
- Feature ready for use

### Timeline Summary

| Phase | Duration | Cumulative |
|-------|----------|------------|
| Phase 1: Core Git | 2 weeks | 2 weeks |
| Phase 2: Config Integration | 1-2 weeks | 3-4 weeks |
| Phase 3: Source Provenance | 1-2 weeks | 4-6 weeks |
| Phase 4: CLI & Docs | 1-2 weeks | 5-8 weeks |

**Total Estimated Effort: 5-8 weeks**

---

## 9. Future Considerations

Features explicitly deferred for potential future implementation:

1. **External git hosting support** - GitHub, GitLab with authentication
2. **Branch tracking** - Auto-update when branch advances
3. **Tag references** - Mutable refs (lower priority than commit SHAs)
4. **GPG signature verification** - Cryptographic proof of authorship
5. **Sparse checkout** - Fetch only specific subdirectories
6. **Git LFS** - Large file storage support
7. **Remote refresh** - Pull from remote without local repo access

---

## 10. Appendix

### A. Dependencies

**New dependencies for `actuarial-math/Cargo.toml`:**

```toml
[dependencies]
git2 = "0.19"           # Git operations
sha2 = "0.10"           # SHA-256 hashing (may already be present)
hex = "0.4"             # Hex encoding for hashes
directories = "5.0"     # Cross-platform home directory (optional)
```

### B. File Structure

```
actuarial-math/
├── src/
│   ├── lib.rs                    # Add: pub mod git;
│   ├── config.rs                 # Extend: git_repos parsing
│   ├── git/
│   │   ├── mod.rs                # Module root
│   │   ├── manager.rs            # GitSourceManager
│   │   ├── cache.rs              # Cache directory operations
│   │   ├── provenance.rs         # SourceProvenance types
│   │   └── error.rs              # Git-specific errors
│   └── common/
│       └── lineage.rs            # Extend: source_provenance field
└── Cargo.toml                    # Add: git2 dependency

src/
└── bin/
    └── rips-data.rs              # CLI tool

docs/
├── specs/
│   └── git-source-provenance.md  # This specification
└── git-data-sources.md           # User documentation
```

### C. Example Test Repository Setup

For testing, create a bare git repository:

```bash
# Create test repo
mkdir -p /tmp/test-assumptions.git
cd /tmp/test-assumptions.git
git init --bare

# Create working copy, add files, push
cd /tmp
git clone test-assumptions.git test-assumptions-work
cd test-assumptions-work
mkdir -p mortality/soa
cp /path/to/t3292.csv mortality/soa/
git add .
git commit -m "Initial mortality tables"
git push origin main

# Note the commit SHA for testing
git rev-parse HEAD
```

---

## Revision History

| Version | Date | Author | Changes |
|---------|------|--------|---------|
| 0.1.0 | 2026-01-24 | RIPS Team | Initial draft |
