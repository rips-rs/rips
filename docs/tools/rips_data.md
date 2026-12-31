# rips-data CLI

Command-line tool for managing git-backed data sources, cache maintenance, and data provenance verification in RIPS.

## Quick Start

```bash
# Build the CLI
cargo build --release --bin rips-data

# Show status of all data sources
rips-data status

# Refresh all git repositories
rips-data refresh --all

# Validate configuration
rips-data validate
```

## Overview

The `rips-data` CLI provides comprehensive management of git-backed data sources, enabling:

- **Status monitoring**: View checkout status, cache validity, and file counts
- **Cache management**: Refresh or clean repository caches
- **Configuration validation**: Verify data paths and repository configurations
- **Provenance tracking**: Display complete source provenance for audit trails

## Commands

### `status`

Show status of all configured git-backed data sources.

```bash
rips-data status
```

**Output:**

```
╔══════════════════════════════════════════════════════════════════╗
║                GIT-BACKED DATA SOURCES STATUS                    ║
╚══════════════════════════════════════════════════════════════════╝

Repository Status:

  Repository: mortality_tables
    Path:       /repos/mortality-tables.git
    Commit:     a1b2c3d4 (e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0)
    Cache:      Valid
                228 files (4.61 MB)
                ~/.rips/git-cache/mortality_tables

  Repository: assumptions_2024q4
    Path:       /repos/assumptions.git
    Commit:     b2c3d4e5 (f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1)
    Cache:      Not checked out
                Run 'rips-data refresh assumptions_2024q4' to checkout

─────────────────────────────────────────────────────────────────
Total repositories: 2
```

**Information Displayed:**

- Repository name and source path
- Configured commit SHA (short and full)
- Cache validity status
- File counts and sizes
- Cache directory location
- Recommendations for stale or missing caches

### `refresh`

Refresh git repository checkouts.

**Refresh a specific repository:**

```bash
rips-data refresh mortality_tables
```

**Refresh all repositories:**

```bash
rips-data refresh --all
```

**Output:**

```
╔══════════════════════════════════════════════════════════════════╗
║                  REFRESHING GIT REPOSITORIES                     ║
╚══════════════════════════════════════════════════════════════════╝

Refreshing all repositories...

  [mortality_tables]
    Checking out commit a1b2c3d4...
    Checked out 228 files (4.61 MB)

  [assumptions_2024q4]
    Checking out commit b2c3d4e5...
    Checked out 42 files (1.23 MB)

─────────────────────────────────────────────────────────────────
All repositories refreshed successfully.
```

**Behavior:**

- Removes existing cache directory
- Performs fresh checkout at specified commit SHA
- Updates cache metadata
- Verifies file integrity

**Options:**

| Option | Description |
|--------|-------------|
| `<repo>` | Name of repository to refresh |
| `--all`, `-a` | Refresh all configured repositories |

### `clean`

Clean cached git repository data.

**Clean a specific repository:**

```bash
rips-data clean mortality_tables
```

**Clean all caches:**

```bash
rips-data clean --all
```

**Output:**

```
╔══════════════════════════════════════════════════════════════════╗
║                    CLEANING GIT CACHES                           ║
╚══════════════════════════════════════════════════════════════════╝

  [mortality_tables]
    Removing 228 files (4.61 MB)
    Cleaned.

─────────────────────────────────────────────────────────────────
Cache for 'mortality_tables' cleaned.
```

**Behavior:**

- Removes entire cache directory for the repository
- Frees disk space
- Does not affect source repository
- Next data access will require re-checkout

**Options:**

| Option | Description |
|--------|-------------|
| `<repo>` | Name of repository to clean |
| `--all`, `-a` | Clean all repository caches |

**Use Cases:**

- Free disk space by removing unused caches
- Force re-checkout to resolve corrupted cache
- Clean up after testing or development

### `validate`

Validate configuration and show comprehensive summary.

```bash
rips-data validate
```

**Output:**

