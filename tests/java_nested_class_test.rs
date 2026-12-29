//! Regression tests for local and anonymous classes in Java methods,
//! constructors and initializers (tokensave-dev/tokensave-cli#1437 and #118).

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

const SHADOWED_MEMBER_SRC: &str = r#"package probe;
class C {
    static class Twin { void twin() {} }
    Twin f = new Twin();
    void m() {
        class Twin { void twin() {} }
        f.twin();
    }
}
"#;

const OTHER_METHOD_SRC: &str = r#"package probe;
class E {
    static class Twin { void twin() {} }
    void m() {
        Twin value = new Twin();
        value.twin();
    }
    void n() { class Twin { void twin() {} } }
}
"#;

const DECLARATION_ORDER_SRC: &str = r#"package probe;
class Order {
    static class Twin { void twin() {} }
    void m() {
        Twin a = new Twin();
        a.twin();
        class Twin { void twin() {} }
        Twin b = new Twin();
        b.twin();
    }
}
"#;

const SIBLING_BLOCK_SRC: &str = r#"package probe;
class Other { void twin() {} }
class Blocks {
    void m() {
        {
            class Twin { void twin() {} }
            Twin value = new Twin();
            value.twin(); // local
        }
        {
            Other value = new Other();
            value.twin(); // top-level
        }
    }
}
"#;

async fn assert_java_receiver_edges(
    ts: &TokenSave,
    path: &str,
    source: &str,
    caller: &str,
    expected: &[(&str, &[&str])],
    phase: &str,
) {
    let nodes = ts
        .get_nodes_by_file(path)
        .await
        .expect("read fixture nodes");
    let find = |name: &str| {
        let full_name = format!("{path}::{name}");
        nodes
            .iter()
            .find(|node| node.qualified_name == full_name)
            .unwrap_or_else(|| panic!("{phase}: missing {full_name}"))
    };
    let caller = find(caller);
    for (target, site) in expected {
        let target = find(target);
        let actual = ts.get_incoming_edges(&target.id).await.expect("read edges");
        let mut actual: Vec<_> = actual
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Calls)
            .map(|edge| (edge.source.as_str(), edge.line))
            .collect();
        let mut expected: Vec<_> = site
            .iter()
            .map(|site| {
                let line = source
                    .lines()
                    .position(|line| line.trim() == *site)
                    .expect("expected call site in fixture");
                (caller.id.as_str(), Some(line as u32))
            })
            .collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            actual, expected,
            "{phase}: callers of {}",
            target.qualified_name
        );
    }
}

#[tokio::test]
async fn java_member_calls_survive_local_type_shadowing() {
    let cases = [
        (
            "src/probe/C.java",
            SHADOWED_MEMBER_SRC,
            "C::m",
            &[
                ("C::Twin::twin", &["f.twin();"][..]),
                ("C::m::Twin::twin", &[][..]),
            ],
        ),
        (
            "src/probe/E.java",
            OTHER_METHOD_SRC,
            "E::m",
            &[
                ("E::Twin::twin", &["value.twin();"][..]),
                ("E::n::Twin::twin", &[][..]),
            ],
        ),
        (
            "src/probe/Order.java",
            DECLARATION_ORDER_SRC,
            "Order::m",
            &[
                ("Order::Twin::twin", &["a.twin();"][..]),
                ("Order::m::Twin::twin", &["b.twin();"][..]),
            ],
        ),
        (
            "src/probe/Blocks.java",
            SIBLING_BLOCK_SRC,
            "Blocks::m",
            &[
                ("Blocks::m::Twin::twin", &["value.twin(); // local"][..]),
                ("Other::twin", &["value.twin(); // top-level"][..]),
            ],
        ),
    ];
    for (path, source, caller, expected) in cases {
        let (dir, ts) = index_source(path, source).await;
        assert_java_receiver_edges(&ts, path, source, caller, expected, "sync").await;
        drop(ts);

        let ts = TokenSave::open_rebuilding_failed_migration(dir.path())
            .await
            .expect("reopen fixture");
        ts.index_all().await.expect("force a rebuild");
        assert_java_receiver_edges(&ts, path, source, caller, expected, "forced sync").await;
    }
}

const WORKER_RECEIVER_SRC: &str = r#"package probe;
class N {
    Object chained() {
        class Worker { void go() {} static void helper() {} Worker self() { return this; } }
        new Worker().go();
        Worker.helper();
        Worker w = new Worker();
        w.self().go();
        return w;
    }
}
"#;

const SHADOWED_TYPE_RECEIVER_SRC: &str = r#"package probe;
class Shadow {
    static class Twin { void twin() {} static void s() {} }

