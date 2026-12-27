//! Rust calls whose form rules out a target with the same name (#159).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::EdgeKind;

fn write(root: &Path, name: &str, content: &str) {
    let path = root.join(name);
    fs::create_dir_all(path.parent().expect("fixture has a parent")).expect("create dir");
    fs::write(path, content).expect("write fixture file");
}

async fn indexed(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    for (name, content) in files {
        write(dir.path(), name, content);
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.index_all().await.expect("index");
    (dir, ts)
}

/// Every `calls` edge as `caller -> callee`, both written as `file::owners::name`.
async fn calls(ts: &TokenSave) -> BTreeSet<String> {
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

const SAME_NAMES: &str = "pub fn panic() {}\npub fn log_it() {}\n\
    pub struct Text;\nimpl Text { pub fn matches(&self) {} }\n";

#[tokio::test]
async fn a_macro_call_does_not_reach_a_function_or_a_method() {
    let (_dir, ts) = indexed(&[
        ("src/names.rs", SAME_NAMES),
        (
            "src/lib.rs",
            "macro_rules! log_it { () => {} }\nlog_it!();\n\
             pub fn go(x: u8) -> bool { log_it!(); matches!(x, 1) || panic!(\"no\") }\n\
             pub fn full() { std::panic!(\"no\") }\n",
        ),
    ])
    .await;
    assert_eq!(calls(&ts).await, edges(&[]));
}

/// The index has no macro definitions, so it cannot tell that this macro calls
/// the function. A link would be a guess from the name.
#[tokio::test]
async fn a_wrapper_macro_does_not_stand_for_the_function_that_it_calls() {
    let (_dir, ts) = indexed(&[(
        "src/lib.rs",
        "macro_rules! log_it { ($text:expr) => { log_it($text) }; }\n\
         fn log_it(_text: &str) {}\n\
         pub fn through_the_macro() { log_it!(\"text\"); }\n\
         pub fn directly() { log_it(\"text\"); }\n",
    )])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&["src/lib.rs::directly -> src/lib.rs::log_it"])
    );
}

#[tokio::test]
async fn calls_in_the_arguments_of_a_macro_keep_their_links() {
    let (_dir, ts) = indexed(&[
        ("src/names.rs", SAME_NAMES),
        (
            "src/lib.rs",
            "fn one() -> u8 { 1 }\nfn two() -> u8 { 2 }\nfn three() -> u8 { 3 }\n\
             fn all(_x: u8) -> bool { true }\n\
             pub fn go() {\n    assert_eq!(one(), 1);\n    \
             assert!(matches!(two(), 2), \"{}\", vec![three()].len());\n    \
             assert!(all(1));\n    panic();\n}\n",
        ),
    ])
    .await;
    assert_eq!(
        calls(&ts).await,
        edges(&[
            "src/lib.rs::go -> src/lib.rs::one",
            "src/lib.rs::go -> src/lib.rs::two",
            "src/lib.rs::go -> src/lib.rs::three",
            "src/lib.rs::go -> src/lib.rs::all",
            "src/lib.rs::go -> src/names.rs::panic",
        ])
    );
}

/// A `#[proc_macro]` function has the name of the macro that it implements.
#[tokio::test]
async fn a_macro_call_reaches_the_function_that_implements_the_macro() {
    let implementation = "/// Makes a table.\n#[proc_macro]\n\
        pub fn table(input: TokenStream) -> TokenStream { input }\n\
        pub fn other(input: TokenStream) -> TokenStream { input }\n";
    let (dir, ts) = indexed(&[
        ("macros/lib.rs", implementation),
        (
            "src/lib.rs",
            "pub fn go() { table!(1); macros::table!(2); other!(3); }\n",
        ),
    ])
    .await;
    let link = edges(&["src/lib.rs::go -> macros/lib.rs::table"]);
    assert_eq!(calls(&ts).await, link);

    // A sync follows the attribute, although the caller does not change.
    write(
        dir.path(),
        "macros/lib.rs",
        &implementation.replace("#[proc_macro]", "#[inline]"),
    );
    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, edges(&[]));
    write(dir.path(), "macros/lib.rs", implementation);
    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, link);
}

