//! Rust calls where an inline module, usually `tests`, declares a function
//! with the same name as the one called (tokensave-dev/tokensave-benchmarks#50).

use std::collections::BTreeSet;
use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::EdgeKind;

/// Puts a declaration far from the calls below it, so that line distance
/// favours the same-named function in the inline module.
fn filler() -> String {
    "// filler\n".repeat(250)
}

/// Every `calls` edge as `caller -> callee`, both written as `file::owners::name`.
async fn calls(files: &[(&str, String)]) -> BTreeSet<String> {
    let dir = TempDir::new().expect("create temp dir");
    for (name, content) in files {
        let path = dir.path().join(name);
        fs::create_dir_all(path.parent().expect("fixture has a parent")).expect("create dir");
        fs::write(path, content).expect("write fixture file");
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let label = |id: &str| {
        let node = nodes.iter().find(|node| node.id == id).expect("edge node");
        node.qualified_name.clone()
    };
    ts.db()
        .get_edges_by_kind(EdgeKind::Calls)
        .await
        .expect("calls edges")
        .iter()
        .map(|edge| format!("{} -> {}", label(&edge.source), label(&edge.target)))
        .collect()
}

fn edges(expected: &[&str]) -> BTreeSet<String> {
    expected.iter().map(|edge| (*edge).to_string()).collect()
}

#[tokio::test]
async fn production_call_skips_a_same_named_test() {
    let path = format!(
        "pub fn expand_tilde() {{}}\n{}pub fn expand() {{ expand_tilde(); }}\n\
         #[cfg(test)]\nmod tests {{\n    use crate::path;\n    #[test]\n    \
         fn expand_tilde() {{ path::expand_tilde(); }}\n}}\n",
        filler()
    );
    let found = calls(&[
        ("src/lib.rs", "pub mod path;\n".into()),
        ("src/path.rs", path),
    ])
    .await;
    assert_eq!(
        found,
        edges(&[
            "src/path.rs::expand -> src/path.rs::expand_tilde",
            "src/path.rs::tests::expand_tilde -> src/path.rs::expand_tilde",
        ])
    );
}

#[tokio::test]
async fn super_path_from_a_same_named_test_reaches_the_parent_module() {
    let path = format!(
        "pub fn fold_lines() {{}}\n{}#[cfg(test)]\nmod tests {{\n    #[test]\n    \
         fn fold_lines() {{ super::fold_lines(); }}\n}}\n",
        filler()
    );
    let found = calls(&[("src/lib.rs", path)]).await;
    assert_eq!(
        found,
        edges(&["src/lib.rs::tests::fold_lines -> src/lib.rs::fold_lines"])
    );
}

#[tokio::test]
async fn call_inside_the_module_still_reaches_its_own_function() {
    let path = format!(
        "fn helper() {{}}\n{}mod tests {{\n    fn helper() {{}}\n    \
         fn check() {{ helper(); }}\n    mod nested {{\n        use super::*;\n        \
         fn deep() {{ helper(); }}\n    }}\n}}\n",
        filler()
    );
    let found = calls(&[("src/lib.rs", path)]).await;
    assert_eq!(
        found,
        edges(&[
            "src/lib.rs::tests::check -> src/lib.rs::tests::helper",
            "src/lib.rs::tests::nested::deep -> src/lib.rs::tests::helper",
        ])
    );
}

#[tokio::test]
async fn imports_from_the_inline_module_still_resolve_to_it() {
    for import in [
        "use imp::run;",
        "pub use self::imp::*;",
        "use imp::{run, stop};",
    ] {
        let main = format!(
            "mod other;\n{import}\npub fn start() {{ run(); }}\nmod imp {{\n    \
             pub fn run() {{}}\n    pub fn stop() {{}}\n}}\n"
        );
        let found = calls(&[
            ("src/lib.rs", main),
            ("src/other.rs", "pub fn run() {}\n".into()),
        ])
        .await;
        assert_eq!(
            found,
            edges(&["src/lib.rs::start -> src/lib.rs::imp::run"]),
            "{import}"
        );
    }
}

#[tokio::test]
async fn import_in_a_function_body_still_resolves_to_the_inline_module() {
    let main = "mod other;\npub fn start() {\n    use imp::run;\n    run();\n}\n\
                mod imp {\n    pub fn run() {}\n}\n";
    let found = calls(&[
        ("src/lib.rs", main.into()),
        ("src/other.rs", "pub fn run() {}\n".into()),
    ])
    .await;
    assert_eq!(found, edges(&["src/lib.rs::start -> src/lib.rs::imp::run"]));
}

#[tokio::test]
async fn path_to_a_reexport_does_not_bind_to_a_method() {
    let found = calls(&[
        ("src/lib.rs", "mod events;\nmod job;\nmod user;\n".into()),
        (
            "src/events/mod.rs",
            "mod registry;\npub use registry::dispatch;\n".into(),
        ),
        (
            "src/events/registry.rs",
            "pub struct Registry;\nimpl Registry {\n    pub fn dispatch(&self) {}\n}\n\
             pub fn dispatch() {}\n"
                .into(),
        ),
        ("src/job.rs", "pub fn dispatch() {}\n".into()),
        (
            "src/user.rs",
            "pub fn run() { crate::events::dispatch(); }\n".into(),
        ),
    ])
    .await;
    assert!(
        !found
            .iter()
            .any(|edge| edge.ends_with("Registry::dispatch")),
        "{found:?}"
    );
}