    void m() {
        new Twin().twin(); // member
        Twin.s(); // member
        class Twin {
            void twin() {}
            static void s() {}
            Twin self() { return this; }
        }
        new Twin().twin(); // local
        Twin.s(); // local
        Twin w = new Twin();
        w.self().twin();
    }
}
"#;

const QUALIFIED_THIS_RECEIVER_SRC: &str = r#"package probe;
class Qualified {
    Object nested() {
        class Worker {
            void go() {}

            Runnable task() {
                return new Runnable() {
                    public void run() {
                        Worker.this.go();
                    }
                };
            }
        }
        return new Worker();
    }
}
"#;

#[tokio::test]
async fn java_local_receivers_bind_construction_static_and_qualified_this() {
    let cases = [
        (
            "src/probe/N.java",
            WORKER_RECEIVER_SRC,
            "N::chained",
            &[
                (
                    "N::chained::Worker::go",
                    &["new Worker().go();", "w.self().go();"][..],
                ),
                ("N::chained::Worker::helper", &["Worker.helper();"][..]),
                ("N::chained::Worker::self", &["w.self().go();"][..]),
            ][..],
        ),
        (
            "src/probe/Shadow.java",
            SHADOWED_TYPE_RECEIVER_SRC,
            "Shadow::m",
            &[
                ("Shadow::Twin::twin", &["new Twin().twin(); // member"][..]),
                ("Shadow::Twin::s", &["Twin.s(); // member"][..]),
                (
                    "Shadow::m::Twin::twin",
                    &["new Twin().twin(); // local", "w.self().twin();"][..],
                ),
                ("Shadow::m::Twin::s", &["Twin.s(); // local"][..]),
                ("Shadow::m::Twin::self", &["w.self().twin();"][..]),
            ][..],
        ),
        (
            "src/probe/Qualified.java",
            QUALIFIED_THIS_RECEIVER_SRC,
            "Qualified::nested::Worker::task::<anonymous>::run",
            &[("Qualified::nested::Worker::go", &["Worker.this.go();"][..])][..],
        ),
    ];
    for (path, source, caller, expected) in cases {
        let (dir, ts) = index_source(path, source).await;
        assert_java_receiver_edges(&ts, path, source, caller, expected, "sync").await;
        drop(ts);

        let ts = TokenSave::open_rebuilding_failed_migration(dir.path())
            .await
            .expect("reopen fixture");
        ts.index_all().await.expect("force a rebuild");
        assert_java_receiver_edges(&ts, path, source, caller, expected, "forced sync").await;
    }
}

const BASE_RECEIVER_SRC: &str = r#"package probe;
class Base {
    void baseMethod() {}
    static void sbase() {}
    void withArgument(int value) {}
}
"#;

const UNRELATED_BASE_RECEIVER_SRC: &str = r#"package other;
class Base {
    void baseMethod() {}
    static void sbase() {}
}
"#;

const INHERITED_RECEIVER_SRC: &str = r#"package probe;
class F {
    void viaNew() {
        class Worker extends Base { void go() {} }
        new Worker().baseMethod(); // inherited creation
    }

    void viaStatic() {
        class Worker extends Base { void go() {} }
        Worker.sbase();
    }

    void viaVar() {
        class Worker extends Base { void go() {} }
        Worker w = new Worker();
        w.baseMethod();
        w.withArgument(1);
    }

    void override() {
        class Worker extends Base { @Override void baseMethod() {} }
        new Worker().baseMethod(); // override
    }

    void noSuperclass() {
        class Worker {}
        new Worker().baseMethod(); // unresolved
    }
}

class Other {
    void baseMethod() {}
    static void sbase() {}
}
"#;

