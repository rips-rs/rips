//! `rips-engine verify-manifest` — canonical strict `RunManifest` verifier CLI (`#860`, `#861`).
//!
//! Emits exactly one compact, flushed JSON line on stdout representing
//! [`actuarial_math::common::ManifestAssuranceVerdict`].
//!
//! Exit codes:
//! - `0`: verdict `ok: true` (manifest is structurally valid and internally consistent;
//!   check `publication_status` for release eligibility)
//! - `1`: verdict `ok: false` (schema/JSON/invariant/identity failure)
//! - `2`: CLI usage, filesystem/I/O, non-regular-file, invalid UTF-8, or stdout write error

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use actuarial_math::common::{ManifestAssuranceVerdict, verify_manifest_assurance};
use uuid::Uuid;

fn emit_verdict(verdict: &ManifestAssuranceVerdict) -> Result<(), String> {
    let line =
        serde_json::to_string(verdict).map_err(|e| format!("serialize verdict JSON: {e}"))?;
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    handle
        .write_all(line.as_bytes())
        .and_then(|()| handle.write_all(b"\n"))
        .and_then(|()| handle.flush())
        .map_err(|e| format!("write verdict to stdout: {e}"))
}

pub(crate) fn run_verify_manifest(manifest_path: PathBuf, expected_run_id: String) -> ExitCode {
    if Uuid::parse_str(&expected_run_id).is_err() {
        eprintln!("verify-manifest: --expected-run-id '{expected_run_id}' is not a valid UUID");
        return ExitCode::from(2);
    }

    let meta = match std::fs::metadata(&manifest_path) {
        Ok(m) => m,
        Err(e) => {
            eprintln!(
                "verify-manifest: cannot stat '{}': {e}",
                manifest_path.display()
            );
            return ExitCode::from(2);
        }
    };
    if !meta.is_file() {
        eprintln!(
            "verify-manifest: '{}' is not a regular file",
            manifest_path.display()
        );
        return ExitCode::from(2);
    }

    let bytes = match std::fs::read(&manifest_path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!(
                "verify-manifest: cannot read '{}': {e}",
                manifest_path.display()
            );
            return ExitCode::from(2);
        }
    };

    let raw = match std::str::from_utf8(&bytes) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "verify-manifest: '{}' is not valid UTF-8: {e}",
                manifest_path.display()
            );
            return ExitCode::from(2);
        }
    };

    let verdict = verify_manifest_assurance(raw, &expected_run_id);
    if let Err(err) = emit_verdict(&verdict) {
        eprintln!("verify-manifest: {err}");
        return ExitCode::from(2);
    }
    if verdict.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
