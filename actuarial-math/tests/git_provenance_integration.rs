//! Integration tests for Phase 3: Source Provenance
//!
//! Tests the complete workflow of:
//! 1. Configuring git repositories
//! 2. Loading data from git:// paths
//! 3. Extracting complete provenance
//! 4. Integration with table lineage system

use actuarial_math::AdjustmentOrder;
use actuarial_math::common::lineage::{ComponentReference, TableLineageBuilder};
use actuarial_math::config::{DataConfigRaw, DataPaths, GitRepoConfigRaw};
use actuarial_math::git::SourceType;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn create_test_git_repo(dir: &Path, filename: &str, content: &str) -> String {
    let repo = git2::Repository::init(dir).unwrap();
    let mut config = repo.config().unwrap();
    config.set_str("user.name", "Test User").unwrap();
    config.set_str("user.email", "test@example.com").unwrap();

    let test_file = dir.join(filename);
    fs::write(&test_file, content).unwrap();

    let mut index = repo.index().unwrap();
    index.add_path(Path::new(filename)).unwrap();
    index.write().unwrap();

    let tree_oid = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_oid).unwrap();
    let sig = repo.signature().unwrap();
    let commit_oid = repo
        .commit(
            Some("HEAD"),
            &sig,
            &sig,
            "Add mortality table data",
            &tree,
            &[],
        )
        .unwrap();

    commit_oid.to_string()
}

#[test]
fn test_complete_git_provenance_workflow() {
    let temp_dir = TempDir::new().unwrap();

    // Create a test git repository
    let repo_dir = temp_dir.path().join("mortality-tables");
    fs::create_dir(&repo_dir).unwrap();
    let commit_sha = create_test_git_repo(&repo_dir, "CSO_2017.csv", "age,qx\n30,0.001\n40,0.002");

    // Configure DataPaths with git repository
    let mut data_config = DataConfigRaw::default();
    data_config.git_repos.insert(
        "mortality-tables".to_string(),
        GitRepoConfigRaw {
            path: repo_dir.to_str().unwrap().to_string(),
            commit: commit_sha.clone(),
        },
    );
    data_config.paths.insert(
        "cso_2017".to_string(),
        "git://mortality-tables/CSO_2017.csv".to_string(),
    );

    let paths = DataPaths::from_config(&data_config).unwrap();

    // Ensure git checkouts
    paths.ensure_git_checkouts().unwrap();

    // Get provenance
    let provenance = paths.get_provenance("cso_2017").unwrap();

    // Verify provenance
    assert_eq!(provenance.source_type, SourceType::Git);
    assert!(provenance.git.is_some());

    let git_prov = provenance.git.as_ref().unwrap();
    assert_eq!(git_prov.commit, commit_sha);
    assert_eq!(git_prov.file_path, "CSO_2017.csv");
    assert_eq!(git_prov.commit_author, "Test User <test@example.com>");
    assert_eq!(git_prov.commit_subject, "Add mortality table data");

    // File hash should be present
    assert_eq!(provenance.file_hash.len(), 64);
}

#[test]
fn test_provenance_with_table_lineage() {
    let temp_dir = TempDir::new().unwrap();

    // Create git repository
    let repo_dir = temp_dir.path().join("tables");
    fs::create_dir(&repo_dir).unwrap();
    let commit_sha = create_test_git_repo(&repo_dir, "base_table.csv", "age,qx\n30,0.001");

    // Configure paths
    let mut data_config = DataConfigRaw::default();
    data_config.git_repos.insert(
        "tables".to_string(),
        GitRepoConfigRaw {
            path: repo_dir.to_str().unwrap().to_string(),
            commit: commit_sha.clone(),
        },
    );
    data_config.paths.insert(
        "base_table".to_string(),
        "git://tables/base_table.csv".to_string(),
    );

    let paths = DataPaths::from_config(&data_config).unwrap();
    paths.ensure_git_checkouts().unwrap();

    // Get provenance
    let provenance = paths.get_provenance("base_table").unwrap();

    // Create table lineage with provenance
    let base_ref = ComponentReference::new("CSO_2017", "2017 CSO Male", Some("2017".to_string()));
    let lineage = TableLineageBuilder::new("Statutory_2024Q1")
        .base(base_ref)
        .source_provenance(provenance.clone())
        .adjustment_order(AdjustmentOrder::MultiplicativeFirst)
        .build();

    // Verify lineage includes provenance
    assert!(lineage.source_provenance.is_some());

    let lineage_prov = lineage.source_provenance.as_ref().unwrap();
    assert_eq!(lineage_prov.source_type, SourceType::Git);
    assert_eq!(lineage_prov.git.as_ref().unwrap().commit, commit_sha);

    // Fingerprint should include provenance
    let fingerprint = lineage.fingerprint();
    assert!(!fingerprint.as_str().is_empty());

    // Audit report should include git metadata
    let report = lineage.audit_report();
    assert!(report.contains("Table Name: Statutory_2024Q1"));
    assert!(report.contains("Source Type: Git"));
    assert!(report.contains(&commit_sha[..8]));
}

