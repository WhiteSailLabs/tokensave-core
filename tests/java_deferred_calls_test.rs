//! Java deferred invocation and method reference regressions.
use std::fs;

use tempfile::TempDir;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{Edge, EdgeKind, Node, NodeKind};

const SOURCE: &str = r#"package probe;

class Targets {
    static void same() {}
    static void lambdaBody() {}
    static void deeplyNested() {}
    static void referenceBody() {}
    static void unused() {}
    static void ordinary() {}
    static void inConstructor() {}
    static void inInitializer() {}
    static void inField() {}
    static void inInstanceInitializer() {}
    static void inLocalClass() {}
    static void inAnonymousClass() {}
}

class Parent { void inherited() {} void overloaded(int n) {} }
class Example extends Parent {
    void sameLine() { Targets.same(); Runnable later = () -> Targets.same(); }
    Runnable lambda() { return () -> Targets.lambdaBody(); }
    void pick(int n) {}
    void pick(String s) {}
    void lambdaOverload() { Runnable r = () -> pick(1); }
    Runnable reference() { return Targets::referenceBody; }
    void immediate() { Targets.ordinary(); }
    void nested() { Runnable outer = () -> {
        Runnable inner = () -> Targets.deeplyNested();
        class Local { void body() { Targets.inLocalClass(); } }
        Runnable anonymous = new Runnable() { public void run() { Targets.inAnonymousClass(); } };
    }; }
    Example() { Runnable r = () -> Targets.inConstructor(); }
    static { Runnable r = () -> Targets.inInitializer(); }
    Runnable field = () -> Targets.inField();
    { Runnable r = () -> Targets.inInstanceInitializer(); }
    void self() { Runnable r = () -> this.self(); }
    void leaf(int n) {}
    void viaThis() { java.util.function.IntConsumer ref = this::leaf; }
    void viaSuper() { Runnable ref = super::inherited; }
    void viaLocal() {
        class Worker { void localTarget() {} }
        Worker worker = new Worker();
        Runnable ref = worker::localTarget;
    }
    void viaValue(Targets arg) { Object unknown = null; Runnable ref = unknown::unused; }
    Runnable viaTypedValue(Parent arg) { return arg::inherited; }
    void overloaded(String s) {}
    void overloadRef() { java.util.function.Consumer<String> ref = this::overloaded; }
    void constructorRefs() {
        java.util.function.Supplier<Single> single = Single::new;
        java.util.function.Supplier<Implicit> implicit = Implicit::new;
        java.util.function.Supplier<Several> several = Several::new;
    }
}
class Single { Single() {} }
class Implicit {}
class Several { Several() {} Several(int n) {} }
"#;

async fn index() -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create fixture directory");
    fs::write(dir.path().join("Example.java"), SOURCE).expect("write fixture");
    let ts = TokenSave::init(dir.path()).await.expect("init project");
    ts.sync().await.expect("sync project");
    (dir, ts)
}

fn find<'a>(nodes: &'a [Node], suffix: &str) -> &'a Node {
    let mut matches = nodes
        .iter()
        .filter(|node| node.qualified_name.ends_with(suffix));
    let node = matches.next().unwrap_or_else(|| panic!("missing {suffix}"));
    assert!(matches.next().is_none(), "ambiguous node {suffix}");
    node
}

fn line(source: &str) -> Option<u32> {
    Some(
        SOURCE
            .lines()
            .position(|line| line.contains(source))
            .expect("fixture line") as u32,
    )
}

async fn incoming(ts: &TokenSave, target: &Node) -> Vec<Edge> {
    ts.get_incoming_edges(&target.id)
        .await
        .expect("read incoming edges")
}

#[tokio::test]
async fn java_immediate_and_deferred_calls_coexist_on_the_same_line() {
    let (_dir, ts) = index().await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let caller = find(&nodes, "::Example::sameLine");
    let target = find(&nodes, "::Targets::same");
    let edges = incoming(&ts, target).await;
    let mut kinds: Vec<_> = edges
        .iter()
        .filter(|edge| edge.source == caller.id && edge.line == line("void sameLine()"))
        .map(|edge| edge.kind.as_str())
        .collect();
    kinds.sort_unstable();
    assert_eq!(kinds, ["calls", "deferred_calls"]);
    let (_, refs) = ts
        .get_call_references_by_name("same", 10)
        .await
        .expect("call references");
    assert_eq!(refs.len(), 2);
    assert!(refs
        .iter()
        .all(|site| site.resolved_targets.iter().any(|(id, _)| id == &target.id)));
}

