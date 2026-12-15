use std::fs;
use std::path::Path;
use std::process::Command;

use tokensave_core::config::{save_config, TokenSaveConfig};
use tokensave_core::tokensave::{TokenSave, TrackedFileSkipReason, TrackedFileSkipReport};

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "core.hooksPath="])
        .args(args)
        .current_dir(root)
        .output()
        .expect("git is required for tracked-file diagnostics");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn write(root: &Path, path: &str, content: &str) {
    let absolute = root.join(path);
    fs::create_dir_all(absolute.parent().unwrap()).unwrap();
    fs::write(absolute, content).unwrap();
}

async fn report(project: &TokenSave, include_paths: bool) -> TrackedFileSkipReport {
    project
        .tracked_file_skip_report(include_paths)
        .await
        .unwrap()
        .expect("the checkout should have a tracked-file report")
}

#[tokio::test]
async fn tracked_file_reasons_agree_after_index_and_sync_and_in_read_only_status() {
    use TrackedFileSkipReason::*;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    git(root, &["init", "-q", "-b", "main"]);
    write(root, ".gitignore", "excluded-by-git.py\n");
    write(root, ".hidden/source.py", "def hidden(): pass\n");
    write(root, "build/blocked/code.py", "def blocked(): pass\n");
    write(
        root,
        "build/source.py",
        "def tracked_build_package(): pass\n",
    );
    write(root, "docs/sample.customartifact", "literal text\n");
    write(root, "excluded-by-git.py", "def ignored(): pass\n");
    write(root, "missing.py", "def absent(): pass\n");
    write(
        root,
        "node_modules/plugin/code.js",
        "function dependency() {}\n",
    );
    write(root, "target/oversize.py", &"#".repeat(256));
    write(root, "src/main.py", "def main(): pass\n");
    write(root, "unknown.unknownfmt", "unknown format\n");
    git(
        root,
        &[
            "add",
            "--force",
            "--",
            ".hidden",
            "build",
            "docs",
            "excluded-by-git.py",
            "missing.py",
            "node_modules",
            "src",
            "target",
            "unknown.unknownfmt",
        ],
    );
    fs::remove_file(root.join("missing.py")).unwrap();

    let mut config = TokenSaveConfig {
        max_file_size: 128,
        ..TokenSaveConfig::default()
    };
    config.exclude.push("build/blocked".to_string());
    config
        .artifact_extensions
        .push("customartifact".to_string());
    save_config(root, &config).unwrap();

    let project = TokenSave::init(root).await.unwrap();
    project.index_all().await.unwrap();
    let full = report(&project, true).await;
    let reasons: Vec<_> = full
        .files
        .iter()
        .map(|file| (file.path.as_str(), file.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            (".hidden/source.py", OutsideScanScope),
            ("build/blocked/code.py", UserExclude),
            ("excluded-by-git.py", IgnoredOrUnreachable),
            ("node_modules/plugin/code.js", DefaultExclude),
            ("target/oversize.py", SizeLimit),
            ("unknown.unknownfmt", UnsupportedFormat),
        ]
    );
    assert_eq!(full.files[1].detail.as_deref(), Some("build/blocked"));
    assert_eq!(full.files[3].detail.as_deref(), Some("**/node_modules/**"));
    assert_eq!(
        full.files[4].detail.as_deref(),
        Some("256 bytes exceeds 128 bytes")
    );
    assert_eq!(
        full.files[5].detail.as_deref(),
        Some("Extension .unknownfmt")
    );
    let summary = report(&project, false).await;
    assert!(summary.files.is_empty());
    assert_eq!(summary.counts.len(), reasons.len());
    assert!(summary.counts.values().all(|count| *count == 1));
    assert_eq!(summary.counts, full.counts);

    write(root, "src/pending.py", "def pending(): pass\n");
    git(root, &["add", "--", "src/pending.py"]);
    let readonly = TokenSave::open_read_only(root, None).await.unwrap();
    let pending = report(&readonly, true).await;
    assert_eq!(pending.counts.get(&MissingIndexEntry), Some(&1));
    assert!(pending
        .files
        .iter()
        .any(|file| file.path == "src/pending.py" && file.reason == MissingIndexEntry));
    drop(readonly);

    project.sync().await.unwrap();
    assert_eq!(report(&project, true).await, full);
    let readonly = TokenSave::open_read_only(root, None).await.unwrap();
    assert_eq!(report(&readonly, true).await, full);

    git(root, &["symbolic-ref", "HEAD", "refs/heads/other"]);
    assert!(readonly
        .tracked_file_skip_report(false)
        .await
        .unwrap()
        .is_none());
}
