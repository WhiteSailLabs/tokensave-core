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
            && (reference.reference_name == reference_name
                || reference
                    .reference_name
                    .split_once(">::")
                    .is_some_and(|(_, spelling)| spelling == reference_name))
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

async fn index_source(file_name: &str, source: &str) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    let path = dir.path().join(file_name);
    fs::create_dir_all(path.parent().expect("parent")).expect("create parent dir");
    fs::write(&path, source).expect("write fixture file");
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
    let (_dir, ts) = index_source("src/probe/Nested.java", NESTED_SRC).await;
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

const NESTED_RECEIVERS_SRC: &str = r#"package probe;

class Delegate { void ping() {} }

class Receivers {
    void target() {}
    void outer() { this.target(); }

    void local() {
        class Worker {
            Delegate delegate = new Delegate();
            void work() { this.target(1); }
            void useDelegate() { this.delegate.ping(); }
            class Member {
                void work() { this.target(); }
                void target() {}
            }
            void target() {}
            void target(int value) {}
        }
    }

    Runnable[] anonymous() {
        return new Runnable[] {
            new Runnable() { public void run() { this.target(); } void target() {} },
            new Runnable() { public void run() { this.target(); } void target() {} }
        };
    }

    void left() { class Twin { void work() { this.twin(); } void twin() {} } } void right() { class Twin { void work() { this.twin(); } void twin() {} } }

    void blocks(boolean flag) {
        if (flag) { class Twin { void work() { this.twin(); } void twin() {} } } else { class Twin { void work() { this.twin(); } void twin() {} } }
    }
}

class Base {
    void external() {}
    void choice(int value) {}
}

class Fallback {
    void external() {}

    void local() {
        class Worker extends Base {
            void work() { this.external(); }
            void choose() { this.choice(1); }
            void choice(String text) {}
        }
    }
}
"#;

const NESTED_RECEIVERS_PATH: &str = "src/probe/Receivers.java";

async fn caller_ids(ts: &TokenSave, target: &Node) -> Vec<String> {
    ts.get_callers(&target.id, 1)
        .await
        .expect("read callers")
        .into_iter()
        .map(|(caller, _)| caller.id)
        .collect()
}

#[tokio::test]
async fn java_this_calls_belong_to_the_lexical_receiver() {
    let (_dir, ts) = index_source(NESTED_RECEIVERS_PATH, NESTED_RECEIVERS_SRC).await;
    let nodes = ts
        .get_nodes_by_file(NESTED_RECEIVERS_PATH)
        .await
        .expect("read fixture nodes");
    let outer = nodes
        .iter()
        .find(|node| node.name == "outer")
        .expect("outer caller");
    let outer_target = nodes
        .iter()
        .find(|node| node.name == "target" && node.parent_id == outer.parent_id)
        .expect("outer target");
    assert_eq!(caller_ids(&ts, outer_target).await, [outer.id.clone()]);

    let local = nodes
        .iter()
        .find(|node| {
            node.qualified_name.ends_with("::Worker::work")
                && node.qualified_name.contains("Receivers::local")
        })
        .expect("local caller");
    let mut overloads = nodes
        .iter()
        .filter(|node| node.name == "target" && node.parent_id == local.parent_id)
        .collect::<Vec<_>>();
    overloads.sort_by_key(|node| node.start_line);
    assert_eq!(overloads.len(), 2);
    assert!(caller_ids(&ts, overloads[0]).await.is_empty());
    assert_eq!(caller_ids(&ts, overloads[1]).await, [local.id.clone()]);
    let ping = nodes
        .iter()
        .find(|node| node.name == "ping")
        .expect("delegate target");
    let use_delegate = nodes
        .iter()
        .find(|node| node.name == "useDelegate")
        .expect("delegate caller");
    assert_eq!(caller_ids(&ts, ping).await, [use_delegate.id.clone()]);

    let member = nodes
        .iter()
        .find(|node| node.qualified_name.ends_with("::Worker::Member::work"))
        .expect("member caller inside a local class");
    let member_target = nodes
        .iter()
        .find(|node| node.name == "target" && node.parent_id == member.parent_id)
        .expect("member receiver method");
    assert_eq!(caller_ids(&ts, member_target).await, [member.id.clone()]);

    let runs = by_column(&nodes, NodeKind::Method, "run");
    assert_eq!(runs.len(), 2);
    for run in runs {
        let target = nodes
            .iter()
            .find(|node| node.name == "target" && node.parent_id == run.parent_id)
            .expect("anonymous receiver method");
        assert_eq!(caller_ids(&ts, target).await, [run.id]);
    }

    let outer_external = nodes
        .iter()
        .find(|node| node.qualified_name.ends_with("::Fallback::external"))
        .expect("unrelated enclosing method");
    assert!(caller_ids(&ts, outer_external).await.is_empty());

    let wrong_overload = nodes
        .iter()
        .find(|node| node.qualified_name.ends_with("::Worker::choice"))
        .expect("inapplicable overload");
    assert!(caller_ids(&ts, wrong_overload).await.is_empty());
}