#[tokio::test]
async fn java_bare_call_in_lambda_resolves_to_the_matching_overload() {
    let (_dir, ts) = index().await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let caller = find(&nodes, "::Example::lambdaOverload");
    let target = nodes
        .iter()
        .find(|node| {
            node.qualified_name.ends_with("::Example::pick")
                && node.signature.as_deref() == Some("void pick(int n)")
        })
        .expect("integer overload");
    let edges = ts
        .get_outgoing_edges(&caller.id)
        .await
        .expect("outgoing edges");
    let calls: Vec<_> = edges
        .iter()
        .filter(|edge| matches!(edge.kind, EdgeKind::Calls | EdgeKind::DeferredCalls))
        .map(|edge| (edge.target.as_str(), edge.kind, edge.line))
        .collect();

    assert_eq!(
        calls,
        [(target.id.as_str(), EdgeKind::DeferredCalls, line("pick(1)"))]
    );
}

#[tokio::test]
async fn java_nested_lambdas_keep_the_enclosing_caller_and_call_line() {
    let (_dir, ts) = index().await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    for (target, caller, spelling, kind) in [
        (
            "deeplyNested",
            "::Example::nested",
            "Targets.deeplyNested();",
            "deferred_calls",
        ),
        (
            "inConstructor",
            "::Example::Example",
            "Targets.inConstructor();",
            "deferred_calls",
        ),
        (
            "inInitializer",
            "::<static_init>:",
            "Targets.inInitializer();",
            "deferred_calls",
        ),
        (
            "inField",
            "::Example::field",
            "Targets.inField();",
            "deferred_calls",
        ),
        (
            "inInstanceInitializer",
            "::<init>:",
            "Targets.inInstanceInitializer();",
            "deferred_calls",
        ),
        (
            "inLocalClass",
            "::Local::body",
            "Targets.inLocalClass();",
            "calls",
        ),
        (
            "inAnonymousClass",
            "::<anonymous>::run",
            "Targets.inAnonymousClass();",
            "calls",
        ),
    ] {
        let caller = if caller.ends_with(':') {
            nodes
                .iter()
                .find(|node| node.qualified_name.contains(caller))
                .expect("initializer")
        } else {
            find(&nodes, caller)
        };
        let target = find(&nodes, &format!("::Targets::{target}"));
        let edges = incoming(&ts, target).await;
        let sites: Vec<_> = edges
            .iter()
            .filter(|edge| edge.kind.as_str().ends_with("calls"))
            .map(|edge| (edge.source.as_str(), edge.kind.as_str(), edge.line))
            .collect();
        assert_eq!(
            sites,
            [(caller.id.as_str(), kind, line(spelling))],
            "{}",
            target.name
        );
    }
}

#[tokio::test]
async fn java_deferred_edges_are_visible_to_callers_and_callees() {
    let (_dir, ts) = index().await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    for (caller, target, kind) in [
        (
            "::Example::lambda",
            "::Targets::lambdaBody",
            "deferred_calls",
        ),
        ("::Example::immediate", "::Targets::ordinary", "calls"),
    ] {
        let caller = find(&nodes, caller);
        let target = find(&nodes, target);
        let callers = ts.get_callers(&target.id, 1).await.expect("callers");
        assert!(callers
            .iter()
            .any(|(node, edge)| node.id == caller.id && edge.kind.as_str() == kind));
        let callees = ts.get_callees(&caller.id, 1).await.expect("callees");
        assert!(callees
            .iter()
            .any(|(node, edge)| node.id == target.id && edge.kind.as_str() == kind));
    }
}

#[tokio::test]
async fn java_deferred_calls_and_method_references_prevent_dead_code() {
    let (_dir, ts) = index().await;
    let dead = ts
        .find_dead_code(&[NodeKind::Method], true, true)
        .await
        .expect("dead code");
    let names: Vec<_> = dead.iter().map(|node| node.name.as_str()).collect();
    assert!(names.contains(&"unused"));
    assert!(!names.contains(&"lambdaBody"), "{names:?}");
    assert!(!names.contains(&"referenceBody"), "{names:?}");
}

