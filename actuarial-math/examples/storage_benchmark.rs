//! Storage Performance Benchmark
//!
//! This tool helps users determine the optimal storage configuration for
//! actuarial data files by benchmarking file I/O performance and providing
//! data-driven recommendations.
//!
//! For full documentation, see: `docs/tools/storage_benchmark.md`
//!
//! # Usage
//!
//! ```bash
//! cargo run --example storage_benchmark --release -p actuarial-math
//! ```
//!
//! # What it measures
//!
//! - Single file read latency (cold and warm)
//! - Batch file loading throughput
//! - Storage type detection (network vs local)
//! - All configured data directories
//!
//! # Recommendations
//!
//! Based on the results, you'll receive guidance on whether to:
//! - Use network storage directly (fast network, small file counts)
//! - Implement local file caching (slow network, frequent cold starts)
//! - Use in-memory table caching (recommended for most production use)
//!
//! # Configuration
//!
//! The benchmark reads data paths from `.rips-local.toml`:
//!
//! ```toml
//! [data]
//! data_dir = "/path/to/data"
//!
//! [data.paths]
//! soa_tables = "mortality/soa"
//! company_mort = "/other/location/mortality"
//! lapse = "assumptions/lapse"
//! ```

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use actuarial_math::config::{DataPaths, load_data_paths};

/// Benchmark results for a storage location
#[derive(Debug, Clone)]
struct StorageBenchmark {
    name: String,
    #[expect(dead_code)] // recorded for Debug output
    path: PathBuf,
    storage_type: String,
    file_count: usize,
    total_bytes: u64,
    cold_read_ms: f64,
    warm_read_ms: f64,
    batch_total_ms: f64,
    batch_per_file_ms: f64,
}

/// Performance thresholds for recommendations
mod thresholds {
    /// Per-file latency above which local caching is recommended (ms)
    pub const LOCAL_CACHE_THRESHOLD_MS: f64 = 5.0;

    /// Per-file latency above which in-memory caching is strongly recommended (ms)
    pub const MEMORY_CACHE_THRESHOLD_MS: f64 = 2.0;

    /// Cold/warm ratio above which caching provides significant benefit
    pub const COLD_WARM_RATIO_THRESHOLD: f64 = 3.0;
}

fn main() {
    println!("╔══════════════════════════════════════════════════════════════════╗");
    println!("║           RIPS Storage Performance Benchmark                     ║");
    println!("║                                                                  ║");
    println!("║  This tool measures file I/O performance to help you choose      ║");
    println!("║  the optimal storage configuration for actuarial data files.     ║");
    println!("╚══════════════════════════════════════════════════════════════════╝");
    println!();

    // Load configuration
    let paths = load_data_paths().expect("Failed to load config");

    println!("Configuration loaded from .rips-local.toml");
    if let Some(root) = paths.root() {
        println!("Root data directory: {}", root.display());
    } else {
        println!("Root data directory: (not configured)");
    }
    println!("Configured paths: {}", paths.len());
    println!();

    // Validate and benchmark all paths
    let report = validate_paths(&paths);
    display_validation_report(&report);

    if report.valid_paths.is_empty() {
        println!("ERROR: No valid data directories found.");
        println!("Please configure .rips-local.toml with valid paths.");
        println!();
        println!("Example configuration:");
        println!("  [data]");
        println!("  data_dir = \"/path/to/data\"");
        println!();
        println!("  [data.paths]");
        println!("  soa_tables = \"mortality/soa\"");
        println!("  company_mort = \"mortality/company\"");
        std::process::exit(1);
    }

    // Benchmark each valid path
    let benchmarks = run_all_benchmarks(&report.valid_paths);

    // Display results
    display_benchmark_results(&benchmarks);

    // Provide recommendations
    provide_recommendations(&benchmarks);
}

struct ValidationReport {
    valid_paths: Vec<(String, PathBuf, usize, u64)>, // name, path, file_count, total_bytes
    missing_paths: Vec<(String, PathBuf)>,
    error_paths: Vec<(String, PathBuf, String)>,
}