#[tokio::test]
async fn a_configuration_condition_calls_nothing() {
    // On statements, in macros that take conditions, and in their arms.
    let (_dir, ts) = indexed(&[
        (
            "src/flags.rs",
            "pub fn all() {}\npub fn any() {}\npub fn not() {}\npub fn cfg() {}\n\
             pub fn derive() {}\npub fn helper() {}\n",
        ),
        (
            "src/lib.rs",
            "pub fn go() {\n    \
             #[cfg(not(windows))]\n    return;\n    \
             #[cfg(any(unix, all(windows, test)))]\n    { #![cfg(not(test))] }\n    \
             cfg_select! { not(debug_assertions) => { helper() } _ => {} }\n    \
             if cfg!(any(unix, not(windows))) {}\n    \
             assert!(cfg!(all(unix, windows)));\n    \
             select! { name: x, arch: all(target_arch = \"arm\", unix), other: 1 }\n    \
             select! { arch: not(any(feature = \"a\", feature = \"b\")) }\n    \
             wrap! { #[cfg(any(unix, windows))] #![cfg(not(unix))] #[derive(Debug)] struct A; }\n\
             }\n",
        ),
    ])
    .await;
    // Code in an arm still counts.
    assert_eq!(
        calls(&ts).await,
        edges(&["src/lib.rs::go -> src/flags.rs::helper"])
    );
}

/// The stored names must not show how the extractor marks the form of a call.
#[tokio::test]
async fn references_are_listed_as_written() {
    let (_dir, ts) = indexed(&[("src/lib.rs", "pub fn go() { std::println!(\"x\"); }\n")]).await;
    let refs = ts.db().get_unresolved_refs().await.expect("references");
    let names: Vec<&str> = refs.iter().map(|r| r.reference_name.as_str()).collect();
    assert_eq!(names, ["std::println"]);
    let (count, found) = ts
        .db()
        .get_call_references_by_name("println", 10)
        .await
        .expect("references by name");
    assert_eq!(count, 1);
    assert_eq!(found[0].reference.reference_name, "std::println");
}

/// The first revisions stored a macro call like the call of a function.
#[tokio::test]
async fn an_index_from_an_earlier_version_loses_its_wrong_links() {
    let (_dir, ts) = indexed(&[
        ("src/names.rs", SAME_NAMES),
        ("src/lib.rs", "pub fn go() { panic!(\"no\") }\n"),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let node = |name: &str| nodes.iter().find(|n| n.name == name).expect("node").clone();
    let (caller, target) = (node("go"), node("panic"));
    let reference = tokensave_core::types::UnresolvedRef {
        from_node_id: caller.id,
        reference_name: "panic".to_string(),
        reference_kind: EdgeKind::Calls,
        line: 0,
        column: 14,
        file_path: caller.file_path,
    };
    let db = ts.db();
    db.clear_unresolved_refs().await.expect("clear");
    db.insert_unresolved_refs(&[reference.clone()])
        .await
        .expect("insert the old reference");
    db.insert_edges(&[tokensave_core::types::Edge {
        source: reference.from_node_id,
        target: target.id,
        kind: EdgeKind::Calls,
        line: Some(0),
        resolved_by: tokensave_core::types::ResolvedBy::from_name("exact-match"),
    }])
    .await
    .expect("insert the wrong edge");
    db.set_metadata("rust_extraction_revision", "2")
        .await
        .expect("set the earlier revision");
    assert_eq!(calls(&ts).await.len(), 1);

    ts.sync().await.expect("sync");
    assert_eq!(calls(&ts).await, edges(&[]));
}