#[tokio::test]
async fn java_deferred_recursion_and_fan_in_exclude_deferred_edges() {
    let (_dir, ts) = index().await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let caller = find(&nodes, "::Example::self");
    let immediate = ts
        .get_call_edges_with_lines(None)
        .await
        .expect("recursion inputs");
    assert!(!immediate
        .iter()
        .any(|(source, target, _)| source == &caller.id && target == &caller.id));
    let rankings = ts
        .get_complexity_ranked(Some(&NodeKind::Method), None, 100)
        .await
        .expect("rankings");
    for (name, expected) in [("lambdaBody", 0), ("ordinary", 1), ("same", 1)] {
        let (_, _, _, fan_in, _) = rankings
            .iter()
            .find(|(node, ..)| node.name == name)
            .expect("ranked method");
        assert_eq!(*fan_in, expected, "{name}");
    }
}

#[tokio::test]
async fn java_method_references_bind_only_unambiguous_members() {
    let (_dir, ts) = index().await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    for (target, callers) in [
        ("::Targets::referenceBody", &["::Example::reference"][..]),
        ("::Example::leaf", &["::Example::viaThis"][..]),
        (
            "::Parent::inherited",
            &["::Example::viaSuper", "::Example::viaTypedValue"][..],
        ),
        ("::Worker::localTarget", &["::Example::viaLocal"][..]),
        ("::Single::Single", &["::Example::constructorRefs"][..]),
        ("::Implicit", &["::Example::constructorRefs"][..]),
        ("::Parent::overloaded", &[][..]),
        ("::Example::overloaded", &[][..]),
        ("::Targets::unused", &[][..]),
    ] {
        let target = find(&nodes, target);
        let edges = incoming(&ts, target).await;
        let mut actual: Vec<_> = edges
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Uses)
            .map(|edge| edge.source.as_str())
            .collect();
        let mut expected: Vec<_> = callers
            .iter()
            .map(|caller| find(&nodes, caller).id.as_str())
            .collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(actual, expected, "{}", target.qualified_name);
    }
    let constructor_refs = find(&nodes, "::Example::constructorRefs");
    assert!(ts
        .get_outgoing_edges(&constructor_refs.id)
        .await
        .expect("constructor references")
        .iter()
        .filter(|edge| edge.kind == EdgeKind::Uses)
        .all(|edge| {
            !nodes
                .iter()
                .any(|node| node.id == edge.target && node.name == "Several")
        }));
    let reference_body = find(&nodes, "::Targets::referenceBody");
    let callers = ts
        .get_callers(&reference_body.id, 1)
        .await
        .expect("method callers");
    assert!(callers.is_empty());
}

#[tokio::test]
async fn java_nested_constructor_reference_rebinds_after_incremental_sync() {
    let dir = TempDir::new().expect("create fixture directory");
    let p = dir.path().join("p");
    let q = dir.path().join("q");
    fs::create_dir(&p).expect("create package p");
    fs::create_dir(&q).expect("create package q");
    fs::write(
        p.join("Caller.java"),
        r#"package p;
import q.*;
import java.util.function.Supplier;
class Caller extends Outer<String> {
    Supplier<Object> build() {
        return Outer<String>.Inner::new;
    }
}
"#,
    )
    .expect("write caller");
    let outer = "public class Outer<T> { public class Inner { public Inner() {} } }";
    fs::write(q.join("Outer.java"), format!("package q; {outer}")).expect("write imported type");
    let ts = TokenSave::init(dir.path()).await.expect("init project");
    ts.sync().await.expect("initial sync");

    async fn assert_reference(ts: &TokenSave, package: &str) {
        let nodes = ts.get_all_nodes().await.expect("nodes");
        let caller = find(&nodes, "::Caller::build");
        let target = find(
            &nodes,
            &format!("{package}/Outer.java::Outer::Inner::Inner"),
        );
        assert_eq!(target.kind, NodeKind::Constructor);
        let edges = ts.get_outgoing_edges(&caller.id).await.expect("edges");
        let uses: Vec<_> = edges
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Uses)
            .map(|edge| edge.target.as_str())
            .collect();
        assert_eq!(
            uses,
            [target.id.as_str()],
            "resolve through package {package}"
        );
    }

    assert_reference(&ts, "q").await;
    fs::write(p.join("Outer.java"), format!("package p; {outer}")).expect("write local type");
    ts.sync().await.expect("incremental sync");
    assert_reference(&ts, "p").await;
    ts.index_all().await.expect("full rebuild");
    assert_reference(&ts, "p").await;
}