async fn assert_inherited_receiver_calls(ts: &TokenSave, phase: &str) {
    let nodes = ts.get_all_nodes().await.expect("read fixture nodes");
    let find = |name: &str| {
        nodes
            .iter()
            .find(|node| node.qualified_name == name)
            .unwrap_or_else(|| panic!("{phase}: missing {name}"))
    };
    let cases = [
        (
            "src/probe/Base.java::Base::baseMethod",
            &[
                ("viaNew", "new Worker().baseMethod(); // inherited creation"),
                ("viaVar", "w.baseMethod();"),
            ][..],
        ),
        (
            "src/probe/Base.java::Base::sbase",
            &[("viaStatic", "Worker.sbase();")][..],
        ),
        (
            "src/probe/F.java::F::override::Worker::baseMethod",
            &[("override", "new Worker().baseMethod(); // override")][..],
        ),
        ("src/probe/F.java::Other::baseMethod", &[][..]),
        ("src/probe/F.java::Other::sbase", &[][..]),
        ("src/other/Base.java::Base::baseMethod", &[][..]),
        ("src/other/Base.java::Base::sbase", &[][..]),
        (
            "src/probe/Base.java::Base::withArgument",
            &[("viaVar", "w.withArgument(1);")][..],
        ),
    ];
    for (target, sites) in cases {
        let target_node = find(target);
        let edges = ts
            .get_incoming_edges(&target_node.id)
            .await
            .expect("read edges");
        let mut actual: Vec<_> = edges
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Calls)
            .map(|edge| (edge.source.as_str(), edge.line))
            .collect();
        let mut expected: Vec<_> = sites
            .iter()
            .map(|(caller, site)| {
                let caller = find(&format!("src/probe/F.java::F::{caller}"));
                let line = INHERITED_RECEIVER_SRC
                    .lines()
                    .position(|line| line.trim() == *site)
                    .expect("expected call site in fixture");
                (caller.id.as_str(), Some(line as u32))
            })
            .collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{phase}: callers of {target}");
    }
}

#[tokio::test]
async fn java_local_receivers_resolve_inherited_methods() {
    let dir = TempDir::new().expect("create temp dir");
    let package = dir.path().join("src").join("probe");
    fs::create_dir_all(&package).expect("create source directory");
    fs::write(package.join("Base.java"), BASE_RECEIVER_SRC).expect("write superclass");
    fs::write(package.join("F.java"), INHERITED_RECEIVER_SRC).expect("write receiver cases");
    let other_package = dir.path().join("src").join("other");
    fs::create_dir(&other_package).expect("create second package");
    fs::write(other_package.join("Base.java"), UNRELATED_BASE_RECEIVER_SRC)
        .expect("write same-named type in another package");

    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    assert_inherited_receiver_calls(&ts, "sync").await;
    drop(ts);

    let ts = TokenSave::open_rebuilding_failed_migration(dir.path())
        .await
        .expect("reopen fixture");
    ts.index_all().await.expect("force a rebuild");
    assert_inherited_receiver_calls(&ts, "forced sync").await;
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

#[tokio::test]
async fn initializer_classes_own_their_calls_with_and_without_a_lambda() {
    let source = r#"class C {
    Object field = new Object() { void inField() { t(); } };
    { Object o = new Object() { void inInstanceBlock() { t(); } }; }
    static { Object o = new Object() { void inStaticBlock() { t(); } }; }
    { class InInstanceBlock { void m() { t(); } } }
    static { class InStaticBlock { void m() { t(); } } }
    static void t() {}
    { int noClass = 0; }
}
"#;
    let (dir, ts) = index_source("C.java", source).await;
    let mut expected = [
        "field::<anonymous>::inField",
        "<init>:2::<anonymous>::inInstanceBlock",
        "<static_init>:3::<anonymous>::inStaticBlock",
        "<init>:4::InInstanceBlock::m",
        "<static_init>:5::InStaticBlock::m",
    ]
    .map(|suffix| format!("C.java::C::{suffix}"));
    expected.sort();
    for with_lambda in [false, true] {
        if with_lambda {
            let edited = source.replace("Object o =", "Runnable r = () -> {}; Object o =");
            fs::write(dir.path().join("C.java"), edited).expect("add lambdas");
            ts.sync().await.expect("sync changed initializers");
        }
        let mut callers = caller_names(&ts, "t").await;
        callers.sort();
        assert_eq!(callers, expected);
        let nodes = ts.get_all_nodes().await.expect("indexed nodes");
        assert_eq!(
            nodes
                .iter()
                .filter(|n| n.kind == NodeKind::InitBlock)
                .count(),
            4
        );
        assert_eq!(
            nodes
                .iter()
                .filter(|n| n.kind == NodeKind::InnerClass)
                .count(),
            5
        );
    }
}

#[tokio::test]
async fn nested_initializer_classes_stay_with_their_own_field_or_block() {
    let (_dir, ts) = index_source(
        "Outer.java",
        r#"class Outer {
    Object first = new Object() {
        Object child = new Object() { void inChild() { target(); } };
        { class Local { void call() { target(); } } }
    }, second = new Object() { void inSecond() { target(); } };
    static void target() {}
}"#,
    )
    .await;
    let mut callers = caller_names(&ts, "target").await;
    callers.sort();
    assert_eq!(
        callers,
        [
            "Outer.java::Outer::first::<anonymous>::<init>:3::Local::call",
            "Outer.java::Outer::first::<anonymous>::child::<anonymous>::inChild",
            "Outer.java::Outer::second::<anonymous>::inSecond",
        ]
    );
}