#[test]
fn test_filesystem_provenance_workflow() {
    let temp_dir = TempDir::new().unwrap();

    // Create a filesystem file
    let data_dir = temp_dir.path().join("data");
    fs::create_dir(&data_dir).unwrap();
    let file_path = data_dir.join("rates.csv");
    fs::write(&file_path, "rate,value\n0.05,1.0").unwrap();

    // Configure paths
    let mut data_config = DataConfigRaw::default();
    data_config
        .paths
        .insert("rates".to_string(), file_path.to_str().unwrap().to_string());

    let paths = DataPaths::from_config(&data_config).unwrap();

    // Get provenance for filesystem path
    let provenance = paths.get_provenance("rates").unwrap();

    // Verify provenance
    assert_eq!(provenance.source_type, SourceType::Filesystem);
    assert!(provenance.git.is_none());
    assert_eq!(provenance.file_hash.len(), 64);
}

#[test]
fn test_different_commits_have_different_fingerprints() {
    let temp_dir = TempDir::new().unwrap();

    // Create first commit
    let repo_dir = temp_dir.path().join("repo");
    fs::create_dir(&repo_dir).unwrap();
    let commit1 = create_test_git_repo(&repo_dir, "data.csv", "version 1");

    // Create second commit
    let repo = git2::Repository::open(&repo_dir).unwrap();
    let data_file = repo_dir.join("data.csv");
    fs::write(&data_file, "version 2").unwrap();

    let mut index = repo.index().unwrap();
    index.add_path(Path::new("data.csv")).unwrap();
    index.write().unwrap();

    let tree_oid = index.write_tree().unwrap();
    let tree = repo.find_tree(tree_oid).unwrap();

    let head = repo.head().unwrap();
    let parent = repo.find_commit(head.target().unwrap()).unwrap();

    let sig = repo.signature().unwrap();
    let commit2_oid = repo
        .commit(
            Some("HEAD"),
            &sig,
            &sig,
            "Update to version 2",
            &tree,
            &[&parent],
        )
        .unwrap();
    let commit2 = commit2_oid.to_string();

    // Create lineages from both commits
    let create_lineage_for_commit = |commit_sha: &str| {
        let mut data_config = DataConfigRaw::default();
        data_config.git_repos.insert(
            "repo".to_string(),
            GitRepoConfigRaw {
                path: repo_dir.to_str().unwrap().to_string(),
                commit: commit_sha.to_string(),
            },
        );
        data_config
            .paths
            .insert("data".to_string(), "git://repo/data.csv".to_string());

        let paths = DataPaths::from_config(&data_config).unwrap();
        paths.ensure_git_checkouts().unwrap();

        let provenance = paths.get_provenance("data").unwrap();

        TableLineageBuilder::new("Test_Table")
            .base(ComponentReference::new("BASE", "Base", None))
            .source_provenance(provenance)
            .build()
    };

    let lineage1 = create_lineage_for_commit(&commit1);
    let lineage2 = create_lineage_for_commit(&commit2);

    // Fingerprints should differ due to different commits
    let fp1 = lineage1.fingerprint();
    let fp2 = lineage2.fingerprint();

    assert_ne!(
        fp1, fp2,
        "Lineages from different commits should have different fingerprints"
    );
}

#[test]
fn test_provenance_audit_report_completeness() {
    let temp_dir = TempDir::new().unwrap();

    // Create git repository
    let repo_dir = temp_dir.path().join("audit-test");
    fs::create_dir(&repo_dir).unwrap();
    let commit_sha = create_test_git_repo(&repo_dir, "table.csv", "test,data\n1,2");

    // Configure and get provenance
    let mut data_config = DataConfigRaw::default();
    data_config.git_repos.insert(
        "audit-test".to_string(),
        GitRepoConfigRaw {
            path: repo_dir.to_str().unwrap().to_string(),
            commit: commit_sha.clone(),
        },
    );
    data_config.paths.insert(
        "test_table".to_string(),
        "git://audit-test/table.csv".to_string(),
    );

    let paths = DataPaths::from_config(&data_config).unwrap();
    paths.ensure_git_checkouts().unwrap();

    let provenance = paths.get_provenance("test_table").unwrap();

    // Create comprehensive lineage
    let lineage = TableLineageBuilder::new("Audit_Test_Table")
        .base(ComponentReference::new(
            "BASE_2024",
            "Base Table 2024",
            Some("1.0".to_string()),
        ))
        .add_multiplicative(ComponentReference::new(
            "EXP_ADJ",
            "Experience Adjustment",
            Some("2024Q1".to_string()),
        ))
        .notes("Created for regulatory audit testing")
        .source_provenance(provenance)
        .build();

    // Get audit report
    let report = lineage.audit_report();

    // Verify report completeness
    assert!(report.contains("=== Table Lineage Audit Report ==="));
    assert!(report.contains("Table Name: Audit_Test_Table"));
    assert!(report.contains("Base Table:"));
    assert!(report.contains("BASE_2024"));
    assert!(report.contains("Multiplicative Adjustments"));
    assert!(report.contains("Experience Adjustment"));
    assert!(report.contains("Notes:"));
    assert!(report.contains("regulatory audit testing"));
    assert!(report.contains("Source Type: Git"));
    assert!(report.contains("Repository:"));
    assert!(report.contains(&commit_sha));
    assert!(report.contains("Commit Author: Test User"));
    assert!(report.contains("Commit Subject: Add mortality table data"));
    assert!(report.contains("File Hash (SHA-256):"));
    assert!(report.contains("Lineage Fingerprint:"));
}