#[tokio::test]
async fn java_same_line_initializers_keep_distinct_deferred_callers() {
    let dir = TempDir::new().expect("create fixture directory");
    fs::write(
        dir.path().join("Example.java"),
        r#"class C {
    { Runnable a = () -> f(); } { Runnable b = () -> g(); }
    static { Runnable a = () -> h(); } static { Runnable b = () -> i(); }
    static { Runnable r = () -> j(); }
    void f() {} void g() {}
    static void h() {} static void i() {} static void j() {}
}
class D { { Runnable r = () -> d(); } void d() {} } class E { { Runnable r = () -> e(); } void e() {} }
"#,
    )
    .expect("write fixture");
    let ts = TokenSave::init(dir.path()).await.expect("init project");
    ts.sync().await.expect("sync project");
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let mut blocks: Vec<_> = nodes
        .iter()
        .filter(|node| node.kind == NodeKind::InitBlock)
        .collect();
    blocks.sort_unstable_by_key(|node| (node.start_line, node.start_column));
    assert_eq!(
        blocks
            .iter()
            .map(|node| node.start_line)
            .collect::<Vec<_>>(),
        [1, 1, 2, 2, 3, 7, 7]
    );
    assert_eq!(blocks[4].name, "<static_init>:3");

    for (block, target) in blocks.into_iter().zip([
        "::C::f", "::C::g", "::C::h", "::C::i", "::C::j", "::D::d", "::E::e",
    ]) {
        let target = find(&nodes, target);
        assert_eq!(block.parent_id, target.parent_id);
        let edges = ts.get_outgoing_edges(&block.id).await.expect("edges");
        let calls: Vec<_> = edges
            .iter()
            .filter(|edge| edge.kind == EdgeKind::DeferredCalls)
            .map(|edge| (edge.target.as_str(), edge.line))
            .collect();
        assert_eq!(
            calls,
            [(target.id.as_str(), Some(block.start_line))],
            "{}",
            block.name
        );
    }
}

#[tokio::test]
async fn java_deferred_kind_round_trips_through_serde_and_the_index() {
    let kind: EdgeKind = "deferred_calls".parse().expect("parse stored edge kind");
    assert_eq!(kind.as_str(), "deferred_calls");
    let json = serde_json::to_string(&kind).expect("serialize edge kind");
    assert_eq!(
        serde_json::from_str::<EdgeKind>(&json).expect("deserialize edge kind"),
        kind
    );

    let (dir, ts) = index().await;
    let nodes = ts.get_all_nodes().await.expect("nodes");
    let target = find(&nodes, "::Targets::lambdaBody");
    drop(ts);
    let ts = TokenSave::open_rebuilding_failed_migration(dir.path())
        .await
        .expect("reopen index");
    let assert_persisted = |edges: Vec<Edge>| {
        assert!(edges
            .iter()
            .any(|edge| edge.kind == kind && edge.line == line("Runnable lambda()")));
    };
    assert_persisted(incoming(&ts, target).await);
    ts.index_all().await.expect("force rebuild");
    assert_persisted(incoming(&ts, target).await);
}

/// Index `files` and list the calls and uses that reach `targets`, as
/// sorted (source name, edge kind, target qualified name) triples.
async fn obscuring_edges(
    files: &[(&str, &str)],
    targets: &[&str],
) -> Vec<(String, &'static str, String)> {
    let dir = TempDir::new().expect("create fixture directory");
    for (path, source) in files {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("create package");
        fs::write(path, source).expect("write fixture");
    }
    let ts = TokenSave::init(dir.path()).await.expect("init project");
    ts.sync().await.expect("sync project");
    let nodes = ts.get_all_nodes().await.expect("nodes");

    let mut edges = Vec::new();
    for target in targets {
        let target = find(&nodes, target);
        for edge in incoming(&ts, target).await {
            if matches!(edge.kind, EdgeKind::Calls | EdgeKind::Uses) {
                let source = nodes
                    .iter()
                    .find(|node| node.id == edge.source)
                    .expect("edge source");
                edges.push((
                    source.name.clone(),
                    edge.kind.as_str(),
                    target.qualified_name.clone(),
                ));
            }
        }
    }
    edges.sort();
    edges
}

