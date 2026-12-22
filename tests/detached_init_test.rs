//! A detached checkout must not be indexed under a branch it does not match
//! (tokensave-dev/tokensave-core#57).

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;
use tokensave_core::branch_meta::load_branch_meta;
use tokensave_core::config::get_tokensave_dir;
use tokensave_core::tokensave::TokenSave;

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "core.hooksPath=", "-c", "commit.gpgsign=false"])
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn commit(dir: &Path, source: &str) {
    fs::write(dir.join("lib.rs"), source).expect("write source");
    git(dir, &["add", "lib.rs"]);
    git(dir, &["commit", "-q", "-m", "fixture"]);
}

/// A repository whose `main` declares `on_main`, with HEAD detached there.
fn detached_repository() -> TempDir {
    let dir = TempDir::new().expect("temp dir");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    commit(dir.path(), "pub fn on_main() {}\n");
    git(dir.path(), &["checkout", "-q", "--detach"]);
    dir
}

async fn names(ts: &TokenSave) -> Vec<String> {
    let nodes = ts.get_all_nodes().await.expect("nodes");
    nodes.into_iter().map(|node| node.name).collect()
}

#[tokio::test]
async fn divergent_detached_head_is_not_published_as_the_default_branch() {
    let dir = detached_repository();
    let root = dir.path();
    commit(root, "pub fn pinned_only() {}\n");

    let ts = TokenSave::init(root).await.expect("init");
    ts.index_all().await.expect("index");
    drop(ts);

    assert!(load_branch_meta(&get_tokensave_dir(root)).is_none());
    let error = TokenSave::open_read_only(root, Some("main"))
        .await
        .err()
        .expect("main has no index");
    assert!(error.to_string().contains("no branch tracking"), "{error}");
    let detached = TokenSave::open_read_only(root, None).await.expect("open");
    assert_eq!(detached.serving_branch(), None);
    assert!(names(&detached).await.contains(&"pinned_only".to_string()));
    drop(detached);

    // Attached again, the explicit name stays refused until a sync refreshes
    // the single index from the branch.
    git(root, &["switch", "-q", "main"]);
    assert!(TokenSave::open_read_only(root, Some("main")).await.is_err());
    let ts = TokenSave::open(root).await.expect("reopen");
    ts.sync().await.expect("sync");
    let names = names(&ts).await;
    assert!(names.contains(&"on_main".to_string()), "{names:?}");
    assert!(!names.contains(&"pinned_only".to_string()), "{names:?}");
}

#[tokio::test]
async fn detached_head_at_the_default_branch_tip_keeps_its_name() {
    let dir = detached_repository();
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.index_all().await.expect("index");
    drop(ts);

    let main = TokenSave::open_read_only(dir.path(), Some("main"))
        .await
        .expect("main is indexed");
    assert!(names(&main).await.contains(&"on_main".to_string()));

    let fallback = TokenSave::open_read_only(dir.path(), None)
        .await
        .expect("open detached");
    let warning = fallback.fallback_warning().expect("fallback is reported");
    assert!(
        warning.contains("detached HEAD") && warning.contains("'main'"),
        "{warning}"
    );
}

#[tokio::test]
async fn divergent_detached_init_drops_metadata_of_an_earlier_index() {
    let dir = detached_repository();
    let root = dir.path();
    drop(TokenSave::init(root).await.expect("init on main"));
    assert!(load_branch_meta(&get_tokensave_dir(root)).is_some());

    commit(root, "pub fn pinned_only() {}\n");
    drop(TokenSave::init(root).await.expect("init detached"));
    assert!(load_branch_meta(&get_tokensave_dir(root)).is_none());
}