fn validate_paths(data_paths: &DataPaths) -> ValidationReport {
    let mut report = ValidationReport {
        valid_paths: Vec::new(),
        missing_paths: Vec::new(),
        error_paths: Vec::new(),
    };

    for (name, path) in data_paths.iter() {
        if !path.exists() {
            report
                .missing_paths
                .push((name.to_string(), path.to_path_buf()));
            continue;
        }

        if !path.is_dir() {
            report.error_paths.push((
                name.to_string(),
                path.to_path_buf(),
                "Not a directory".to_string(),
            ));
            continue;
        }

        match fs::read_dir(path) {
            Ok(entries) => {
                let mut file_count = 0;
                let mut total_bytes = 0u64;

                for entry in entries.flatten() {
                    if let Ok(metadata) = entry.metadata()
                        && metadata.is_file()
                    {
                        file_count += 1;
                        total_bytes += metadata.len();
                    }
                }

                if file_count > 0 {
                    report.valid_paths.push((
                        name.to_string(),
                        path.to_path_buf(),
                        file_count,
                        total_bytes,
                    ));
                } else {
                    report
                        .missing_paths
                        .push((name.to_string(), path.to_path_buf()));
                }
            }
            Err(e) => {
                report
                    .error_paths
                    .push((name.to_string(), path.to_path_buf(), e.to_string()));
            }
        }
    }

    report
}

fn display_validation_report(report: &ValidationReport) {
    println!("╔══════════════════════════════════════════════════════════════════╗");
    println!("║                    DIRECTORY VALIDATION                          ║");
    println!("╚══════════════════════════════════════════════════════════════════╝");
    println!();

    if !report.valid_paths.is_empty() {
        println!("Valid directories with data:");
        for (name, path, count, bytes) in &report.valid_paths {
            let size = format_bytes(*bytes);
            println!("  [OK] {:<30} {} files {}", name, count, size);
            println!("       {}", path.display());
        }
        println!();
    }

    if !report.missing_paths.is_empty() {
        println!("Missing or empty directories:");
        for (name, path) in &report.missing_paths {
            println!("  [--] {:<30} {}", name, path.display());
        }
        println!();
    }

    if !report.error_paths.is_empty() {
        println!("Directories with errors:");
        for (name, path, error) in &report.error_paths {
            println!("  [!!] {:<30} {}", name, error);
            println!("       {}", path.display());
        }
        println!();
    }

    // Summary
    let total_files: usize = report.valid_paths.iter().map(|(_, _, c, _)| c).sum();
    let total_bytes: u64 = report.valid_paths.iter().map(|(_, _, _, b)| b).sum();

    println!(
        "Summary: {} directories with {} files ({})",
        report.valid_paths.len(),
        total_files,
        format_bytes(total_bytes)
    );
    println!();
}

fn run_all_benchmarks(valid_paths: &[(String, PathBuf, usize, u64)]) -> Vec<StorageBenchmark> {
    println!("╔══════════════════════════════════════════════════════════════════╗");
    println!("║                    RUNNING BENCHMARKS                            ║");
    println!("╚══════════════════════════════════════════════════════════════════╝");
    println!();

    let mut benchmarks = Vec::new();

    for (name, path, file_count, total_bytes) in valid_paths {
        print!("Benchmarking {}...", name);
        io::stdout().flush().unwrap();

        let benchmark = run_single_benchmark(name, path, *file_count, *total_bytes);
        println!(" done ({:.1} ms/file)", benchmark.batch_per_file_ms);

        benchmarks.push(benchmark);
    }

    println!();
    benchmarks
}

fn run_single_benchmark(
    name: &str,
    path: &Path,
    file_count: usize,
    total_bytes: u64,
) -> StorageBenchmark {
    let storage_type = detect_storage_type(path);

    // Collect files
    let files: Vec<PathBuf> = fs::read_dir(path)
        .unwrap()
        .flatten()
        .filter(|e| e.metadata().map(|m| m.is_file()).unwrap_or(false))
        .map(|e| e.path())
        .collect();

    if files.is_empty() {
        return StorageBenchmark {
            name: name.to_string(),
            path: path.to_path_buf(),
            storage_type,
            file_count: 0,
            total_bytes: 0,
            cold_read_ms: 0.0,
            warm_read_ms: 0.0,
            batch_total_ms: 0.0,
            batch_per_file_ms: 0.0,
        };
    }

    // Sample files for single-file benchmarks
    let sample_files: Vec<&PathBuf> = if files.len() <= 5 {
        files.iter().collect()
    } else {
        let step = files.len() / 5;
        (0..5).map(|i| &files[i * step]).collect()
    };

    // Measure cold reads
    let cold_times = measure_cold_reads(&sample_files);
    let cold_read_ms = cold_times.iter().sum::<f64>() / cold_times.len().max(1) as f64;

    // Measure warm reads
    let warm_times = measure_warm_reads(&sample_files);
    let warm_read_ms = warm_times.iter().sum::<f64>() / warm_times.len().max(1) as f64;

    // Measure batch load
    let batch_total_ms = measure_batch_load(&files);
    let batch_per_file_ms = batch_total_ms / files.len() as f64;

    StorageBenchmark {
        name: name.to_string(),
        path: path.to_path_buf(),
        storage_type,
        file_count,
        total_bytes,
        cold_read_ms,
        warm_read_ms,
        batch_total_ms,
        batch_per_file_ms,
    }
}

