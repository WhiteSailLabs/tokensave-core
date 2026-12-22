//! An index from before schema v20 must be rebuilt from source after its
//! migration. The migration commits the new version first, so an open that
//! cannot rebuild must leave the work for a later open.

use std::path::{Path, PathBuf};
use std::process::Command;

use tokensave_core::branch;
use tokensave_core::tokensave::{try_acquire_sync_lock, TokenSave};

fn git(root: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args([
            "-c",
            "user.name=TokenSave",
            "-c",
            "user.email=tokensave@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// Indexes `caller -> callee` on `main` with branch tracking.
async fn project(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn caller() { callee(); }\npub fn callee() {}\n",
    )
    .unwrap();
    std::fs::write(root.join(".gitignore"), ".tokensave/\n").unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);
    let index = TokenSave::init(root).await.unwrap();
    index.index_all().await.unwrap();
    assert!(has_call(&index).await);
}

fn set_auto_track(root: &Path, enabled: bool) {
    let mut config = tokensave_core::config::load_config(root).unwrap();
    config.auto_track = enabled;
    tokensave_core::config::save_config(root, &config).unwrap();
}

/// Turns a database back into schema v19 without its call edges, so only a
/// rebuild from source brings the call back.
async fn make_outdated(database: PathBuf) {
    let conn = libsql::Builder::new_local(database)
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap();
    conn.execute_batch(
        "DELETE FROM edges;
         DROP INDEX idx_edges_also_direct;
         ALTER TABLE edges DROP COLUMN also_direct;
         DROP INDEX idx_edges_source_kind_line;
         CREATE INDEX idx_edges_source_kind ON edges(source, kind);
         PRAGMA user_version = 19;",
    )
    .await
    .unwrap();
}

async fn has_call(index: &TokenSave) -> bool {
    let callee = index
        .get_all_nodes()
        .await
        .unwrap()
        .into_iter()
        .find(|node| node.name == "callee")
        .unwrap();
    !index.get_callers(&callee.id, 1).await.unwrap().is_empty()
}

fn default_database(root: &Path) -> PathBuf {
    root.join(".tokensave/tokensave.db")
}

#[tokio::test]
async fn open_rebuilds_an_outdated_index_once() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root).await;
    make_outdated(default_database(root)).await;

    let index = TokenSave::open(root).await.unwrap();
    assert!(has_call(&index).await);
    drop(index);

    // A second rebuild would restore the edges removed here.
    let conn = libsql::Builder::new_local(default_database(root))
        .build()
        .await
        .unwrap()
        .connect()
        .unwrap();
    conn.execute("DELETE FROM edges", ()).await.unwrap();
    drop(conn);
    let index = TokenSave::open(root).await.unwrap();
    assert!(!has_call(&index).await);
}

#[tokio::test]
async fn open_while_another_process_syncs_leaves_the_rebuild_for_later() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root).await;
    make_outdated(default_database(root)).await;

    let lock = try_acquire_sync_lock(root).unwrap();
    let index = TokenSave::open(root).await.unwrap();
    assert!(!has_call(&index).await);
    drop(index);
    drop(lock);

    assert!(has_call(&TokenSave::open(root).await.unwrap()).await);
}

#[tokio::test]
async fn detached_checkout_leaves_the_rebuild_to_the_owning_branch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root).await;
    make_outdated(default_database(root)).await;
    git(root, &["checkout", "-q", "--detach"]);

    for _ in 0..2 {
        let index = TokenSave::open(root).await.unwrap();
        assert!(!has_call(&index).await);
        let warning = index.fallback_warning().unwrap();
        assert!(
            warning.contains("index. This index was built by an older version")
                && warning.contains("'main'"),
            "{warning}"
        );
    }

    git(root, &["checkout", "-q", "main"]);
    let index = TokenSave::open(root).await.unwrap();
    assert!(has_call(&index).await);
    drop(index);
    git(root, &["checkout", "-q", "--detach"]);
    let index = TokenSave::open(root).await.unwrap();
    let warning = index.fallback_warning().unwrap();
    assert!(!warning.contains("older version"), "{warning}");
}

#[tokio::test]
async fn reading_another_branch_leaves_its_rebuild_for_its_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root).await;
    git(root, &["checkout", "-q", "-b", "feature"]);
    drop(TokenSave::open(root).await.unwrap());
    let metadata = tokensave_core::branch_meta::load_branch_meta(&root.join(".tokensave")).unwrap();
    let feature =
        branch::resolve_branch_db_path(&root.join(".tokensave"), "feature", &metadata).unwrap();
    make_outdated(feature).await;
    git(root, &["checkout", "-q", "main"]);

    // Migrates the feature database without a checkout to rebuild it from.
    let index = TokenSave::open_branch(root, "feature").await.unwrap();
    assert!(!has_call(&index).await);
    drop(index);

    git(root, &["checkout", "-q", "feature"]);
    assert!(has_call(&TokenSave::open(root).await.unwrap()).await);
}

#[tokio::test]
async fn untracked_branch_keeps_working_from_an_outdated_index() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root).await;
    set_auto_track(root, false);
    make_outdated(default_database(root)).await;
    git(root, &["checkout", "-q", "-b", "feature"]);

    let index = TokenSave::open(root).await.unwrap();
    assert!(index.fallback_warning().unwrap().contains("older version"));
    drop(index);

    git(root, &["checkout", "-q", "main"]);
    assert!(has_call(&TokenSave::open(root).await.unwrap()).await);
}

#[tokio::test]
async fn a_broken_manifest_delays_the_rebuild_instead_of_failing_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    project(root).await;
    make_outdated(default_database(root)).await;
    let manifest = root.join(".tokensave/project.json");
    std::fs::write(&manifest, "{ not json").unwrap();

    for _ in 0..2 {
        let index = TokenSave::open(root).await.unwrap();
        assert!(!has_call(&index).await);
    }

    std::fs::remove_file(&manifest).unwrap();
    assert!(has_call(&TokenSave::open(root).await.unwrap()).await);
}
