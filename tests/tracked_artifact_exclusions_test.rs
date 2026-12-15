use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;
use tokensave_core::config::{load_config, save_config};
use tokensave_core::tokensave::TokenSave;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(root: &Path, path: &str, body: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}

#[tokio::test]
async fn tracked_source_overrides_only_default_artifact_exclusions() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    git(&root, &["init", "-q"]);
    let tracked = [
        (
            "src/main/java/example/target/Source.java",
            "package example.target; class Source {}",
        ),
        ("src/build/pipeline.py", "def pipeline(): pass"),
        ("vendor/library/lib.rs", "pub fn vendored() {}"),
        ("out/retained.rs", "pub fn retained() {}"),
        ("bin/script.py", "def main(): pass"),
    ];
    for (path, body) in tracked {
        write(&root, path, body);
        git(&root, &["add", "--", path]);
    }
    let excluded = [
        ("src/build/output.py", false),
        ("target/output.py", false),
        ("vendor/library/generated.py", false),
        ("src/build/explicit/private.py", true),
        ("out/ignored.py", true),
        ("target/oversize.py", true),
        ("target/.hidden/private.py", true),
        ("target/deleted.py", true),
        ("vendor/node_modules/external.py", true),
    ];
    for (path, stage) in excluded {
        write(&root, path, "def skipped(): pass");
        if stage {
            git(&root, &["add", "--", path]);
        }
    }
    write(&root, "target/oversize.py", &"#".repeat(2048));
    write(&root, ".gitignore", "/out/ignored.py\n");
    fs::remove_file(root.join("target/deleted.py")).unwrap();

    let mut config = load_config(&root).unwrap();
    config.exclude.push("**/explicit".into());
    config.max_file_size = 1024;
    save_config(&root, &config).unwrap();
    let index = TokenSave::init(&root).await.unwrap();
    index.index_all().await.unwrap();
    for (path, _) in tracked {
        assert!(index.db().get_file(path).await.unwrap().is_some(), "{path}");
    }
    for (path, _) in excluded {
        assert!(index.db().get_file(path).await.unwrap().is_none(), "{path}");
    }
    let watched = index.watch_directories(&root, 100).unwrap();
    assert!(watched.contains(&root.join("src/build")));
    assert!(!watched.contains(&root.join("target")));

    let staged_later = "target/later.py";
    write(&root, staged_later, "def later(): pass");
    assert!(index
        .check_file_staleness(&[staged_later.into()])
        .await
        .is_empty());
    git(&root, &["add", "--", staged_later]);
    index.sync_if_stale(&[staged_later.into()]).await.unwrap();
    assert!(index.db().get_file(staged_later).await.unwrap().is_some());
    git(&root, &["rm", "--cached", "--", staged_later]);
    index.sync_if_stale(&[staged_later.into()]).await.unwrap();
    assert!(index.db().get_file(staged_later).await.unwrap().is_none());

    git(&root, &["add", "--", staged_later]);
    assert!(index
        .sync()
        .await
        .unwrap()
        .added_paths
        .contains(&staged_later.to_owned()));
    git(&root, &["rm", "--cached", "--", staged_later]);
    let result = index.sync().await.unwrap();
    assert!(result.removed_paths.contains(&staged_later.to_owned()));

    config.git_ignore = false;
    config.exclude.push("**/vendor/**".into());
    save_config(&root, &config).unwrap();
    let index = TokenSave::open(&root).await.unwrap();
    index.sync().await.unwrap();
    assert!(index.db().get_file(tracked[0].0).await.unwrap().is_some());
    assert!(index.db().get_file(tracked[2].0).await.unwrap().is_none());
    assert!(index
        .db()
        .get_file("target/output.py")
        .await
        .unwrap()
        .is_none());
}
