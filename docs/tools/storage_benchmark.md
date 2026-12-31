# Storage Performance Benchmark

A diagnostic tool that helps users determine the optimal storage configuration for actuarial data files by measuring file I/O performance and providing data-driven recommendations.

## Quick Start

```bash
cargo run --example storage_benchmark --release -p actuarial-math
```

## Overview

When configuring RIPS for production use, one of the key decisions is where to store actuarial data files:

- **Network storage** (NAS, NFS, SMB) - Centralized, easy to update, shared across machines
- **Local storage** (SSD) - Faster access, but requires syncing across machines
- **Git-backed storage** - Versioned, reproducible, immutable at specific commits
- **In-memory cache** - Fastest access, but requires startup time to load

This benchmark tool measures your actual storage performance across all configured data directories and provides specific recommendations based on your environment.

## Flexible Configuration

The tool reads user-defined paths from `.rips-local.toml`. You choose the names and structure that work for your organization:

```toml
[data]
data_dir = "/path/to/data"

[data.paths]
soa_tables = "mortality/soa"
company_mort = "mortality/company"
lapse = "assumptions/persistency"
coi_rates = "products/ul/coi"

# Git-backed paths for versioned data
assumptions = "git://assumptions_2024q1/base"

[data.git_repos]
assumptions_2024q1 = { path = "/repos/assumptions.git", commit = "abc123..." }
```

There is no enforced structure - organize your data however you prefer. Git-backed paths enable reproducible data loading at specific commit SHAs.

## What It Measures

### Single File Performance

| Metric | Description |
|--------|-------------|
| **Cold read** | Time to read a file not in OS cache (first access after reboot) |
| **Warm read** | Time to read a file already cached by the OS |
| **Cold/Warm ratio** | How much faster cached reads are; high ratios suggest caching benefits |

### Batch Loading Performance

| Metric | Description |
|--------|-------------|
| **Total time** | Time to read all files in a directory sequentially |
| **Per file** | Average time per file (key metric for recommendations) |
| **Throughput** | MB/s transfer rate |

### Storage Type Detection

The tool automatically detects storage type for each directory:
- Local storage (SSD/HDD)
- Network storage (NFS, SMB, macOS Volume mounts)
- Git-backed storage (cached checkouts from git repositories)

## Sample Output

```
╔══════════════════════════════════════════════════════════════════╗
║           RIPS Storage Performance Benchmark                     ║
╚══════════════════════════════════════════════════════════════════╝

Configuration loaded from .rips-local.toml
Root data directory: /path/to/data
Configured paths: 3

╔══════════════════════════════════════════════════════════════════╗
║                    DIRECTORY VALIDATION                          ║
╚══════════════════════════════════════════════════════════════════╝

Valid directories with data:
  [OK] soa_tables                      228 files 4.61 MB
       /path/to/data/mortality/soa
  [OK] assumptions [git]               42 files 1.23 MB
       ~/.rips/git-cache/assumptions_2024q1/base

Missing or empty directories:
  [--] company_mort                    /path/to/data/mortality/company

╔══════════════════════════════════════════════════════════════════╗
║                      BENCHMARK RESULTS                           ║
╚══════════════════════════════════════════════════════════════════╝

soa_tables:
  Storage:      Network (macOS Volume)
  Files:        228 (4.61 MB)
  Cold read:    0.62 ms
  Warm read:    0.01 ms (ratio: 59.4x)
  Batch load:   2.1 ms total, 0.01 ms/file
  Rating:       EXCELLENT

assumptions:
  Storage:      Local Storage (git-backed)
  Files:        42 (1.23 MB)
  Cold read:    0.08 ms
  Warm read:    0.01 ms (ratio: 8.0x)
  Batch load:   0.5 ms total, 0.01 ms/file
  Rating:       EXCELLENT

─────────────────────────────────────────────────────────────────────
OVERALL: 2 directories, 270 files, 5.84 MB
Average per-file latency: 0.01 ms (EXCELLENT)
```