```
╔══════════════════════════════════════════════════════════════════╗
║                  CONFIGURATION VALIDATION                        ║
╚══════════════════════════════════════════════════════════════════╝

Git Repositories:

  [OK] mortality_tables
      Path:   /repos/mortality-tables.git
      Commit: a1b2c3d4
      Cache:  228 files (4.61 MB)

  [ERROR] assumptions_invalid
      Path:   /repos/invalid.git
      Commit: b2c3d4e5
      Error:  Repository not found at path

Data Paths (Valid):

  [OK] soa_tables
       228 files (4.61 MB)
       /path/to/data/mortality/soa

  [OK] assumptions [git]
       42 files (1.23 MB)
       ~/.rips/git-cache/assumptions_2024q4/base

Data Paths (Missing):

  [MISSING] company_mort
            /path/to/data/mortality/company

─────────────────────────────────────────────────────────────────
STATUS: Configuration has issues
  - Git repository issues detected
  - 1 missing paths
  - 2 valid paths
  - 270 total files
  - 5.84 MB total size
```

**Information Displayed:**

- Git repository accessibility
- Commit SHA validity
- Cache status and file counts
- Filesystem path validity
- Git-backed vs. filesystem paths
- Overall configuration health

**Exit Codes:**

- `0`: All paths valid
- `1`: Configuration issues detected

### `provenance`

Show detailed provenance information for a git:// path.

```bash
rips-data provenance git://mortality_tables/SOA/2015VBT.csv
```

**Output:**

```
╔══════════════════════════════════════════════════════════════════╗
║                      SOURCE PROVENANCE                           ║
╚══════════════════════════════════════════════════════════════════╝

Path: git://mortality_tables/SOA/2015VBT.csv

Source Type:      Git
File Hash:        a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2e3f4...
Loaded At:        2026-01-24T10:30:00Z

Git Metadata:
  Repository:     /repos/mortality-tables.git
  Commit SHA:     a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0
  File Path:      SOA/2015VBT.csv
  Commit Time:    2024-12-15T14:22:00Z
  Author:         Jane Doe <jane@example.com>
  Subject:        Update 2015 VBT table with Q4 adjustments

Fingerprint:      b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d2...

Resolved Path:    ~/.rips/git-cache/mortality_tables/SOA/2015VBT.csv
File Size:        42.3 KB
```

**Information Displayed:**

- Source type (Git, Filesystem, Embedded, Generated)
- SHA-256 hash of file contents
- Load timestamp
- Git metadata:
  - Source repository path
  - Full commit SHA
  - File path within repository
  - Commit timestamp and author
  - Commit message
- Provenance fingerprint (for audit trails)
- Resolved filesystem path
- File size

**Use Cases:**

- Regulatory audit trails
- Debugging data issues
- Verifying data source integrity
- Documentation of calculation inputs

## Configuration

The `rips-data` CLI reads configuration from `.rips-local.toml`:

```toml
[data]
data_dir = "/path/to/data"

[data.paths]
# Filesystem paths
soa_tables = "mortality/soa"

# Git-backed paths
assumptions = "git://assumptions_2024q4/base"

[data.git_repos]
# Repository definitions
assumptions_2024q4 = { path = "/repos/assumptions.git", commit = "abc123..." }
mortality_tables = { path = "/repos/mortality.git", commit = "def456..." }
```

See [.rips-local.toml.example](../../.rips-local.toml.example) for complete configuration documentation.

## Cache Structure

Git repositories are checked out to `~/.rips/git-cache/`:

```
~/.rips/git-cache/
├── mortality_tables/
│   ├── .rips-meta.json      # Cache metadata
│   ├── SOA/
│   │   ├── 2015VBT.csv
│   │   └── ...
│   └── ...
└── assumptions_2024q4/
    ├── .rips-meta.json
    └── base/
        └── rates.csv
```

**Metadata Format** (`.rips-meta.json`):

```json
{
  "repo_name": "mortality_tables",
  "commit_sha": "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0",
  "source_path": "/repos/mortality-tables.git",
  "checked_out_at": "2026-01-24T10:30:00Z",
  "cache_version": 1
}
```

## Workflow Examples

### Initial Setup