#[test]
fn anonymous_initializer_keeps_direct_calls_and_contains_local_classes() {
    let result = JavaExtractor.extract(
        "C.java",
        r#"class C {
    Object field = new Object() {
        { setup(); class Worker { void run() { work(); } } }
    };
    void setup() {}
    void work() {}
}"#,
    );
    let outer = node_by_qualified_name(&result, "C.java::C::field::<anonymous>");
    let block = node_by_qualified_name(&result, "C.java::C::field::<anonymous>::<init>:2");
    let worker = node_by_qualified_name(&result, "C.java::C::field::<anonymous>::<init>:2::Worker");
    assert!(contains(&result, outer, block));
    assert!(contains(&result, block, worker));
    assert!(owns_call(&result, outer, "setup"));
    assert!(!owns_call(&result, block, "setup"));
    assert!(!owns_call(&result, outer, "work"));
}

#[tokio::test]
async fn qualified_outer_call_climbs_past_the_declaring_field() {
    let (_dir, ts) = index_source(
        "C.java",
        r#"class C {
    private void helper() {}
    Object field = new Object() { void run() { C.this.helper(); } };
}"#,
    )
    .await;
    assert_eq!(
        caller_names(&ts, "helper").await,
        ["C.java::C::field::<anonymous>::run"]
    );
}

#[test]
fn initializer_with_a_class_keeps_its_local_enum() {
    let result = JavaExtractor.extract(
        "C.java",
        "class C {\n    { enum E { A; void run() {} } class Local {} }\n}",
    );
    let block = node_by_qualified_name(&result, "C.java::C::<init>:1");
    let local_enum = node_by_qualified_name(&result, "C.java::C::<init>:1::E");
    assert!(contains(&result, block, local_enum));
    node_by_qualified_name(&result, "C.java::C::<init>:1::E::run");
    node_by_qualified_name(&result, "C.java::C::<init>:1::Local");
}

#[tokio::test]
async fn local_enums_own_their_calls_in_every_enclosing_body() {
    for (header, footer) in [("{", "}"), ("static {", "}"), ("void m() {", "}")] {
        let source = format!(
            r#"class C {{
    static void outer() {{}}
    {header}
        enum E {{
            A;
            void hit() {{}}
            Runnable viaLambda = () -> C.outer();
            Runnable viaClass = new Runnable() {{ public void run() {{ hit(); }} }};
        }}
        class Local {{}}
    {footer}
}}
"#
        );
        let (_dir, ts) = index_source("C.java", &source).await;
        let outer = caller_names(&ts, "outer").await;
        assert_eq!(outer.len(), 1, "{header} {outer:?}");
        assert!(outer[0].ends_with("::E::viaLambda"), "{header} {outer:?}");
        let hit = caller_names(&ts, "hit").await;
        assert_eq!(hit.len(), 1, "{header} {hit:?}");
        assert!(
            hit[0].ends_with("::E::viaClass::<anonymous>::run"),
            "{header} {hit:?}"
        );
    }
}

#[tokio::test]
async fn local_class_in_an_initializer_resolves_overloads_through_this() {
    let (_dir, ts) = index_source(
        "C.java",
        r#"class C {
    {
        class Local {
            void hit(int x) {}
            void hit(boolean x) {}
            void run() { this.hit(1); }
        }
    }
}"#,
    )
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    for (signature, expected) in [("hit(int x)", 1), ("hit(boolean x)", 0)] {
        let target = nodes
            .iter()
            .find(|n| {
                n.signature
                    .as_deref()
                    .is_some_and(|s| s.contains(signature))
            })
            .expect("overload");
        let callers = ts.get_callers(&target.id, 1).await.expect("callers");
        assert_eq!(callers.len(), expected, "{signature}");
    }
}

#[tokio::test]
async fn local_enum_keeps_a_member_enum_on_the_same_line() {
    let (_dir, ts) = index_source(
        "C.java",
        "class C { enum E { MEMBER } void f() { enum E { LOCAL } } }",
    )
    .await;
    let mut enums: Vec<_> = ts
        .get_all_nodes()
        .await
        .expect("nodes")
        .into_iter()
        .filter(|n| n.kind == NodeKind::Enum)
        .map(|n| n.qualified_name)
        .collect();
    enums.sort();
    assert_eq!(enums, ["C.java::C::E", "C.java::C::f::E"]);
}