## Performance Ratings

| Rating | Per-file Latency | Interpretation |
|--------|------------------|----------------|
| **EXCELLENT** | < 1.0 ms | Storage works great; no changes needed |
| **GOOD** | 1.0 - 2.0 ms | Acceptable; in-memory caching ideal for production |
| **ACCEPTABLE** | 2.0 - 5.0 ms | Consider in-memory caching for better performance |
| **SLOW** | > 5.0 ms | Local file cache or in-memory caching required |

## Configuration

### User-Defined Paths

Define paths with any names that match your organization's conventions:

```toml
[data]
# Root directory - relative paths resolve against this
data_dir = "/path/to/data"

[data.paths]
# Use any names you want - these become lookup keys in code
soa_tables = "mortality/soa"           # -> data_dir/mortality/soa
company_mort = "mortality/company"
improvements = "mortality/improvements"
lapse_base = "lapse/base"
yield_curves = "interest/yield_curves"
coi_rates = "products/ul/coi"
premium_rates = "products/term/premium"
surrender_charges = "products/ul/surrender"
```

### Git-Backed Data Sources

Configure git repositories for versioned, reproducible data:

```toml
[data.paths]
# Reference git repositories using git:// prefix
assumptions = "git://assumptions_2024q1/base"
mortality = "git://mortality_tables/SOA"

[data.git_repos]
# Each repository specifies path and exact commit SHA
assumptions_2024q1 = { path = "/repos/assumptions.git", commit = "abc123..." }
mortality_tables = { path = "/repos/mortality.git", commit = "def456..." }
```

Use the `rips-data` CLI tool to manage git repositories:

```bash
# Show status of all repositories
rips-data status

# Refresh a specific repository
rips-data refresh assumptions_2024q1

# Refresh all repositories
rips-data refresh --all

# Clean cache for a repository
rips-data clean assumptions_2024q1

# Show provenance for a git path
rips-data provenance git://assumptions_2024q1/base/rates.csv
```

See [rips-data CLI documentation](./rips_data.md) for complete usage.

### Mixed Sources

Use absolute paths for data in different locations:

```toml
[data]
data_dir = "/team/drive/actuarial"

[data.paths]
# Relative paths resolve against data_dir
lapse = "assumptions/persistency"
company_mort = "experience-studies"

# Absolute paths are used directly
soa_tables = "/corporate/standards/soa-tables"
team_studies = "/team/drive/2024-experience"

# Git-backed paths for versioned data
quarterly_assumptions = "git://assumptions_q4/tables"

[data.git_repos]
assumptions_q4 = { path = "/repos/assumptions.git", commit = "abc123..." }
```

### Legacy Support

The legacy `soa_tables_dir` field is still supported for backward compatibility:

```toml
[data]
# Legacy format still works
soa_tables_dir = "/path/to/data/soa"
```

See [.rips-local.toml.example](../../.rips-local.toml.example) for complete documentation.

## Recommendations

Based on benchmark results, the tool provides specific recommendations:

### 1. Local File Cache

Recommended when per-file latency exceeds 5.0 ms.

```toml
[data]
# Copy slow directories to local SSD
data_dir = "/local/ssd/actuarial-data"
```

### 2. Git-Backed Storage (Recommended for Reproducibility)

Use git repositories for versioned, immutable data at specific commits:

```toml
[data.paths]
assumptions = "git://assumptions_2024q4/base"

[data.git_repos]
assumptions_2024q4 = { path = "/repos/assumptions.git", commit = "abc123..." }
```

Benefits:
- Exact reproducibility (same commit = identical data)
- Version history and audit trail
- Automatic caching in `~/.rips/git-cache/`
- Source provenance tracking

### 3. In-Memory Caching (Recommended for Production)

Load all tables into memory at application startup:

```rust
use std::sync::Arc;
use std::collections::HashMap;

// Load once at startup
let tables = Arc::new(load_all_tables()?);  // One-time cost

// Use throughout application - nanosecond access
let mortality = tables.mortality.get(&table_id);
let lapse = tables.lapse.get(&product_id);
```

### 4. Cold Start Optimization

For applications with high cold/warm ratios:
- Pre-warm file cache at startup
- Use in-memory caching
- Consider memory-mapped files with `MAP_POPULATE`

## Architecture Guidance

Based on RIPS design principles (see [AGENTS.md](../../AGENTS.md)):

```
┌─────────────────────────────────────────────────────────────────┐
│                     Application Startup                          │
│  ┌─────────────────────────────────────────────────────────┐    │
│  │  Async Boundary: Load all data from storage              │    │
│  │  - Ensure git checkouts (if using git:// paths)          │    │
│  │  - Mortality tables (SOA + company)                      │    │
│  │  - Lapse rates, interest curves, expenses                │    │
│  │  - Product-specific data (COI, surrender, etc.)          │    │
│  │  - Store in Arc<T> for sharing                           │    │
│  └─────────────────────────────────────────────────────────┘    │
└─────────────────────────────────────────────────────────────────┘
                              │
                              ▼
┌─────────────────────────────────────────────────────────────────┐
│                     Sync Computation Core                        │
│  ┌─────────────────────────────────────────────────────────┐    │
│  │  No I/O - Pure computation with pre-loaded data          │    │
│  │  - All lookups: nanoseconds                              │    │
│  │  - Policy projections: microseconds                      │    │
│  │  - Batch processing: parallel, predictable               │    │
│  └─────────────────────────────────────────────────────────┘    │
└─────────────────────────────────────────────────────────────────┘
```

## Programmatic Access

Access paths in your code using the config module:

```rust
use actuarial_math::config::load_data_paths;

let paths = load_data_paths()?;

// Ensure git repositories are checked out
paths.ensure_git_checkouts()?;

// Get a path by name (works for both filesystem and git:// paths)
if let Some(soa_dir) = paths.get("soa_tables") {
    println!("SOA tables: {}", soa_dir.display());
}

// Iterate over all paths
for (name, path) in paths.iter() {
    println!("{}: {}", name, path.display());
}

// Validate paths
let report = paths.validate();
if !report.is_valid() {
    eprintln!("Configuration issues:\n{}", report);
}

// Get provenance for audit trails
let provenance = paths.get_provenance("assumptions")?;
println!("Loaded from: {}", provenance.short_description());
```

## Troubleshooting

### "No valid data directories found"

Ensure `.rips-local.toml` exists and contains valid paths:

```toml
[data]
data_dir = "/your/path/to/data"

[data.paths]
soa_tables = "soa"
```

At minimum, populate one directory with data files.

### Git Repositories Not Found

If using git-backed paths, ensure repositories are checked out:

```bash
rips-data status          # Check repository status
rips-data refresh --all   # Checkout all repositories
```

### Directories Shown as Missing

Missing directories are informational - you only need to populate directories for data types you use. The benchmark tests all configured paths but only requires at least one valid directory.

### Unexpectedly Slow Performance

1. **Check network connectivity**: `ping` your NAS/file server
2. **Check disk health**: Run disk diagnostics on local storage
3. **Check for antivirus interference**: AV scanning can slow file reads
4. **Try different mount protocol**: SMB vs NFS can have different performance
5. **Use git-backed storage**: Git checkouts are cached locally for fast access

### Inconsistent Results

File system caching causes variable results. For accurate measurements:
1. Run the benchmark multiple times
2. Use warm read times as steady-state performance
3. Use cold read times for first-startup estimates

## See Also

- [.rips-local.toml.example](../../.rips-local.toml.example) - Configuration template
- [rips-data CLI](./rips_data.md) - Git repository management tool
- [AGENTS.md](../../AGENTS.md) - Architecture guidance on async/sync boundaries
- [Config Module](../../actuarial-math/src/config.rs) - Programmatic configuration access