```bash
# 1. Configure repositories in .rips-local.toml
cat > .rips-local.toml << EOF
[data.git_repos]
mortality = { path = "/repos/mortality.git", commit = "abc123..." }
EOF

# 2. Validate configuration
rips-data validate

# 3. Checkout all repositories
rips-data refresh --all

# 4. Verify status
rips-data status
```

### Updating to New Data Version

```bash
# 1. Update commit SHA in .rips-local.toml
[data.git_repos]
mortality = { path = "/repos/mortality.git", commit = "new-sha..." }

# 2. Refresh the repository
rips-data refresh mortality

# 3. Verify the update
rips-data status
```

### Troubleshooting Cache Issues

```bash
# 1. Check status
rips-data status

# 2. If cache is stale, refresh
rips-data refresh mortality

# 3. If problems persist, clean and re-checkout
rips-data clean mortality
rips-data refresh mortality
```

### Generating Audit Report

```bash
# Get provenance for all critical files
rips-data provenance git://mortality/SOA/2015VBT.csv > audit/2015VBT_provenance.txt
rips-data provenance git://assumptions/rates.csv > audit/rates_provenance.txt

# Validate overall configuration
rips-data validate > audit/config_validation.txt
```

## Integration with RIPS

### Application Startup

```rust
use actuarial_math::config::load_data_paths;

// Load configuration and ensure git checkouts
let paths = load_data_paths()?;
paths.ensure_git_checkouts()?;

// Now paths can be resolved
let table_path = paths.get("soa_tables")?;
```

### Programmatic Provenance

```rust
use actuarial_math::config::load_data_paths;

let paths = load_data_paths()?;
paths.ensure_git_checkouts()?;

// Get provenance for audit trail
let provenance = paths.get_provenance("assumptions")?;

// Log or store for regulatory compliance
log::info!("Loaded assumptions from: {}", provenance.short_description());
log::debug!("Full provenance:\n{}", provenance.audit_report());
```

## Command Reference

| Command | Arguments | Options | Description |
|---------|-----------|---------|-------------|
| `status` | - | - | Show status of all repositories |
| `refresh` | `[repo]` | `--all`, `-a` | Refresh repository checkouts |
| `clean` | `[repo]` | `--all`, `-a` | Clean repository caches |
| `validate` | - | - | Validate configuration |
| `provenance` | `<path>` | - | Show provenance for git:// path |

## Error Messages

### "Repository not configured"

The repository name in your command doesn't match any configured repository.

**Solution:** Check `.rips-local.toml` for correct repository names.

### "Must specify either a repository name or --all"

The `refresh` or `clean` command requires either a repository name or the `--all` flag.

**Solution:** Use `rips-data refresh <repo>` or `rips-data refresh --all`.

### "No git-backed data sources configured"

No `[data.git_repos]` section found in `.rips-local.toml`.

**Solution:** Add git repository configuration to `.rips-local.toml`.

### "Commit not found in repository"

The configured commit SHA doesn't exist in the repository.

**Solution:** Verify the commit SHA with `git log` in the source repository.

### "Repository not found at path"

The configured repository path doesn't exist or isn't a valid git repository.

**Solution:** Check the `path` value in `[data.git_repos]` configuration.

## Performance Considerations

### Cache Size

Git caches consume disk space proportional to checked-out file size. Monitor with:

```bash
du -sh ~/.rips/git-cache
```

### Refresh Time

Refresh time depends on:
- Number of files in repository
- File sizes
- Storage speed

Typical performance: 100-1000 files/second on SSD.

### Network Repositories

If the source repository is on network storage, initial checkout may be slower. Consider:
- Cloning repository to local disk first
- Using SSH protocol for better performance
- Configuring git protocol optimizations

## See Also

- [Storage Benchmark](./storage_benchmark.md) - Measure I/O performance
- [Configuration Guide](../../.rips-local.toml.example) - Configuration examples
- [AGENTS.md](../../AGENTS.md) - Architecture principles
- [Config Module](../../actuarial-math/src/config.rs) - Programmatic API