#[tokio::test]
async fn java_field_obscures_a_type_with_the_same_name() {
    let edges = obscuring_edges(
        &[(
            "Example.java",
            r#"import java.util.function.Supplier;
class Parent { static final Work Slot = new Work(); }
class Child extends Parent {
    void viaCall() { Slot.runNow(); }
    Runnable viaReference() { return Slot::runNow; }
    Supplier<Slot> viaConstructor() { return Slot::new; }
    void viaStaticTarget() { Slot.runStatic(); }
    void viaDotted() { Slot.Inner.runNested(); }
}
class OuterBase { Work Slot; }
class Outer extends OuterBase {
    class Nested { void viaEnclosing() { Slot.runNow(); } }
}
class BrokenBase { Gone Slot; }
class Broken extends BrokenBase {
    void viaUnresolvedType() { Slot.runNow(); }
}
class Slot {
    static void runNow() {}
    static void runStatic() {}
    static class Inner { static void runNested() {} }
}
class Work { void runNow() {} static void runStatic() {} Part Inner = new Part(); }
class Part { void runNested() {} }
"#,
        )],
        &[
            "::Work::runNow",
            "::Work::runStatic",
            "::Part::runNested",
            "::Slot::runNow",
            "::Slot::runStatic",
            "::Slot::Inner::runNested",
            "Example.java::Slot",
        ],
    )
    .await;
    let edge = |source: &str, kind, target: &str| {
        (source.to_string(), kind, format!("Example.java::{target}"))
    };
    assert_eq!(
        edges,
        [
            edge("viaCall", "calls", "Work::runNow"),
            edge("viaConstructor", "uses", "Slot"),
            edge("viaDotted", "calls", "Part::runNested"),
            edge("viaEnclosing", "calls", "Work::runNow"),
            edge("viaReference", "uses", "Work::runNow"),
            edge("viaStaticTarget", "calls", "Work::runStatic"),
        ]
    );
}

/// `import static` spellings that bring the field `p.Holder.Slot` into scope.
const STATIC_FIELD_IMPORTS: [&str; 3] = [
    "import static p.Holder.Slot;",
    "import  static p.Holder.Slot;",
    "import static p.Holder.*;",
];

#[tokio::test]
async fn java_static_imported_field_obscures_a_type_with_the_same_name() {
    for import in STATIC_FIELD_IMPORTS {
        let user = format!(
            "package q;\n{import}\nimport java.util.function.Supplier;\nclass User {{\n    \
             void viaStaticImport() {{ Slot.runNow(); }}\n    \
             Supplier<Slot> viaConstructor() {{ return Slot::new; }}\n}}\n"
        );
        let edges = obscuring_edges(
            &[
                (
                    "p/Holder.java",
                    "package p;\npublic class Holder { public static final Tool Slot = new Tool(); }\n",
                ),
                (
                    "p/Tool.java",
                    "package p;\npublic class Tool { public void runNow() {} }\n",
                ),
                ("q/User.java", &user),
                (
                    "q/Slot.java",
                    "package q;\nclass Slot { static void runNow() {} }\n",
                ),
            ],
            &["::Tool::runNow", "Slot.java::Slot::runNow", "Slot.java::Slot"],
        )
        .await;
        let edge =
            |source: &str, kind, target: &str| (source.to_string(), kind, target.to_string());
        assert_eq!(
            edges,
            [
                edge("viaConstructor", "uses", "q/Slot.java::Slot"),
                edge("viaStaticImport", "calls", "p/Tool.java::Tool::runNow"),
            ],
            "{import}"
        );
    }
}