#[tokio::test]
async fn detached_handle_follows_the_checkout_and_names_the_default_branch() {
    let dir = detached_repository();
    let root = dir.path();
    commit(root, "pub fn pinned_only() {}\n");
    let ts = TokenSave::init(root).await.expect("init");
    ts.index_all().await.expect("index");

    git(root, &["switch", "-q", "-c", "other"]);
    ts.sync().await.expect("sync another branch");
    assert!(load_branch_meta(&get_tokensave_dir(root)).is_none());

    git(root, &["switch", "-q", "main"]);
    ts.sync().await.expect("sync main");
    let names = names(&ts).await;
    assert!(names.contains(&"on_main".to_string()), "{names:?}");
    assert!(!names.contains(&"pinned_only".to_string()), "{names:?}");
    let meta = load_branch_meta(&get_tokensave_dir(root)).expect("named");
    assert_eq!(meta.default_branch, "main");
}

#[tokio::test]
async fn syncing_the_default_branch_names_the_index_and_enables_tracking() {
    let dir = detached_repository();
    let root = dir.path();
    commit(root, "pub fn pinned_only() {}\n");
    let ts = TokenSave::init(root).await.expect("init");
    ts.index_all().await.expect("index");
    drop(ts);

    git(root, &["switch", "-q", "main"]);
    let ts = TokenSave::open(root).await.expect("open main");
    ts.sync().await.expect("sync main");
    ts.sync().await.expect("sync main again on the same handle");
    drop(ts);

    git(root, &["switch", "-q", "-c", "feature"]);
    commit(root, "pub fn on_feature() {}\n");
    let ts = TokenSave::open(root).await.expect("open feature");
    ts.sync().await.expect("sync feature");
    drop(ts);
    let main = TokenSave::open_read_only(root, Some("main"))
        .await
        .expect("main is named");
    let names = names(&main).await;
    assert!(names.contains(&"on_main".to_string()), "{names:?}");
    assert!(!names.contains(&"on_feature".to_string()), "{names:?}");
}

#[tokio::test]
async fn detached_reinit_keeps_metadata_when_no_default_branch_is_known() {
    let dir = TempDir::new().expect("temp dir");
    let root = dir.path();
    git(root, &["init", "-q", "-b", "trunk"]);
    commit(root, "pub fn on_trunk() {}\n");
    drop(TokenSave::init(root).await.expect("init on trunk"));
    git(root, &["checkout", "-q", "--detach"]);
    drop(TokenSave::init(root).await.expect("init detached"));
    assert!(load_branch_meta(&get_tokensave_dir(root)).is_some());
}

#[tokio::test]
async fn handle_older_than_a_detached_reinit_does_not_name_its_index() {
    let dir = detached_repository();
    let root = dir.path();
    git(root, &["switch", "-q", "main"]);
    let old = TokenSave::init(root).await.expect("init main");
    old.index_all().await.expect("index main");

    git(root, &["checkout", "-q", "--detach"]);
    commit(root, "pub fn pinned_only() {}\n");
    drop(TokenSave::init(root).await.expect("init detached"));
    let _ = old.sync().await;
    assert!(load_branch_meta(&get_tokensave_dir(root)).is_none());
}

#[tokio::test]
async fn a_handle_from_before_the_index_was_named_does_not_write_another_branch() {
    let dir = detached_repository();
    let root = dir.path();
    commit(root, "pub fn pinned_only() {}\n");
    let ts = TokenSave::init(root).await.expect("init");
    ts.index_all().await.expect("index");
    drop(ts);

    git(root, &["switch", "-q", "-c", "feature"]);
    commit(root, "pub fn on_feature() {}\n");
    let old = TokenSave::open(root).await.expect("open feature unnamed");
    git(root, &["switch", "-q", "main"]);
    let main = TokenSave::open(root).await.expect("open main");
    main.sync().await.expect("sync main");
    assert!(load_branch_meta(&get_tokensave_dir(root)).is_some());

    git(root, &["switch", "-q", "feature"]);
    assert!(TokenSave::is_initialized(root));
    // Tracking a second branch gives each branch its own database.
    drop(TokenSave::open(root).await.expect("track feature"));
    assert!(old.sync().await.is_err());
    let names = names(&main).await;
    assert!(!names.contains(&"on_feature".to_string()), "{names:?}");
}