const LOCAL_RECEIVER_PATH: &str = "src/probe/P.java";
const LOCAL_RECEIVER_SRC: &str = r#"package probe;
class P {
    void left()  { class Twin { void twin() {} } Twin t = new Twin(); t.twin(); }
    void right() { class Twin { void twin() {} } Twin t = new Twin(); t.twin(); }
    void enclosing() {
        class Twin { void twin() {} }
        Twin t = new Twin();
        class Reader { void invoke() { for (int i = 0; i < 1; i++) { t.twin(); } } }
    }
    void overloaded() {
        class Twin {
            void choose(String s) {}
            void choose(Integer n) {}
        }
        Twin t = new Twin();
        t.choose("value");
    }
}
"#;

async fn assert_local_receiver_callers(ts: &TokenSave, phase: &str) {
    let nodes = ts
        .get_nodes_by_file(LOCAL_RECEIVER_PATH)
        .await
        .expect("read fixture nodes");
    for (scope, caller_path) in [
        ("left", "::P::left"),
        ("right", "::P::right"),
        ("enclosing", "::P::enclosing::Reader::invoke"),
    ] {
        let caller = nodes
            .iter()
            .find(|node| node.qualified_name.ends_with(caller_path))
            .expect("enclosing method");
        let target = nodes
            .iter()
            .find(|node| {
                node.qualified_name
                    .ends_with(&format!("::P::{scope}::Twin::twin"))
            })
            .expect("local method");
        assert_eq!(
            caller_ids(ts, target).await.as_slice(),
            std::slice::from_ref(&caller.id),
            "{phase}: exact callers of {}",
            target.qualified_name
        );
    }
    let overloads: Vec<_> = nodes
        .iter()
        .filter(|node| {
            node.qualified_name
                .ends_with("::P::overloaded::Twin::choose")
        })
        .collect();
    assert_eq!(overloads.len(), 2);
    for target in overloads {
        assert!(
            caller_ids(ts, target).await.is_empty(),
            "{phase}: extractor should leave overloaded call unresolved"
        );
    }
}

#[tokio::test]
async fn java_typed_calls_bind_to_the_lexical_local_class() {
    let (dir, ts) = index_source(LOCAL_RECEIVER_PATH, LOCAL_RECEIVER_SRC).await;
    assert_local_receiver_callers(&ts, "sync").await;
    drop(ts);

    let ts = TokenSave::open_rebuilding_failed_migration(dir.path())
        .await
        .expect("reopen fixture");
    ts.index_all().await.expect("force a rebuild");
    assert_local_receiver_callers(&ts, "forced sync").await;
}

async fn assert_local_class_ids(ts: &TokenSave) -> Vec<String> {
    let nodes = ts
        .get_nodes_by_file(NESTED_RECEIVERS_PATH)
        .await
        .expect("read fixture nodes");
    let mut twins = nodes
        .iter()
        .filter(|node| node.kind == NodeKind::InnerClass && node.name == "Twin")
        .collect::<Vec<_>>();
    twins.sort_by_key(|node| (node.start_line, node.start_column));
    assert_eq!(twins.len(), 4, "two same-line classes per case");
    assert_eq!(twins[0].start_line, twins[1].start_line);
    assert_eq!(twins[2].start_line, twins[3].start_line);
    assert_ne!(twins[0].parent_id, twins[1].parent_id);
    assert_eq!(twins[2].parent_id, twins[3].parent_id);

    let mut ids = Vec::new();
    for twin in twins {
        let work = nodes
            .iter()
            .find(|node| node.name == "work" && node.parent_id.as_deref() == Some(twin.id.as_str()))
            .expect("method in this local class");
        let target = nodes
            .iter()
            .find(|node| node.name == "twin" && node.parent_id == work.parent_id)
            .expect("target in this local class");
        assert_eq!(caller_ids(ts, target).await, [work.id.clone()]);
        ids.extend([twin.id.clone(), work.id.clone(), target.id.clone()]);
    }
    assert_eq!(
        ids.iter().collect::<std::collections::HashSet<_>>().len(),
        ids.len()
    );
    ids
}

#[tokio::test]
async fn java_same_line_local_class_ids_survive_a_forced_rebuild() {
    let (dir, ts) = index_source(NESTED_RECEIVERS_PATH, NESTED_RECEIVERS_SRC).await;
    let initial = assert_local_class_ids(&ts).await;
    drop(ts);
    let ts = TokenSave::open_rebuilding_failed_migration(dir.path())
        .await
        .expect("reopen fixture");
    ts.index_all().await.expect("force a rebuild");
    assert_eq!(assert_local_class_ids(&ts).await, initial);
}