#[tokio::test]
async fn java_field_of_an_unindexed_type_obscures_a_kotlin_class() {
    let edges = obscuring_edges(
        &[
            (
                "q/User.java",
                "package q;\nclass Base { Gone Slot; }\nclass User extends Base {\n    \
                 void viaField() { Slot.runNow(); }\n    \
                 void viaValue(Slot slot) { slot.runNow(); }\n}\n\
                 class KotlinBase { q.Slot Slot; }\nclass Child extends KotlinBase {\n    \
                 void viaKotlinField() { Slot.runNow(); }\n}\nclass Plain {\n    \
                 void viaType() { Slot.runNow(); }\n}\n",
            ),
            (
                "q/Slot.kt",
                "package q\n\nclass Slot {\n    fun runNow() {}\n}\n",
            ),
        ],
        &["Slot.kt::Slot::runNow"],
    )
    .await;
    let sources: Vec<_> = edges.iter().map(|(source, _, _)| source.as_str()).collect();
    assert_eq!(sources, ["viaKotlinField", "viaType", "viaValue"]);
}

#[tokio::test]
async fn java_static_import_brings_in_only_static_fields() {
    for (imports, target) in [
        ("import static p.Instance.*;", "q/Slot.java::Slot::runNow"),
        (
            "import static p.Methods.Slot;\nimport static p.Fields.*;",
            "p/Tool.java::Tool::runNow",
        ),
    ] {
        let user =
            format!("package q;\n{imports}\nclass User {{ void call() {{ Slot.runNow(); }} }}\n");
        let edges = obscuring_edges(
            &[
                (
                    "p/Instance.java",
                    "package p;\npublic class Instance { public Tool Slot; }\n",
                ),
                (
                    "p/Methods.java",
                    "package p;\npublic class Methods { public static void Slot() {} }\n",
                ),
                (
                    "p/Fields.java",
                    "package p;\npublic class Fields { public static Tool Slot; }\n",
                ),
                (
                    "p/Tool.java",
                    "package p;\npublic class Tool { public void runNow() {} }\n",
                ),
                ("q/User.java", &user),
                (
                    "q/Slot.java",
                    "package q;\nclass Slot { static void runNow() {} }\n",
                ),
            ],
            &["::Tool::runNow", "Slot.java::Slot::runNow"],
        )
        .await;
        assert_eq!(
            edges,
            [("call".to_string(), "calls", target.to_string())],
            "{imports}"
        );
    }
}

#[tokio::test]
async fn java_field_does_not_replace_a_name_that_is_not_a_field_in_scope() {
    let edges = obscuring_edges(
        &[
            (
                "p/Hidden.java",
                "package p;\npublic class Hidden { protected static Tool Slot; }\n",
            ),
            (
                "p/Constant.java",
                "package p;\npublic interface Constant { Tool Slot = new Tool(); }\n",
            ),
            (
                "p/Shown.java",
                "package p;\npublic class Shown { public static Tool slot; }\n",
            ),
            (
                "p/Tool.java",
                "package p;\npublic class Tool { public void runNow() {} }\n",
            ),
            (
                "q/Slot.java",
                "package q;\nclass Slot<T> { static void runNow() {} }\n",
            ),
            (
                "q/Typed.java",
                "package q;\nimport p.Tool;\nclass Typed {\n    Tool Slot;\n    \
                 Runnable typed() { return Slot<String>::runNow; }\n}\n",
            ),
            (
                "q/Inaccessible.java",
                "package q;\nimport static p.Hidden.*;\nclass Inaccessible {\n    \
                 void inaccessible() { Slot.runNow(); }\n}\n",
            ),
            (
                "q/Interface.java",
                "package q;\nimport static p.Constant.Slot;\nclass Interface {\n    \
                 void constant() { Slot.runNow(); }\n}\n",
            ),
            (
                "q/This.java",
                "package q;\nimport static p.Shown.slot;\nclass This extends Gone {\n    \
                 void explicitThis() { this.slot.runNow(); }\n}\n",
            ),
        ],
        &["::Tool::runNow", "Slot.java::Slot::runNow"],
    )
    .await;
    let edge = |source: &str, kind| {
        (
            source.to_string(),
            kind,
            "q/Slot.java::Slot::runNow".to_string(),
        )
    };
    assert_eq!(
        edges,
        [edge("inaccessible", "calls"), edge("typed", "uses")]
    );
}

