//! A search match lists the shared function that it calls (#172).

use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::SearchResult;

const LIMIT: usize = 10;

/// A private wrapper in a directory that matches `clone url`. It also calls a
/// private `url` helper, a shared function whose name has no query word, and a
/// test helper with more callers than the shared function.
const WRAPPER: &str = "\
use crate::mock_test::mock_remote_url;
use crate::repo::{format_remote_url, full_name};

pub fn run() {
    remote_url();
}

fn remote_url() {
    format_remote_url();
    full_name();
    check_url_scheme();
    mock_remote_url();
}

fn check_url_scheme() {}
";

const SHARED: &str = "\
/// Builds the address of a repository on its host for the given protocol.
pub fn format_remote_url() {}

pub fn full_name() {}
";

const CALLERS: &str = "\
use crate::mock_test::mock_remote_url;
use crate::repo::{format_remote_url, full_name};

pub fn create() {
    format_remote_url();
    full_name();
    mock_remote_url();
}

pub fn fork() {
    format_remote_url();
    full_name();
    mock_remote_url();
}

pub fn rename() {
    mock_remote_url();
}
";

/// Creates an index in which 40 functions match `url` better than the shared
/// function does, so that its own text does not bring it into the results.
async fn index_fixture() -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    let src = dir.path().join("src");
    fs::create_dir_all(src.join("clone")).expect("create source dirs");
    fs::write(src.join("clone/run.rs"), WRAPPER).expect("write wrapper");
    fs::write(src.join("repo.rs"), SHARED).expect("write shared function");
    fs::write(src.join("callers.rs"), CALLERS).expect("write callers");
    fs::write(src.join("mock_test.rs"), "pub fn mock_remote_url() {}\n")
        .expect("write test helper");
    let pages: String = (0..40)
        .map(|i| format!("pub fn url_{i:02}() {{}}\n"))
        .collect();
    fs::write(src.join("pages.rs"), pages).expect("write other matches");
    fs::write(
        src.join("lib.rs"),
        "mod callers;\nmod clone {\n    mod run;\n}\nmod mock_test;\nmod pages;\nmod repo;\n",
    )
    .expect("write crate root");
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.index_all().await.expect("index");
    (dir, ts)
}

fn names(results: &[SearchResult]) -> Vec<&str> {
    results.iter().map(|hit| hit.node.name.as_str()).collect()
}

fn position(results: &[SearchResult], name: &str) -> Option<usize> {
    results.iter().position(|hit| hit.node.name == name)
}

async fn all_paths(ts: &TokenSave) -> Vec<String> {
    let files = ts.get_all_files().await.expect("list files");
    files.into_iter().map(|file| file.path).collect()
}

#[tokio::test]
async fn shared_function_follows_the_wrapper_that_matches_by_path() {
    let (_dir, ts) = index_fixture().await;

    let results = ts.search("clone url", LIMIT).await.expect("search");

    let names = names(&results);
    let wrapper = position(&results, "remote_url").expect("find the wrapper");
    assert_eq!(
        names.get(wrapper + 1),
        Some(&"format_remote_url"),
        "{names:?}"
    );
    assert_eq!(results[wrapper].score, results[wrapper + 1].score);
    assert_eq!(results.len(), LIMIT);
    assert!(!names.contains(&"full_name"), "no query word: {names:?}");
    assert!(
        !names.contains(&"mock_remote_url"),
        "test helper: {names:?}"
    );
}

#[tokio::test]
async fn a_smaller_limit_keeps_the_first_match() {
    let (_dir, ts) = index_fixture().await;
    let ten = ts.search("clone url", LIMIT).await.expect("search 10");

    let one = ts.search("clone url", 1).await.expect("search 1");

    assert_eq!(names(&one), names(&ten[..1]));
}

#[tokio::test]
async fn a_function_with_one_caller_is_not_treated_as_shared() {
    let (_dir, ts) = index_fixture().await;
    let paths = ["src/clone/run.rs".to_string()];

    let results = ts
        .search_in_paths("remote url", LIMIT, &paths)
        .await
        .expect("search the wrapper file");

    // The helper keeps the place that its own text gives it.
    let wrapper = position(&results, "remote_url").expect("find the wrapper");
    let helper = position(&results, "check_url_scheme").expect("find the helper");
    assert_ne!(results[wrapper].score, results[helper].score);
}

#[tokio::test]
async fn scoped_search_lists_shared_functions_only_from_the_given_paths() {
    let (_dir, ts) = index_fixture().await;
    let mut paths = all_paths(&ts).await;

    let all = ts
        .search_in_paths("clone url", LIMIT, &paths)
        .await
        .expect("search all paths");
    let wrapper = position(&all, "remote_url").expect("find the wrapper");
    assert_eq!(names(&all).get(wrapper + 1), Some(&"format_remote_url"));

    paths.retain(|path| path != "src/repo.rs");
    let without_shared = ts
        .search_in_paths("clone url", LIMIT, &paths)
        .await
        .expect("search without the shared file");
    assert!(position(&without_shared, "remote_url").is_some());
    assert_eq!(position(&without_shared, "format_remote_url"), None);
}

#[tokio::test]
async fn exact_names_keep_their_first_result() {
    let (_dir, ts) = index_fixture().await;
    let paths = all_paths(&ts).await;

    for name in ["remote_url", "format_remote_url", "url_07", "full_name"] {
        let results = ts.search(name, LIMIT).await.expect("search");
        assert_eq!(names(&results).first(), Some(&name));
        let scoped = ts
            .search_in_paths(name, LIMIT, &paths)
            .await
            .expect("search in paths");
        assert_eq!(names(&scoped).first(), Some(&name));
    }
}
