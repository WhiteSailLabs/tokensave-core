//! Regression tests for Java classes declared inside method bodies: local
//! classes and anonymous classes (tokensave-dev/tokensave-cli#1437).

use std::fs;
use tempfile::TempDir;
use tokensave_core::extraction::{JavaExtractor, LanguageExtractor};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, ExtractionResult, Node, NodeKind};

const NESTED_SRC: &str = r#"package probe;

final class Targets {
    static void memberBody() {}
    static void localBody() {}
    static void anonymousBody() {}
    static void constructorBody() {}
}

final class Nested {
    Nested() {
        Runnable task = new Runnable() {
            @Override
            public void run() {
                Targets.constructorBody();
            }
        };
    }

    static final class Member {
        void work() {
            Targets.memberBody();
        }
    }

    static Object local() {
        class Worker {
            void work() {
                Targets.localBody();
            }
        }
        return new Worker();
    }

    static Runnable anonymous() {
        return new Runnable() {
            @Override
            public void run() {
                Targets.anonymousBody();
            }
        };
    }
}
"#;

fn node_by_qualified_name<'a>(result: &'a ExtractionResult, qualified_name: &str) -> &'a Node {
    result
        .nodes
        .iter()
        .find(|node| node.qualified_name == qualified_name)
        .unwrap_or_else(|| {
            panic!(
                "{qualified_name} not found in {:?}",
                result
                    .nodes
                    .iter()
                    .map(|node| &node.qualified_name)
                    .collect::<Vec<_>>()
            )
        })
}

fn owns_call(result: &ExtractionResult, from: &Node, reference_name: &str) -> bool {
    result.unresolved_refs.iter().any(|reference| {
        reference.from_node_id == from.id
            && reference.reference_kind == EdgeKind::Calls
            && reference.reference_name == reference_name
    })
}

fn contains(result: &ExtractionResult, parent: &Node, child: &Node) -> bool {
    result.edges.iter().any(|edge| {
        edge.kind == EdgeKind::Contains && edge.source == parent.id && edge.target == child.id
    })
}

#[test]
fn java_local_and_anonymous_classes_own_their_methods_and_calls() {
    let result = JavaExtractor.extract("Nested.java", NESTED_SRC);

    // Control: a named member class already owns its method and call.
    let member = node_by_qualified_name(&result, "Nested.java::Nested::Member");
    let member_work = node_by_qualified_name(&result, "Nested.java::Nested::Member::work");
    assert!(contains(&result, member, member_work));
    assert!(owns_call(&result, member_work, "Targets.memberBody"));

    for (enclosing, class_name, method_name, call) in [
        ("local", "Worker", "work", "Targets.localBody"),
        ("anonymous", "<anonymous>", "run", "Targets.anonymousBody"),
        ("Nested", "<anonymous>", "run", "Targets.constructorBody"),
    ] {
        let enclosing =
            node_by_qualified_name(&result, &format!("Nested.java::Nested::{enclosing}"));
        let class = node_by_qualified_name(
            &result,
            &format!("{}::{class_name}", enclosing.qualified_name),
        );
        let method =
            node_by_qualified_name(&result, &format!("{}::{method_name}", class.qualified_name));
        assert_eq!(class.kind, NodeKind::InnerClass);
        assert_eq!(method.kind, NodeKind::Method);
        assert!(contains(&result, enclosing, class));
        assert!(contains(&result, class, method));
        assert!(
            owns_call(&result, method, call),
            "{method_name} must own {call}"
        );
        assert!(
            !owns_call(&result, enclosing, call),
            "{} must not own {call}",
            enclosing.name
        );
    }
}

async fn index_nested_source() -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    let path = dir.path().join("src/probe/Nested.java");
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent dir");
    fs::write(&path, NESTED_SRC).expect("write fixture file");
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    (dir, ts)
}

async fn caller_names(ts: &TokenSave, target_name: &str) -> Vec<String> {
    let target = ts
        .get_all_nodes()
        .await
        .expect("get all nodes")
        .into_iter()
        .find(|node| node.kind == NodeKind::Method && node.name == target_name)
        .unwrap_or_else(|| panic!("method {target_name} not found"));
    ts.get_callers(&target.id, 1)
        .await
        .expect("callers")
        .into_iter()
        .map(|(node, _)| node.qualified_name)
        .collect()
}

#[tokio::test]
async fn java_calls_inside_local_and_anonymous_classes_resolve_to_their_targets() {
    let (_dir, ts) = index_nested_source().await;
    let prefix = "src/probe/Nested.java::Nested";

    for (target, caller) in [
        ("memberBody", format!("{prefix}::Member::work")),
        ("localBody", format!("{prefix}::local::Worker::work")),
        (
            "anonymousBody",
            format!("{prefix}::anonymous::<anonymous>::run"),
        ),
        (
            "constructorBody",
            format!("{prefix}::Nested::<anonymous>::run"),
        ),
    ] {
        let callers = caller_names(&ts, target).await;
        assert_eq!(callers, vec![caller], "callers of {target}");
    }
}

/// Two anonymous classes whose declarations, and their `run()` overrides,
/// share one physical line. Each `run()` calls a different target.
const SAME_LINE_SRC: &str = r#"package probe;