#[tokio::test]
async fn java_field_that_is_not_inherited_or_accessible_leaves_the_type_visible() {
    let edges = obscuring_edges(
        &[
            ("p/Base.java", "package p;\npublic class Base { Tool Slot; }\n"),
            (
                "q/Middle.java",
                "package q;\npublic class Middle extends p.Base {}\n",
            ),
            (
                "p/Child.java",
                "package p;\nclass Child extends q.Middle {\n    void acrossPackages() { Slot.runNow(); }\n}\n",
            ),
            (
                "p/Slot.java",
                "package p;\npublic class Slot { public static void runNow() {} }\n",
            ),
            (
                "p/Tool.java",
                "package p;\npublic class Tool { public void runNow() {} }\n",
            ),
            (
                "p/Holder.java",
                "package p;\npublic class Holder {\n    @Deprecated(since = \"public preview\") protected static Tool Mark;\n}\n",
            ),
            (
                "r/Mark.java",
                "package r;\nclass Mark { static void runNow() {} }\n",
            ),
            (
                "r/User.java",
                "package r;\nimport static p.Holder.*;\nclass User { void annotated() { Mark.runNow(); } }\n",
            ),
            (
                "p/Both.java",
                "package p;\npublic class Both {\n    public static int Pair;\n    public static class Pair extends PairBase {}\n}\n",
            ),
            (
                "p/PairBase.java",
                "package p;\npublic class PairBase { public static class Inner {} }\n",
            ),
            (
                "s/Pair.java",
                "package s;\nclass Pair { static class Inner {} }\n",
            ),
            (
                "s/User.java",
                "package s;\nimport static p.Both.Pair;\nclass User { Object both() { return (Runnable) Pair.Inner::new; } }\n",
            ),
        ],
        &[
            "::Tool::runNow",
            "Slot.java::Slot::runNow",
            "Mark.java::Mark::runNow",
            "s/Pair.java::Pair::Inner",
        ],
    )
    .await;
    let edge = |source: &str, target: &str| (source.to_string(), "calls", target.to_string());
    assert_eq!(
        edges,
        [
            edge("acrossPackages", "p/Slot.java::Slot::runNow"),
            edge("annotated", "r/Mark.java::Mark::runNow"),
        ]
    );
}

#[tokio::test]
async fn java_static_imported_enum_constant_hides_a_class_with_the_same_name() {
    let edges = obscuring_edges(
        &[
            (
                "p/Role.java",
                "package p;\npublic enum Role { Client; public void runNow() {} }\n",
            ),
            (
                "q/Client.java",
                "package q;\npublic class Client { public static void runNow() {} }\n",
            ),
            (
                "q/User.java",
                "package q;\nimport static p.Role.Client;\nclass User {\n    \
                 void execute() { Client.runNow(); }\n    \
                 Runnable ref() { return Client::runNow; }\n}\n",
            ),
        ],
        &["Client.java::Client::runNow"],
    )
    .await;
    assert_eq!(edges, []);
}

#[tokio::test]
async fn java_field_type_decides_between_java_and_kotlin_types() {
    let edges = obscuring_edges(
        &[
            (
                "base/Tool.java",
                "package base;\npublic class Tool { public void runNow(int count) {} }\n",
            ),
            (
                "base/Base.java",
                "package base;\nimport kt.*;\npublic class Base { public Tool Slot; public Gear Wheel; }\n",
            ),
            (
                "kt/Tool.kt",
                "package kt\n\nclass Tool {\n    fun runNow() {}\n}\n",
            ),
            (
                "kt/Gear.kt",
                "package kt\n\nclass Gear {\n    fun turn() {}\n}\n",
            ),
            ("q/Wheel.java", "package q;\nclass Wheel {}\n"),
            (
                "q/User.java",
                "package q;\npublic class User extends base.Base {\n    \
                 void javaType() { Slot.runNow(); }\n    \
                 void kotlinType() { Wheel.turn(); }\n}\n",
            ),
        ],
        &["Tool.kt::Tool::runNow", "Gear.kt::Gear::turn"],
    )
    .await;
    let sources: Vec<_> = edges.iter().map(|(source, _, _)| source.as_str()).collect();
    assert_eq!(sources, ["kotlinType"]);
}