fn detect_storage_type(path: &Path) -> String {
    let path_str = path.to_string_lossy();

    if path_str.starts_with("/Volumes/") && !path_str.contains("Macintosh HD") {
        return "Network (macOS Volume)".to_string();
    }
    if path_str.starts_with("/mnt/") || path_str.starts_with("/nfs/") {
        return "Network (NFS/Mount)".to_string();
    }
    if path_str.starts_with("//") || path_str.contains("\\\\") {
        return "Network (SMB/UNC)".to_string();
    }

    #[cfg(unix)]
    {
        if let Ok(output) = std::process::Command::new("df")
            .arg("-P")
            .arg(path)
            .output()
        {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if stdout.contains("nfs") || stdout.contains("cifs") || stdout.contains("smb") {
                return "Network (detected)".to_string();
            }
        }
    }

    "Local Storage".to_string()
}

fn measure_cold_reads(files: &[&PathBuf]) -> Vec<f64> {
    files
        .iter()
        .map(|file| {
            let _ = fs::read_to_string(if cfg!(windows) { "NUL" } else { "/dev/null" });
            let start = Instant::now();
            let _ = fs::read_to_string(file);
            start.elapsed().as_secs_f64() * 1000.0
        })
        .collect()
}

fn measure_warm_reads(files: &[&PathBuf]) -> Vec<f64> {
    // Pre-warm
    for file in files {
        let _ = fs::read_to_string(file);
    }

    // Measure (3 iterations)
    let mut times = Vec::new();
    for _ in 0..3 {
        for file in files {
            let start = Instant::now();
            let _ = fs::read_to_string(file);
            times.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    times
}

fn measure_batch_load(files: &[PathBuf]) -> f64 {
    // Pre-warm
    for file in files {
        let _ = fs::read_to_string(file);
    }

    // Measure (3 iterations, average)
    let mut times = Vec::new();
    for _ in 0..3 {
        let start = Instant::now();
        for file in files {
            let _ = fs::read_to_string(file);
        }
        times.push(start.elapsed().as_secs_f64() * 1000.0);
    }

    times.iter().sum::<f64>() / times.len() as f64
}

fn display_benchmark_results(benchmarks: &[StorageBenchmark]) {
    println!("╔══════════════════════════════════════════════════════════════════╗");
    println!("║                      BENCHMARK RESULTS                           ║");
    println!("╚══════════════════════════════════════════════════════════════════╝");
    println!();

    for benchmark in benchmarks {
        let rating = get_rating(benchmark.batch_per_file_ms);
        let cold_warm_ratio = benchmark.cold_read_ms / benchmark.warm_read_ms.max(0.001);

        println!("{}:", benchmark.name);
        println!("  Storage:      {}", benchmark.storage_type);
        println!(
            "  Files:        {} ({})",
            benchmark.file_count,
            format_bytes(benchmark.total_bytes)
        );
        println!("  Cold read:    {:.2} ms", benchmark.cold_read_ms);
        println!(
            "  Warm read:    {:.2} ms (ratio: {:.1}x)",
            benchmark.warm_read_ms, cold_warm_ratio
        );
        println!(
            "  Batch load:   {:.1} ms total, {:.2} ms/file",
            benchmark.batch_total_ms, benchmark.batch_per_file_ms
        );
        println!("  Rating:       {}", rating);
        println!();
    }

    // Overall summary
    let total_files: usize = benchmarks.iter().map(|b| b.file_count).sum();
    let total_bytes: u64 = benchmarks.iter().map(|b| b.total_bytes).sum();
    let avg_per_file: f64 =
        benchmarks.iter().map(|b| b.batch_per_file_ms).sum::<f64>() / benchmarks.len() as f64;

    println!("─────────────────────────────────────────────────────────────────────");
    println!(
        "OVERALL: {} directories, {} files, {}",
        benchmarks.len(),
        total_files,
        format_bytes(total_bytes)
    );
    println!(
        "Average per-file latency: {:.2} ms ({})",
        avg_per_file,
        get_rating(avg_per_file)
    );
    println!();
}

fn get_rating(per_file_ms: f64) -> &'static str {
    if per_file_ms < 1.0 {
        "EXCELLENT"
    } else if per_file_ms < 2.0 {
        "GOOD"
    } else if per_file_ms < 5.0 {
        "ACCEPTABLE"
    } else {
        "SLOW"
    }
}

fn provide_recommendations(benchmarks: &[StorageBenchmark]) {
    println!("╔══════════════════════════════════════════════════════════════════╗");
    println!("║                       RECOMMENDATIONS                            ║");
    println!("╚══════════════════════════════════════════════════════════════════╝");
    println!();

    // Find problematic directories
    let slow_dirs: Vec<_> = benchmarks
        .iter()
        .filter(|b| b.batch_per_file_ms > thresholds::LOCAL_CACHE_THRESHOLD_MS)
        .collect();

    let needs_caching: Vec<_> = benchmarks
        .iter()
        .filter(|b| b.batch_per_file_ms > thresholds::MEMORY_CACHE_THRESHOLD_MS)
        .collect();

    let high_cold_ratio: Vec<_> = benchmarks
        .iter()
        .filter(|b| {
            b.cold_read_ms / b.warm_read_ms.max(0.001) > thresholds::COLD_WARM_RATIO_THRESHOLD
        })
        .collect();

    let mut rec_num = 1;

    // Slow directories recommendation
    if !slow_dirs.is_empty() {
        println!("{}. LOCAL FILE CACHE RECOMMENDED", rec_num);
        println!("   {}", "-".repeat(60));
        println!(
            "   The following directories have high latency (>{:.0}ms/file):",
            thresholds::LOCAL_CACHE_THRESHOLD_MS
        );
        for b in &slow_dirs {
            println!("   - {} ({:.1} ms/file)", b.name, b.batch_per_file_ms);
        }
        println!();
        println!("   Consider copying these to local SSD storage.");
        println!();
        rec_num += 1;
    }

    // In-memory caching recommendation
    if !needs_caching.is_empty() {
        let total_bytes: u64 = needs_caching.iter().map(|b| b.total_bytes).sum();
        let total_load_ms: f64 = needs_caching.iter().map(|b| b.batch_total_ms).sum();

        println!("{}. IN-MEMORY CACHING RECOMMENDED", rec_num);
        println!("   {}", "-".repeat(60));
        println!("   Total data to cache: {}", format_bytes(total_bytes));
        println!("   Estimated load time: {:.0} ms", total_load_ms);
        println!();
        println!("   Load tables into memory at startup for best performance:");
        println!();
        println!(
            "   let tables = Arc::new(load_all_tables()?);  // {:.0}ms startup cost",
            total_load_ms
        );
        println!();
        rec_num += 1;
    }

    // Cold start warning
    if !high_cold_ratio.is_empty() {
        println!("{}. COLD START OPTIMIZATION", rec_num);
        println!("   {}", "-".repeat(60));
        println!("   High cold/warm ratios detected in:");
        for b in &high_cold_ratio {
            let ratio = b.cold_read_ms / b.warm_read_ms.max(0.001);
            println!("   - {} ({:.1}x)", b.name, ratio);
        }
        println!();
        println!("   For applications with frequent restarts, pre-warm file cache");
        println!("   at startup or use in-memory caching.");
        println!();
        rec_num += 1;
    }

    // Good news
    if slow_dirs.is_empty() && needs_caching.is_empty() {
        println!("{}. CURRENT SETUP IS EXCELLENT", rec_num);
        println!("   {}", "-".repeat(60));
        println!(
            "   All directories have good performance (<{:.0}ms/file).",
            thresholds::MEMORY_CACHE_THRESHOLD_MS
        );
        println!("   Network storage is suitable for direct use.");
        println!();
        println!("   For production workloads, in-memory caching still provides");
        println!("   the most predictable performance.");
        println!();
    }

    // Quick reference
    println!("╔══════════════════════════════════════════════════════════════════╗");
    println!("║                         QUICK REFERENCE                          ║");
    println!("╚══════════════════════════════════════════════════════════════════╝");
    println!();
    println!("  Per-file Latency    Recommendation");
    println!("  ─────────────────   ──────────────────────────────────────────");
    println!("  < 1.0 ms            Excellent - use storage directly");
    println!("  1.0 - 2.0 ms        Good - consider in-memory cache");
    println!("  2.0 - 5.0 ms        Acceptable - in-memory cache recommended");
    println!("  > 5.0 ms            Slow - local cache or in-memory required");
    println!();
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}
