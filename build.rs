//! Workspace build script. Bakes engine build provenance into the binary
//! at compile time so the running engine can identify itself by git SHA,
//! dirty flag, build timestamp, rustc version, and target triple.
//!
//! Consumers read these via `env!("RIPS_BUILD_*")` from
//! `src/bin/rips-engine/build_info.rs`. Phase 0 of the build-info plan —
//! the foundation that every later phase (worker reporting, manifest
//! emission, drift verification) reads from.
//!
//! All git operations are best-effort. A vendored tarball, a CI build
//! without a working tree, or git not being on PATH all fall back to
//! `unknown` for SHA and `false` for dirty without failing the build.

use std::path::Path;
use std::process::Command;

fn main() {
    emit_git_rerun_hints();
    // Allow manual overrides (CI or vendored builds may want to force
    // values rather than depending on git being available).
    println!("cargo:rerun-if-env-changed=RIPS_BUILD_GIT_SHA_OVERRIDE");
    println!("cargo:rerun-if-env-changed=RIPS_BUILD_GIT_DIRTY_OVERRIDE");

    let git_sha = env_override("RIPS_BUILD_GIT_SHA_OVERRIDE")
        .unwrap_or_else(|| run_git(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".into()));
    let git_short = if git_sha.len() >= 8 && git_sha != "unknown" {
        git_sha[..8].to_string()
    } else {
        git_sha.clone()
    };
    let git_dirty = git_dirty_flag();
    let build_timestamp = build_timestamp_iso8601();
    let rustc_info = rustc_version_string();

    // Also expose the cargo package version directly so a future
    // refactor of CARGO_PKG_VERSION reads doesn't need to touch
    // build_info.rs — keeps the env-var contract single-sourced here.
    println!("cargo:rustc-env=RIPS_BUILD_GIT_SHA={}", git_sha);
    println!("cargo:rustc-env=RIPS_BUILD_GIT_SHORT={}", git_short);
    println!("cargo:rustc-env=RIPS_BUILD_GIT_DIRTY={}", git_dirty);
    println!("cargo:rustc-env=RIPS_BUILD_TIMESTAMP={}", build_timestamp);
    println!("cargo:rustc-env=RIPS_BUILD_RUSTC={}", rustc_info);
    println!("cargo:rustc-env=RIPS_BUILD_TARGET={}", target_triple());
}

fn env_override(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.is_empty())
}

/// Emit `cargo:rerun-if-changed=` for git state files that govern HEAD SHA
/// and index state, plus workspace source trees/manifests so unstaged edits
/// to tracked code also re-run `build.rs` and keep `RIPS_BUILD_GIT_DIRTY`
/// accurate (resolving git paths through `git rev-parse` so linked git
/// worktrees do not fall into Cargo's missing-path always-rerun loop).
///
/// Only paths that exist on disk are emitted: a packed branch ref has no
/// loose file under `refs/`, and emitting a non-existent path forces Cargo
/// to re-run `build.rs` on every invocation.
fn emit_git_rerun_hints() {
    for watched in [
        "src",
        "actuarial-math/src",
        "flexible-engine/src",
        "insurance-core/src",
        "Cargo.toml",
        "Cargo.lock",
    ] {
        emit_rerun_if_exists(Path::new(watched));
    }

    let Some(git_dir) = run_git(&["rev-parse", "--git-dir"]) else {
        return;
    };
    let head_path = Path::new(&git_dir).join("HEAD");
    emit_rerun_if_exists(&head_path);

    if let Some(index_path) = run_git(&["rev-parse", "--git-path", "index"]) {
        emit_rerun_if_exists(Path::new(&index_path));
    }

    let common_dir = run_git(&["rev-parse", "--git-common-dir"]).unwrap_or_else(|| git_dir.clone());
    emit_rerun_if_exists(&Path::new(&common_dir).join("packed-refs"));

    if let Ok(head_contents) = std::fs::read_to_string(&head_path)
        && let Some(ref_rel) = head_contents.trim().strip_prefix("ref:")
    {
        let ref_rel = ref_rel.trim();
        let common_ref = Path::new(&common_dir).join(ref_rel);
        if common_ref.exists() {
            emit_rerun_if_exists(&common_ref);
        } else {
            emit_rerun_if_exists(&Path::new(&git_dir).join(ref_rel));
        }
    }
}

fn emit_rerun_if_exists(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn run_git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let trimmed = s.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

// `git status --porcelain` lists untracked + modified entries. A
// non-empty output means the working tree differs from HEAD. We don't
// distinguish staged vs. unstaged here — a dirty flag is a single
// "this build wasn't from a clean commit" signal, and the audit
// implication is the same either way.
fn git_dirty_flag() -> bool {
    if let Some(over) = env_override("RIPS_BUILD_GIT_DIRTY_OVERRIDE") {
        return over == "true" || over == "1";
    }
    match Command::new("git").args(["status", "--porcelain"]).output() {
        Ok(out) if out.status.success() => !out.stdout.is_empty(),
        _ => false,
    }
}

// We avoid pulling in `chrono` as a build-dep. Format a UTC ISO-8601
// timestamp by hand from SystemTime.
fn build_timestamp_iso8601() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format_unix_seconds_utc(secs as i64)
}

// Tiny self-contained civil-date conversion good for any year in
// [1970, 9999]. Avoids the std::time formatting machinery (which
// requires `chrono` for ISO-8601) and keeps the build-script
// dependency-free.
fn format_unix_seconds_utc(t: i64) -> String {
    let days = t.div_euclid(86_400);
    let secs_of_day = t.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Algorithm from Howard Hinnant's date library, public domain.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, m, d, hour, minute, second
    )
}

fn rustc_version_string() -> String {
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    Command::new(&rustc)
        .arg("--version")
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                String::from_utf8(o.stdout)
                    .ok()
                    .map(|s| s.trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "unknown".to_string())
}

fn target_triple() -> String {
    std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string())
}
