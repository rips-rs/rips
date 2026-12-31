//! Integration tests for the `rips-data` CLI binary.

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::Command;

    fn rips_data_cmd(cwd: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rips-data"));
        cmd.current_dir(cwd);
        cmd
    }

    #[test]
    fn rips_data_help_lists_subcommands() {
        let tmp = tempfile::tempdir().unwrap();
        let out = rips_data_cmd(tmp.path())
            .arg("--help")
            .output()
            .expect("run rips-data --help");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("RIPS Data Management CLI"),
            "stdout: {stdout}"
        );
        for sub in ["status", "refresh", "clean", "validate", "provenance"] {
            assert!(
                stdout.contains(sub),
                "expected subcommand `{sub}` in help:\n{stdout}"
            );
        }
    }

    #[test]
    fn rips_data_version_prints_package_version() {
        let tmp = tempfile::tempdir().unwrap();
        let out = rips_data_cmd(tmp.path())
            .arg("--version")
            .output()
            .expect("run rips-data --version");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("rips-data"), "stdout: {stdout}");
        assert!(
            stdout.contains(env!("CARGO_PKG_VERSION")),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn rips_data_rejects_invalid_subcommand() {
        let tmp = tempfile::tempdir().unwrap();
        let out = rips_data_cmd(tmp.path())
            .arg("invalid")
            .output()
            .expect("run rips-data invalid");
        assert!(
            !out.status.success(),
            "invalid subcommand must exit non-zero"
        );

        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("invalid"), "stderr: {stderr}");
    }

    #[test]
    fn rips_data_rejects_missing_required_arguments() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".rips-local.toml"), "[data]\n").unwrap();

        for args in [&["provenance"][..], &["refresh"][..], &["clean"][..]] {
            let out = rips_data_cmd(tmp.path())
                .args(args)
                .output()
                .expect("run rips-data");
            assert!(
                !out.status.success(),
                "expected failure for args {args:?}, stdout: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
    }

    #[test]
    fn rips_data_status_succeeds_with_empty_config() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(".rips-local.toml"), "[data]\n").unwrap();

        let out = rips_data_cmd(tmp.path())
            .arg("status")
            .output()
            .expect("run rips-data status");
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("No git-backed data sources configured"),
            "stdout: {stdout}"
        );
    }

    #[test]
    fn rips_data_rejects_invalid_commit_sha_in_config() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join(".rips-local.toml"),
            "[data.git_repos]\nmortality = { path = \"/nonexistent/repo.git\", commit = \"abc123\" }\n",
        )
        .unwrap();

        for sub in ["status", "validate"] {
            let out = rips_data_cmd(tmp.path())
                .arg(sub)
                .output()
                .expect("run rips-data with invalid SHA");
            assert!(
                !out.status.success(),
                "`rips-data {sub}` must reject non-40-hex commit SHA"
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("Invalid commit SHA: abc123")
                    && stderr.contains("40-character hexadecimal"),
                "expected InvalidCommitSha diagnostic on stderr for `{sub}`, got: {stderr}"
            );
        }
    }
}