#[tokio::test]
async fn initializer_with_a_class_keeps_local_record_calls() {
    let (_dir, ts) = index_source(
        "C.java",
        r#"class C {
    static void target() {}
    { record R() { void run() { C.target(); } } class Local {} }
}"#,
    )
    .await;
    let callers = caller_names(&ts, "target").await;
    assert_eq!(callers.len(), 1, "{callers:?}");
    assert!(callers[0].ends_with("::run"), "{callers:?}");
}

#[tokio::test]
async fn local_types_keep_the_calls_that_no_member_of_theirs_owns() {
    let (_dir, ts) = index_source(
        "C.java",
        r#"class C {
    static int value() { return 1; }
    static void target() {}
    void f() {
        interface I { Runnable R = () -> C.target(); }
        enum E { A(C.value()); E(int n) {} }
    }
}"#,
    )
    .await;
    assert_eq!(caller_names(&ts, "target").await, ["C.java::C::f"]);
    assert_eq!(caller_names(&ts, "value").await, ["C.java::C::f"]);
}

#[tokio::test]
async fn record_methods_in_an_initializer_with_a_class_reach_each_other() {
    let (_dir, ts) = index_source(
        "C.java",
        r#"class C {
    { record R() { void hit() {} void run() { this.hit(); } } class Local {} }
}"#,
    )
    .await;
    assert_eq!(caller_names(&ts, "hit").await, ["C.java::C::run"]);
}

#[tokio::test]
async fn enum_constant_body_call_does_not_bind_to_an_enum_overload() {
    let (_dir, ts) = index_source(
        "E.java",
        r#"class Host {
    void f() {
        class Local {
            enum E {
                A { void hit(int x) {} void run() { this.hit(1); } };
                void hit(long x) {}
                void hit(boolean x) {}
            }
        }
    }
}"#,
    )
    .await;
    for node in ts.get_all_nodes().await.expect("nodes") {
        let signature = node.signature.as_deref().unwrap_or_default();
        if node.name == "hit" && (signature.contains("long") || signature.contains("boolean")) {
            let callers = ts.get_callers(&node.id, 1).await.expect("callers");
            assert!(callers.is_empty(), "{signature}: {callers:?}");
        }
    }
}

#[tokio::test]
async fn local_enum_field_initializers_and_constant_arguments_keep_their_members() {
    let (_dir, ts) = index_source(
        "C.java",
        r#"class C {
    static int size() { return 1; }
    static void lazy() {}
    static void target() {}
    void f() {
        enum Mode {
            SAVE(new Runnable() { public void run() { C.target(); } });
            final int size = C.size();
            final Runnable later = () -> C.lazy();
            Mode(Runnable action) {}
        }
    }
}"#,
    )
    .await;
    assert_eq!(caller_names(&ts, "size").await, ["C.java::C::f"]);
    let lazy = caller_names(&ts, "lazy").await;
    assert_eq!(lazy.len(), 1, "{lazy:?}");
    assert!(lazy[0].ends_with("::Mode::later"), "{lazy:?}");
    let callers = caller_names(&ts, "target").await;
    assert_eq!(callers.len(), 1, "{callers:?}");
    assert!(callers[0].ends_with("::run"), "{callers:?}");
}

#[tokio::test]
async fn local_enum_initializer_blocks_keep_their_eager_calls() {
    let (_dir, ts) = index_source(
        "Host.java",
        r#"class Host {
    static void register() {}
    static void prepare() {}
    static void later() {}
    void install() {
        enum Mode {
            DEFAULT;
            static { Host.register(); Runnable r = () -> Host.later(); }
            { Host.prepare(); }
        }
    }
}"#,
    )
    .await;
    assert_eq!(
        caller_names(&ts, "register").await,
        ["Host.java::Host::install"]
    );
    assert_eq!(
        caller_names(&ts, "prepare").await,
        ["Host.java::Host::install"]
    );
    let later = caller_names(&ts, "later").await;
    assert_eq!(later.len(), 1, "{later:?}");
    assert!(later[0].contains("::Mode::<static_init>"), "{later:?}");
}

#[tokio::test]
async fn local_interface_constant_keeps_its_anonymous_class() {
    let (_dir, ts) = index_source(
        "Host.java",
        r#"class Base { public void run() {} }
class Host {
    void install() {
        interface Defaults { Base TASK = new Base() { public void run() { super.run(); } }; }
    }
}"#,
    )
    .await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let base = nodes
        .iter()
        .find(|n| n.qualified_name == "Host.java::Base::run")
        .expect("Base.run");
    let callers = ts.get_callers(&base.id, 1).await.expect("callers");
    let callers: Vec<_> = callers.iter().map(|(n, _)| &n.qualified_name).collect();
    assert_eq!(
        callers,
        ["Host.java::Host::install::Defaults::<anonymous>::run"]
    );
}
