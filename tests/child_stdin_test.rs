//! A host such as the MCP server blocks a thread reading its stdin while tools
//! run. A child that inherits that stdin can hang on Windows until the host's
//! read returns (tokensave-dev/tokensave-mcp#78).

use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;
use tokensave_core::{branch, config, worktree};

/// Set only for the helper process, so `--include-ignored` runs skip it.
const HELPER_ENV: &str = "TOKENSAVE_TEST_STDIN_HELPER";
const HELPER: &str = "helper_queries_git_while_stdin_is_read";
/// Far above what a few Git queries need, and below the client timeouts that
/// the hang ran into.
const LIMIT: Duration = Duration::from_secs(30);

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "core.hooksPath=", "-c", "commit.gpgsign=false"])
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .output()
        .expect("run git");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// Runs in the process that `git_queries_finish_while_the_host_reads_stdin`
/// starts, with a repository as its working directory.
#[test]
#[ignore = "started by git_queries_finish_while_the_host_reads_stdin"]
fn helper_queries_git_while_stdin_is_read() {
    if std::env::var_os(HELPER_ENV).is_none() {
        return;
    }
    let (reading, started) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // The parent sends one byte, so the second read is the one that blocks.
        std::io::stdin()
            .read_exact(&mut [0; 1])
            .expect("first byte");
        reading.send(()).expect("report the first read");
        std::io::stdin().read(&mut [0; 1])
    });
    started.recv().expect("reader started");
    // Only the step from the first read to the second is left to wait for.
    std::thread::sleep(Duration::from_millis(500));

    let root = std::env::current_dir().expect("working directory");
    assert!(!config::is_in_gitignore(&root));
    assert!(config::add_to_git_info_exclude(&root));
    assert!(config::is_in_gitignore(&root));
    assert_eq!(branch::current_branch(&root), None);
    assert!(worktree::git_worktree_root(&root).is_some());
    // The reading thread never returns, so do not wait for it.
    std::process::exit(0);
}

#[test]
fn git_queries_finish_while_the_host_reads_stdin() {
    let dir = TempDir::new().expect("temp dir");
    git(dir.path(), &["init", "-q", "-b", "main"]);
    git(
        dir.path(),
        &["commit", "-q", "--allow-empty", "-m", "fixture"],
    );
    git(dir.path(), &["checkout", "-q", "--detach"]);
    // A developer's global excludes may already cover `.tokensave/`.
    git(
        dir.path(),
        &["config", "core.excludesFile", ".git/no-excludes"],
    );

    let mut child = Command::new(std::env::current_exe().expect("test binary"))
        .args([HELPER, "--exact", "--ignored", "--nocapture"])
        .env(HELPER_ENV, "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .spawn()
        .expect("start helper");
    // Taken so that it stays open, and the helper's read blocked, throughout.
    let mut stdin = child.stdin.take().expect("helper stdin");
    stdin.write_all(b"\n").expect("start the helper's reader");
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll helper") {
            break Some(status);
        }
        if started.elapsed() > LIMIT {
            child.kill().expect("stop helper");
            child.wait().expect("reap helper");
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    drop(stdin);
    let status = status.expect("Git queries hung while stdin was being read");
    assert!(status.success(), "{status}");
}