final class Targets {
    static void first() {}
    static void second() {}
}

final class Pair {
    static Runnable[] pair() {
        return new Runnable[] { new Runnable() { @Override public void run() { Targets.first(); } }, new Runnable() { @Override public void run() { Targets.second(); } } };
    }
}
"#;

const SAME_LINE_PATH: &str = "src/probe/Pair.java";

/// Nodes of `kind` named `name`, ordered by column.
fn by_column(nodes: &[Node], kind: NodeKind, name: &str) -> Vec<Node> {
    let mut found: Vec<Node> = nodes
        .iter()
        .filter(|node| node.kind == kind && node.name == name)
        .cloned()
        .collect();
    found.sort_by_key(|node| node.start_column);
    found
}

/// Checks the graph of `SAME_LINE_SRC` and returns the IDs of the two
/// anonymous classes and the two `run()` methods, left to right.
async fn assert_same_line_anonymous_classes(ts: &TokenSave) -> Vec<String> {
    let nodes = ts
        .get_nodes_by_file(SAME_LINE_PATH)
        .await
        .expect("nodes of file");
    let classes = by_column(&nodes, NodeKind::InnerClass, "<anonymous>");
    let runs = by_column(&nodes, NodeKind::Method, "run");
    assert_eq!(classes.len(), 2, "anonymous classes: {classes:#?}");
    assert_eq!(runs.len(), 2, "run methods: {runs:#?}");
    assert_ne!(classes[0].id, classes[1].id);
    assert_ne!(runs[0].id, runs[1].id);
    let line = classes[0].start_line;
    assert!(
        classes
            .iter()
            .chain(&runs)
            .all(|node| node.start_line == line),
        "fixture must keep both classes and both run() on one line"
    );
    assert!(classes[0].start_column < runs[0].start_column);
    assert!(runs[0].start_column < classes[1].start_column);
    assert!(classes[1].start_column < runs[1].start_column);

    let pair = nodes
        .iter()
        .find(|node| node.kind == NodeKind::Method && node.name == "pair")
        .expect("pair method");

    // The database stores containment as `parent_id` rather than as
    // `Contains` edges.
    for (index, (class, run)) in classes.iter().zip(&runs).enumerate() {
        assert_eq!(
            class.parent_id.as_deref(),
            Some(pair.id.as_str()),
            "parent of class {index}"
        );
        assert_eq!(
            run.parent_id.as_deref(),
            Some(class.id.as_str()),
            "parent of run {index}"
        );
    }

    for (target, run) in [("first", &runs[0]), ("second", &runs[1])] {
        let target = nodes
            .iter()
            .find(|node| node.kind == NodeKind::Method && node.name == target)
            .unwrap_or_else(|| panic!("method {target} not found"));
        let callers: Vec<String> = ts
            .get_callers(&target.id, 1)
            .await
            .expect("callers")
            .into_iter()
            .map(|(node, _)| node.id)
            .collect();
        assert_eq!(callers, vec![run.id.clone()], "callers of {}", target.name);
    }

    classes
        .iter()
        .chain(&runs)
        .map(|node| node.id.clone())
        .collect()
}

#[test]
fn java_anonymous_classes_on_one_line_get_distinct_ids() {
    let result = JavaExtractor.extract(SAME_LINE_PATH, SAME_LINE_SRC);
    let classes = by_column(&result.nodes, NodeKind::InnerClass, "<anonymous>");
    let runs = by_column(&result.nodes, NodeKind::Method, "run");
    assert_eq!(classes.len(), 2);
    assert_eq!(runs.len(), 2);
    assert_ne!(classes[0].id, classes[1].id);
    assert_ne!(runs[0].id, runs[1].id);
    for (class, run, call) in [
        (&classes[0], &runs[0], "Targets.first"),
        (&classes[1], &runs[1], "Targets.second"),
    ] {
        assert!(contains(&result, class, run));
        assert!(
            owns_call(&result, run, call),
            "{call} must belong to its run"
        );
    }
    assert!(!owns_call(&result, &runs[0], "Targets.second"));
    assert!(!owns_call(&result, &runs[1], "Targets.first"));
}

#[tokio::test]
async fn java_anonymous_classes_on_one_line_keep_their_calls_after_forced_sync() {
    let dir = TempDir::new().expect("create temp dir");
    let path = dir.path().join(SAME_LINE_PATH);
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent dir");
    fs::write(&path, SAME_LINE_SRC).expect("write fixture file");

    let initial_ids = {
        let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
        ts.sync().await.expect("sync tokensave");
        assert_same_line_anonymous_classes(&ts).await
    };

    // The engine path behind `tokensave sync --force`: reopen the project,
    // rebuilding a database whose migration fails, then run a full index.
    let ts = TokenSave::open_rebuilding_failed_migration(dir.path())
        .await
        .expect("reopen tokensave");
    ts.index_all().await.expect("forced full index");
    let forced_ids = assert_same_line_anonymous_classes(&ts).await;

    assert_eq!(
        forced_ids, initial_ids,
        "IDs must be stable across forced sync"
    );
}
