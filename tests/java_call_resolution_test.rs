//! Regression tests for Java external receiver call resolution, `super` call
//! hierarchy/overload resolution and recursion cycle precision
//! (tokensave-dev/tokensave-cli#1437).

use std::collections::{HashMap, HashSet};
use std::fs;

use tempfile::TempDir;
use tokensave_core::graph::scc::tarjan_scc;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{Edge, EdgeKind, Node, NodeKind};

/// Original `Resolution.java` reproduction from tokensave-dev/tokensave-cli#1437.
const ISSUE_1437_RESOLUTION_SRC: &str = r#"package probe;

import java.util.ArrayList;
import java.util.List;

class Parent {
    int visit(int value) {
        return value;
    }
}

final class Collision {
    boolean add(String value) {
        return false;
    }

    String toString(int ignored) {
        return "";
    }
}

final class Resolution extends Parent {
    @Override
    int visit(int value) {
        return super.visit(value - 1);
    }

    boolean externalReceiver() {
        List<String> names = new ArrayList<>();
        return names.add("ok");
    }

    String externalToString() {
        StringBuilder builder = new StringBuilder();
        return builder.toString();
    }
}
"#;

/// Original `Missing.java` reproduction from tokensave-dev/tokensave-cli#1437.
const ISSUE_1437_MISSING_SRC: &str = r#"package probe;

final class Targets {
    static void memberBody() {}
    static void localBody() {}
    static void anonymousBody() {}
    static void referenceBody() {}
    static void lambdaBody() {}
}

final class Missing {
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

    static Runnable reference() {
        return Targets::referenceBody;
    }

    static Runnable lambda() {
        return () -> Targets.lambdaBody();
    }
}
"#;

async fn index_files(files: &[(&str, &str)]) -> (TempDir, TokenSave) {
    let dir = TempDir::new().expect("create temp dir");
    for (rel_path, content) in files {
        let full = dir.path().join(rel_path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("create parent dir");
        }
        fs::write(&full, content).expect("write fixture file");
    }
    let ts = TokenSave::init(dir.path()).await.expect("init tokensave");
    ts.sync().await.expect("sync tokensave");
    (dir, ts)
}

fn find_method<'a>(nodes: &'a [Node], qualified_suffix: &str) -> &'a Node {
    nodes
        .iter()
        .find(|n| {
            matches!(n.kind, NodeKind::Method | NodeKind::AbstractMethod)
                && n.qualified_name.ends_with(qualified_suffix)
        })
        .unwrap_or_else(|| {
            panic!(
                "method ending with {qualified_suffix} not found in {:?}",
                nodes
                    .iter()
                    .map(|n| (&n.kind, &n.qualified_name))
                    .collect::<Vec<_>>()
            )
        })
}

fn find_overload<'a>(nodes: &'a [Node], qualified_suffix: &str, signature: &str) -> &'a Node {
    nodes
        .iter()
        .find(|node| {
            node.qualified_name.ends_with(qualified_suffix)
                && node.signature.as_deref() == Some(signature)
        })
        .unwrap_or_else(|| panic!("missing {qualified_suffix} with signature {signature}"))
}

async fn caller_qualified_names(ts: &TokenSave, target: &Node) -> Vec<String> {
    let mut names: Vec<String> = ts
        .get_callers(&target.id, 1)
        .await
        .expect("get callers")
        .into_iter()
        .map(|(n, _)| n.qualified_name)
        .collect();
    names.sort();
    names
}

async fn call_cycles(ts: &TokenSave) -> Vec<Vec<String>> {
    let nodes = ts.get_all_nodes().await.expect("all nodes");
    let qname_by_id: HashMap<String, String> = nodes
        .into_iter()
        .map(|n| (n.id, n.qualified_name))
        .collect();
    let call_edges = ts.get_call_edges(None).await.expect("call edges");
    let mut adj: HashMap<String, HashSet<String>> = HashMap::new();
    let mut self_loops: HashSet<String> = HashSet::new();
    for (src, dst) in call_edges {
        if src == dst {
            self_loops.insert(src.clone());
        }
        adj.entry(src).or_default().insert(dst);
    }
    let mut cycles: Vec<Vec<String>> = tarjan_scc(&adj)
        .into_iter()
        .filter(|scc| scc.len() > 1 || (scc.len() == 1 && self_loops.contains(&scc[0])))
        .map(|scc| {
            let mut named: Vec<String> = scc
                .into_iter()
                .map(|id| qname_by_id.get(&id).cloned().unwrap_or(id))
                .collect();
            named.sort();
            named
        })
        .collect();
    cycles.sort();
    cycles
}

async fn assert_issue_1437_reproduction(ts: &TokenSave, phase: &str) {
    let nodes = ts.get_all_nodes().await.expect("all nodes");

    // 1. External receivers (`List<String>.add`, `StringBuilder.toString`) must
    //    NOT resolve to unrelated project methods on `Collision`.
    let collision_add = find_method(&nodes, "::Collision::add");
    let collision_to_string = find_method(&nodes, "::Collision::toString");
    assert!(
        caller_qualified_names(ts, collision_add).await.is_empty(),
        "{phase}: Collision::add must have no confirmed callers"
    );
    assert!(
        caller_qualified_names(ts, collision_to_string)
            .await
            .is_empty(),
        "{phase}: Collision::toString must have no confirmed callers"
    );

    // 2. `super.visit(value - 1)` inside `Resolution::visit` must resolve to
    //    `Parent::visit` rather than `Resolution::visit`.
    let parent_visit = find_method(&nodes, "::Parent::visit");
    let resolution_visit = find_method(&nodes, "::Resolution::visit");
    assert_eq!(
        caller_qualified_names(ts, parent_visit).await,
        vec![resolution_visit.qualified_name.clone()],
        "{phase}: Parent::visit must be called by Resolution::visit"
    );
    assert!(
        caller_qualified_names(ts, resolution_visit)
            .await
            .is_empty(),
        "{phase}: Resolution::visit must not call itself"
    );

    // 3. No false recursion cycles anywhere in the reproduction fixture.
    assert!(
        call_cycles(ts).await.is_empty(),
        "{phase}: super.visit must not create a false recursion cycle"
    );

    // 4. PR #54 nested/local/anonymous calls in `Missing.java` remain intact.
    for (target_suffix, expected_caller_suffix) in [
        ("::Targets::memberBody", "::Missing::Member::work"),
        ("::Targets::localBody", "::Missing::local::Worker::work"),
        (
            "::Targets::anonymousBody",
            "::Missing::anonymous::<anonymous>::run",
        ),
    ] {
        let target = find_method(&nodes, target_suffix);
        let callers = caller_qualified_names(ts, target).await;
        assert_eq!(callers.len(), 1, "{phase}: callers of {target_suffix}");
        assert!(
            callers[0].ends_with(expected_caller_suffix),
            "{phase}: expected caller ending with {expected_caller_suffix}, got {:?}",
            callers
        );
    }
}

#[tokio::test]
async fn java_issue_1437_reproduction_and_forced_sync() {
    let (dir, ts) = index_files(&[
        ("src/probe/Resolution.java", ISSUE_1437_RESOLUTION_SRC),
        ("src/probe/Missing.java", ISSUE_1437_MISSING_SRC),
    ])
    .await;
    assert_issue_1437_reproduction(&ts, "initial sync").await;
    drop(ts);

    // Survives a forced index rebuild (`tokensave sync --force` engine path).
    let ts = TokenSave::open_rebuilding_failed_migration(dir.path())
        .await
        .expect("reopen tokensave");
    ts.index_all().await.expect("forced full index");
    assert_issue_1437_reproduction(&ts, "forced sync").await;
}

#[tokio::test]
async fn java_known_project_vs_external_vs_unknown_receivers_and_arity() {
    let src = r#"package probe;

import java.util.ArrayList;
import java.util.List;
import java.util.function.Supplier;

class Collision {
    boolean add(String value) {
        return false;
    }

    String toString(int ignored) {
        return "";
    }

    void onlyOneArg(int x) {}

    void log(String fmt, Object... args) {}
}

class OtherUnrelated {
    void missingOnCollision() {}
}

class Factory {
    Collision create() {
        return new Collision();
    }
}

class ReceiverCases {
    private final Collision fieldCollision = new Collision();

    void knownExternalReceivers(StringBuilder paramBuilder) {
        List<String> names = new ArrayList<>();
        names.add("ok");
        paramBuilder.toString();
        new StringBuilder().toString();
    }

    void incompatibleArityOnKnownProjectReceiver(Collision c) {
        // Calls `Object.toString()` (0 args), NOT `Collision.toString(int)` (1 param).
        c.toString();
        // 2 args vs 1 required param -> incompatible.
        c.onlyOneArg(1, 2);
        // 0 args vs 1 required fixed param + varargs -> incompatible.
        c.log();
        // Known receiver `Collision` does not declare `missingOnCollision`:
        // must not bind to `OtherUnrelated::missingOnCollision`.
        c.missingOnCollision();
    }

    void validProjectCalls(Collision paramCollision, Factory factory) {
        var inferred = new Collision();
        paramCollision.add("ok");
        inferred.toString(7);
        this.fieldCollision.onlyOneArg(1);
        factory.create().log("fmt");
        new Collision().log("fmt", 1, "two");
    }

    void unknownReceivers(Supplier<List<String>> supplier, boolean flag, Object raw) {
        // Chained call through an unindexed external type: receiver type is unknown.
        supplier.get().add("ok");
        // Inferred receiver type from an unindexed call.
        var mystery = supplier.get();
        mystery.add("ok");
    }
}
"#;

    let (_dir, ts) = index_files(&[
        ("src/probe/Receivers.java", src),
        (
            "src/probe/ProjectList.java",
            "package probe; class List { boolean add(String value) { return false; } }",
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("all nodes");

    let collision_add = find_method(&nodes, "::Collision::add");
    let collision_to_string = find_method(&nodes, "::Collision::toString");
    let only_one_arg = find_method(&nodes, "::Collision::onlyOneArg");
    let log = find_method(&nodes, "::Collision::log");
    let other_missing = find_method(&nodes, "::OtherUnrelated::missingOnCollision");
    let valid_caller = find_method(&nodes, "::ReceiverCases::validProjectCalls");
    let unknown_caller = find_method(&nodes, "::ReceiverCases::unknownReceivers");
    let project_list_add = find_method(&nodes, "::List::add");
    assert!(caller_qualified_names(&ts, project_list_add)
        .await
        .is_empty());

    // Only `validProjectCalls` may be a confirmed caller of the `Collision` methods.
    for (label, target) in [
        ("Collision::add", collision_add),
        ("Collision::toString", collision_to_string),
        ("Collision::onlyOneArg", only_one_arg),
        ("Collision::log", log),
    ] {
        assert_eq!(
            caller_qualified_names(&ts, target).await,
            vec![valid_caller.qualified_name.clone()],
            "exact confirmed callers of {label}"
        );
    }

    // `c.missingOnCollision()` on known `Collision` receiver must not select `OtherUnrelated`.
    assert!(
        caller_qualified_names(&ts, other_missing).await.is_empty(),
        "known receiver type must reject methods on unrelated classes"
    );

    // Unknown receivers (`supplier.get().add`, `mystery.add`) must preserve uncertainty:
    // no confirmed call edge is emitted, while the extracted call references remain
    // inspectable with empty `resolved_targets`.
    let (_, add_refs) = ts
        .get_call_references_by_name("add", 50)
        .await
        .expect("call references for add");
    let unknown_add_refs: Vec<_> = add_refs
        .iter()
        .filter(|r| r.reference.from_node_id == unknown_caller.id)
        .collect();
    assert!(
        unknown_add_refs.len() == 2,
        "unknown receiver call sites must be retained as extracted call references"
    );
    assert!(
        unknown_add_refs
            .iter()
            .all(|r| r.resolved_targets.is_empty()),
        "unknown receiver call sites must remain unconfirmed (uncertainty preserved): {unknown_add_refs:?}"
    );
}

#[tokio::test]
async fn java_super_multi_level_overloads_external_parent_and_genuine_recursion() {
    let grandparent_src = r#"package probe;

public class GrandParent {
    public int inheritedOnly(int x) {
        return x + 1;
    }

    public int multiHop(int x) {
        return x;
    }

    public int splitOverload(int a, int b) {
        return a + b;
    }
}
"#;

    let hierarchy_src = r#"package probe;

interface Defaultable {
    default int ifaceDefault(int x) {
        return x;
    }
}

class Middle extends GrandParent {
    @Override
    public int multiHop(int x) {
        return super.multiHop(x - 1);
    }

    public int splitOverload(int a) {
        return a;
    }

    public int overloaded(int value) {
        return value;
    }

    public int overloaded(int left, int right) {
        return left + right;
    }

    public String overloaded(String label) {
        return label;
    }
}

final class Leaf extends Middle implements Defaultable {
    @Override
    public int inheritedOnly(int x) {
        // Skips `Middle` (which does not declare `inheritedOnly`) and resolves to `GrandParent`.
        return super.inheritedOnly(x - 1);
    }

    @Override
    public int multiHop(int x) {
        // Resolves to nearest override `Middle::multiHop`, which itself chains to `GrandParent::multiHop`.
        return super.multiHop(x - 1);
    }

    public int callOverloadInt(int v) {
        return super.overloaded(v - 1);
    }

    public int callOverloadPair(int a, int b) {
        return super.overloaded(a, b);
    }

    public String callOverloadString(String s) {
        return super.overloaded(s);
    }

    public int callSplitTwoArg(int a, int b) {
        // `Middle` only declares 1-arg `splitOverload(int)`; 2-arg overload lives on `GrandParent`.
        return super.splitOverload(a, b);
    }

    @Override
    public int ifaceDefault(int x) {
        return Defaultable.super.ifaceDefault(x);
    }

    public int genuineSelfRecursion(int n) {
        return n <= 1 ? 1 : n * genuineSelfRecursion(n - 1);
    }

    public int genuineThisRecursion(int n) {
        return n <= 0 ? 0 : this.genuineThisRecursion(n - 1);
    }
}

final class ExternalSub extends UnindexedExternalBase {
    @Override
    public int multiHop(int x) {
        // `UnindexedExternalBase` is not in the project: must stay unresolved,
        // never binding to `ExternalSub::multiHop`, `Middle::multiHop`, or `GrandParent::multiHop`.
        return super.multiHop(x - 1);
    }
}
"#;

    let (_dir, ts) = index_files(&[
        ("src/probe/GrandParent.java", grandparent_src),
        ("src/probe/Hierarchy.java", hierarchy_src),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("all nodes");

    // Multi-level skip (`Leaf::inheritedOnly` -> `GrandParent::inheritedOnly`).
    let gp_inherited = find_method(&nodes, "::GrandParent::inheritedOnly");
    let leaf_inherited = find_method(&nodes, "::Leaf::inheritedOnly");
    assert_eq!(
        caller_qualified_names(&ts, gp_inherited).await,
        vec![leaf_inherited.qualified_name.clone()]
    );
    assert!(caller_qualified_names(&ts, leaf_inherited).await.is_empty());

    // Multi-level override chain (`Leaf::multiHop` -> `Middle::multiHop` -> `GrandParent::multiHop`).
    let gp_multihop = find_method(&nodes, "::GrandParent::multiHop");
    let mid_multihop = find_method(&nodes, "::Middle::multiHop");
    let leaf_multihop = find_method(&nodes, "::Leaf::multiHop");
    assert_eq!(
        caller_qualified_names(&ts, mid_multihop).await,
        vec![leaf_multihop.qualified_name.clone()]
    );
    assert_eq!(
        caller_qualified_names(&ts, gp_multihop).await,
        vec![mid_multihop.qualified_name.clone()]
    );
    assert!(caller_qualified_names(&ts, leaf_multihop).await.is_empty());

    let ov_int = find_overload(
        &nodes,
        "::Middle::overloaded",
        "public int overloaded(int value)",
    );
    let ov_pair = find_overload(
        &nodes,
        "::Middle::overloaded",
        "public int overloaded(int left, int right)",
    );
    let ov_str = find_overload(
        &nodes,
        "::Middle::overloaded",
        "public String overloaded(String label)",
    );
    let call_int = find_method(&nodes, "::Leaf::callOverloadInt");
    let call_pair = find_method(&nodes, "::Leaf::callOverloadPair");
    let call_str = find_method(&nodes, "::Leaf::callOverloadString");

    assert_eq!(
        caller_qualified_names(&ts, ov_int).await,
        vec![call_int.qualified_name.clone()]
    );
    assert_eq!(
        caller_qualified_names(&ts, ov_pair).await,
        vec![call_pair.qualified_name.clone()]
    );
    assert_eq!(
        caller_qualified_names(&ts, ov_str).await,
        vec![call_str.qualified_name.clone()]
    );

    // Split overload across inheritance levels (`Leaf::callSplitTwoArg` -> `GrandParent::splitOverload(int, int)`).
    let gp_split = find_method(&nodes, "::GrandParent::splitOverload");
    let mid_split = find_method(&nodes, "::Middle::splitOverload");
    let call_split = find_method(&nodes, "::Leaf::callSplitTwoArg");
    assert_eq!(
        caller_qualified_names(&ts, gp_split).await,
        vec![call_split.qualified_name.clone()]
    );
    assert!(caller_qualified_names(&ts, mid_split).await.is_empty());

    // Qualified `Defaultable.super.ifaceDefault(x)` resolves to `Defaultable::ifaceDefault`.
    let iface_default = find_method(&nodes, "::Defaultable::ifaceDefault");
    let leaf_iface = find_method(&nodes, "::Leaf::ifaceDefault");
    assert_eq!(
        caller_qualified_names(&ts, iface_default).await,
        vec![leaf_iface.qualified_name.clone()]
    );

    // Unresolved external parent (`ExternalSub extends UnindexedExternalBase`):
    // zero outgoing `Calls` edges, no self-call, and did not pollute `Middle`/`GrandParent`.
    let external_sub_multihop = find_method(&nodes, "::ExternalSub::multiHop");
    let external_outgoing: Vec<Edge> = ts
        .get_outgoing_edges(&external_sub_multihop.id)
        .await
        .expect("outgoing edges")
        .into_iter()
        .filter(|e| e.kind == EdgeKind::Calls)
        .collect();
    assert!(
        external_outgoing.is_empty(),
        "super call to unindexed external parent must remain unresolved, got {external_outgoing:?}"
    );

    // Genuine self-recursion IS detected, and ONLY for the two genuinely recursive methods.
    let self_rec = find_method(&nodes, "::Leaf::genuineSelfRecursion");
    let this_rec = find_method(&nodes, "::Leaf::genuineThisRecursion");
    assert_eq!(
        call_cycles(&ts).await,
        vec![
            vec![self_rec.qualified_name.clone()],
            vec![this_rec.qualified_name.clone()],
        ]
    );
}

#[tokio::test]
async fn java_super_call_rebinds_when_an_intermediate_class_changes() {
    let bases = r#"package probe;
class First {
    int visit() { return 1; }
}
class Second {
    int visit() { return 2; }
}
"#;
    let leaf = r#"package probe;
class Leaf extends Middle {
    int run() { return super.visit(); }
}
"#;
    let middle_path = "src/probe/Middle.java";
    let (dir, ts) = index_files(&[
        ("src/probe/Bases.java", bases),
        ("src/probe/Leaf.java", leaf),
        (middle_path, "package probe; class Middle extends First {}"),
    ])
    .await;

    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let first = find_method(&nodes, "::First::visit");
    let second = find_method(&nodes, "::Second::visit");
    let caller = &find_method(&nodes, "::Leaf::run").qualified_name;
    assert_eq!(
        caller_qualified_names(&ts, first).await,
        vec![caller.clone()]
    );
    assert!(caller_qualified_names(&ts, second).await.is_empty());

    fs::write(
        dir.path().join(middle_path),
        "package probe; class Middle extends Second {}",
    )
    .expect("change only the intermediate class");
    let sync = ts.sync().await.expect("incremental sync");
    assert_eq!(sync.modified_paths, vec![middle_path]);
    assert!(caller_qualified_names(&ts, first).await.is_empty());
    assert_eq!(
        caller_qualified_names(&ts, second).await,
        vec![caller.clone()]
    );

    let (_, references) = ts
        .get_call_references_by_name("visit", 10)
        .await
        .expect("get call sites");
    assert_eq!(references.len(), 1);
    assert_eq!(references[0].reference.reference_name, "super.visit");
    assert_eq!(references[0].resolved_targets[0].0, second.id);
}

#[tokio::test]
async fn java_receivers_known_through_hierarchy_scope_and_initializers() {
    let model = r#"package probe;
class Repo {
    void save() {}
}
class Other {
    void save() {}
}
class Logger {
    void info(String message) {}
}
class Factory {
    Repo create() { return new Repo(); }
}
abstract class BaseService {
    protected Repo repo;
    static final Logger LOG = new Logger();
}
"#;
    let service = r#"package probe;
class Service extends BaseService {
    void inherited() {
        repo.save();
        LOG.info("saved");
    }
    void initializedFromCall(Factory factory) {
        var created = factory.create();
        created.save();
    }
    void patternShadowsField(Object value) {
        if (value instanceof Other repo) {
            repo.save();
        }
    }
}
"#;
    let outer = r#"package probe;
class Outer {
    void helper() {}
    private static int secret() { return 1; }
    class Inner {
        void helper() {}
        void run() { Outer.this.helper(); }
    }
    static class Nested {
        int run() { return Outer.secret(); }
    }
}
"#;
    let util = r#"package probe;
class Util {
    static void log(final Object... args) {}
    static void tag(@Deprecated String... parts) {}
}
class Calls {
    void run() {
        Util.log("a", 1);
        Util.tag("x", "y");
    }
}
"#;
    let (_dir, ts) = index_files(&[
        ("src/probe/Model.java", model),
        ("src/probe/Service.java", service),
        ("src/probe/Outer.java", outer),
        ("src/probe/Util.java", util),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let callers = |suffix: &str| caller_qualified_names(&ts, find_method(&nodes, suffix));
    let caller = |suffix: &str| find_method(&nodes, suffix).qualified_name.clone();

    // A field inherited from the superclass, and an inherited upper-case constant.
    assert_eq!(
        callers("::Repo::save").await,
        vec![
            caller("::Service::inherited"),
            caller("::Service::initializedFromCall")
        ]
    );
    assert_eq!(
        callers("::Logger::info").await,
        vec![caller("::Service::inherited")]
    );
    // A pattern variable shadows the inherited field of the same name. Its
    // flow-sensitive scope is not modelled, so the call stays unresolved.
    assert!(callers("::Other::save").await.is_empty());

    // `Outer.this` selects the enclosing instance, not the inner override.
    assert_eq!(
        callers("::Outer::helper").await,
        vec![caller("::Inner::run")]
    );
    assert!(callers("::Inner::helper").await.is_empty());
    // A private member is accessible from a nested class of the same top level.
    assert_eq!(
        callers("::Outer::secret").await,
        vec![caller("::Nested::run")]
    );

    // Modifiers on a variadic parameter do not hide the method.
    assert_eq!(callers("::Util::log").await, vec![caller("::Calls::run")]);
    assert_eq!(callers("::Util::tag").await, vec![caller("::Calls::run")]);
}

#[tokio::test]
async fn java_field_type_change_rebinds_calls_in_other_files() {
    let base_path = "src/probe/Base.java";
    let (dir, ts) = index_files(&[
        (
            "src/probe/Model.java",
            "package probe;\nclass First { void ping() {} }\nclass Second { void ping() {} }\n",
        ),
        (
            base_path,
            "package probe; class Base { protected First target; }",
        ),
        (
            "src/probe/User.java",
            "package probe; class User extends Base { void run() { target.ping(); } }",
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let first = find_method(&nodes, "::First::ping");
    let second = find_method(&nodes, "::Second::ping");
    let caller = find_method(&nodes, "::User::run").qualified_name.clone();
    assert_eq!(
        caller_qualified_names(&ts, first).await,
        vec![caller.clone()]
    );

    fs::write(
        dir.path().join(base_path),
        "package probe; class Base { protected Second target; }",
    )
    .expect("change only the field type");
    let sync = ts.sync().await.expect("incremental sync");
    assert_eq!(sync.modified_paths, vec![base_path]);
    assert!(caller_qualified_names(&ts, first).await.is_empty());
    assert_eq!(caller_qualified_names(&ts, second).await, vec![caller]);
}

#[tokio::test]
async fn java_field_type_survives_long_annotations_and_initializers() {
    let annotation = format!("@Doc(text = \"{}\")", "a = b ".repeat(200));
    let initializer = format!("new Repo(\"{}\")", "x".repeat(5_000));
    let base = format!(
        "package probe;\nclass Repo {{ Repo(String s) {{}}\n void save() {{}} }}\n\
         @interface Doc {{ String text(); }}\n\
         class Base {{ {annotation} protected Repo repo = {initializer}, spare; }}\n"
    );
    let (_dir, ts) = index_files(&[
        ("src/probe/Base.java", base.as_str()),
        (
            "src/probe/User.java",
            "package probe; class User extends Base { void run() { repo.save(); spare.save(); } }",
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let save = find_method(&nodes, "::Repo::save");
    assert_eq!(
        caller_qualified_names(&ts, save).await,
        vec![find_method(&nodes, "::User::run").qualified_name.clone()]
    );
}

#[tokio::test]
async fn java_field_resolution_preserves_each_declarators_array_rank() {
    let (_dir, ts) = index_files(&[
        (
            "src/probe/Base.java",
            r#"package probe;
class Repo {
    Repo(String label, int id) {}
    public Repo clone() { return this; }
}
class Base {
    protected Repo first[] = { new Repo("one", 1) }, single = new Repo("two", 2),
        last[][] = {{ new Repo("three", 3) }};
    Object directArray() { return this.last.clone(); }
    Object bareArray() { return first.clone(); }
    Object directScalar() { return this.single.clone(); }
}
"#,
        ),
        (
            "src/probe/User.java",
            r#"package probe;
class User extends Base {
    Object firstArray() { return first.clone(); }
    Object lastArray() { return last.clone(); }
    Object inheritedScalar() { return single.clone(); }
}
"#,
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let target = find_method(&nodes, "::Repo::clone");
    let expected = vec![
        find_method(&nodes, "::Base::directScalar")
            .qualified_name
            .clone(),
        find_method(&nodes, "::User::inheritedScalar")
            .qualified_name
            .clone(),
    ];
    assert_eq!(caller_qualified_names(&ts, target).await, expected);

    // Simulate an index that still carries an earlier resolver's false edge.
    let stale_caller = find_method(&nodes, "::User::lastArray");
    ts.db()
        .insert_edges(&[Edge {
            source: stale_caller.id.clone(),
            target: target.id.clone(),
            kind: EdgeKind::Calls,
            line: Some(stale_caller.start_line),
            resolved_by: Some(tokensave_core::types::ResolvedBy::QualifiedMatch),
        }])
        .await
        .expect("insert legacy edge");
    ts.db()
        .conn()
        .execute(
            "UPDATE metadata SET value = '1' WHERE key = 'java_call_evidence_v3'",
            (),
        )
        .await
        .expect("restore the legacy marker");
    assert_eq!(caller_qualified_names(&ts, target).await.len(), 3);
    ts.sync().await.expect("upgrade through ordinary sync");
    assert_eq!(caller_qualified_names(&ts, target).await, expected);
}

#[tokio::test]
async fn java_bare_zero_argument_calls_resolve_by_arity() {
    let src = r#"package probe;
enum ApiKeys {
    SAMPLE;
    int latestVersion() { return 1; }
    int latestVersion(boolean unstable) { return 2; }
    int latestVersion(String... options) { return 3; }
    int allVersions() { return latestVersion(/* no options */); }
    int unstableVersion() { return this.latestVersion(true); }
    int available(String... options) { return 1; }
    int available(int min, String... options) { return 2; }
    int noOptions() { return available(); }
    int expanded() { return this.available("one", "two"); }
    int ambiguous(String... options) { return 1; }
    int ambiguous(Integer... options) { return 2; }
    int unresolved() { return ambiguous(); }
}
"#;
    let (_dir, ts) = index_files(&[("src/probe/ApiKeys.java", src)]).await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let latest = |signature| find_overload(&nodes, "::ApiKeys::latestVersion", signature);
    let fixed = latest("int latestVersion()");
    let boolean = latest("int latestVersion(boolean unstable)");
    let varargs = latest("int latestVersion(String... options)");
    let all_versions = find_method(&nodes, "::ApiKeys::allVersions");
    let unstable_version = find_method(&nodes, "::ApiKeys::unstableVersion");
    assert_eq!(
        caller_qualified_names(&ts, fixed).await,
        vec![all_versions.qualified_name.clone()]
    );
    assert_eq!(
        caller_qualified_names(&ts, boolean).await,
        vec![unstable_version.qualified_name.clone()]
    );
    assert!(caller_qualified_names(&ts, varargs).await.is_empty());

    let available = |signature| find_overload(&nodes, "::ApiKeys::available", signature);
    assert_eq!(
        caller_qualified_names(&ts, available("int available(String... options)")).await,
        vec![
            find_method(&nodes, "::ApiKeys::expanded")
                .qualified_name
                .clone(),
            find_method(&nodes, "::ApiKeys::noOptions")
                .qualified_name
                .clone(),
        ]
    );
    assert!(
        caller_qualified_names(&ts, available("int available(int min, String... options)"))
            .await
            .is_empty()
    );
    for signature in [
        "int ambiguous(String... options)",
        "int ambiguous(Integer... options)",
    ] {
        let target = find_overload(&nodes, "::ApiKeys::ambiguous", signature);
        assert!(caller_qualified_names(&ts, target).await.is_empty());
    }

    ts.db()
        .insert_edges(&[Edge {
            source: all_versions.id.clone(),
            target: boolean.id.clone(),
            kind: EdgeKind::Calls,
            line: Some(all_versions.start_line),
            resolved_by: Some(tokensave_core::types::ResolvedBy::ExactMatchScored),
        }])
        .await
        .expect("insert legacy overload edge");
    ts.db()
        .conn()
        .execute(
            "UPDATE metadata SET value = '2' WHERE key = 'java_call_evidence_v3'",
            (),
        )
        .await
        .expect("restore the legacy marker");
    ts.sync().await.expect("upgrade through ordinary sync");
    assert_eq!(
        caller_qualified_names(&ts, boolean).await,
        vec![unstable_version.qualified_name.clone()]
    );
    assert_eq!(
        caller_qualified_names(&ts, fixed).await,
        vec![all_versions.qualified_name.clone()]
    );
}

#[tokio::test]
async fn java_bare_overloads_use_static_argument_types_and_casts() {
    let (_dir, ts) = index_files(&[
        (
            "src/probe/StringUtils.java",
            r#"package probe;
class StringUtils {
    static boolean hasLength(CharSequence value) { return value.length() > 0; }
    static boolean hasLength(String value) { return !value.isEmpty(); }
    static CharSequence trimAllWhitespace(CharSequence str) {
        return hasLength(str) ? str : "";
    }
    static String trimAllWhitespace(String str) {
        return trimAllWhitespace((CharSequence) str).toString();
    }
    static boolean byString(String str) { return hasLength(str); }
    static boolean byCast(String str) { return hasLength((CharSequence) str); }
    static String source() { return ""; }
    static boolean unknownArgument() { return hasLength(source()); }
}
"#,
        ),
        (
            "src/probe/Client.java",
            r#"package probe;
class Client {
    boolean bySequence(CharSequence str) { return StringUtils.hasLength(str); }
    boolean byString(String str) { return StringUtils.hasLength(str); }
    boolean byCast(String str) { return StringUtils.hasLength((CharSequence) str); }
}
"#,
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let sequence = find_overload(
        &nodes,
        "::StringUtils::hasLength",
        "static boolean hasLength(CharSequence value)",
    );
    let string = find_overload(
        &nodes,
        "::StringUtils::hasLength",
        "static boolean hasLength(String value)",
    );
    let trim_sequence = find_overload(
        &nodes,
        "::StringUtils::trimAllWhitespace",
        "static CharSequence trimAllWhitespace(CharSequence str)",
    );
    let trim_string = find_overload(
        &nodes,
        "::StringUtils::trimAllWhitespace",
        "static String trimAllWhitespace(String str)",
    );
    let edges: HashSet<_> = ts
        .get_call_edges(None)
        .await
        .expect("call edges")
        .into_iter()
        .collect();
    let calls =
        |source: &Node, target: &Node| edges.contains(&(source.id.clone(), target.id.clone()));
    assert!(calls(trim_sequence, sequence));
    assert!(!calls(trim_sequence, string));
    assert!(calls(trim_string, trim_sequence));
    assert!(!calls(trim_string, trim_string));
    for (name, expected, forbidden) in [
        ("::StringUtils::byString", string, sequence),
        ("::StringUtils::byCast", sequence, string),
        ("::Client::bySequence", sequence, string),
        ("::Client::byString", string, sequence),
        ("::Client::byCast", sequence, string),
    ] {
        let caller = find_method(&nodes, name);
        assert!(
            calls(caller, expected),
            "{name} should call {:?}",
            expected.signature
        );
        assert!(
            !calls(caller, forbidden),
            "{name} should not call {:?}",
            forbidden.signature
        );
    }
    let unknown = find_method(&nodes, "::StringUtils::unknownArgument");
    assert!(!calls(unknown, sequence));
    assert!(!calls(unknown, string));
}

#[tokio::test]
async fn java_string_literal_distinguishes_project_string_from_java_lang() {
    let (_dir, ts) = index_files(&[
        (
            "src/model/String.java",
            "package model; public class String {}",
        ),
        (
            "src/model/Overloads.java",
            r#"package model;
public class Overloads {
    public void pick(String value) {}
    public void pick(Object value) {}
    public void exact(String value) {}
    public void exact(java.lang.String value) {}
    public void jdkOrObject(java.lang.String value) {}
    public void jdkOrObject(Object value) {}
    public void literal() { this.pick("text"); }
}
"#,
        ),
        (
            "src/client/Calls.java",
            r#"package client;
import model.Overloads;
import model.String;
class Calls {
    void imported(Overloads overloads, String value) { overloads.pick(value); }
    void literal(Overloads overloads) { overloads.exact("text"); }
    void upcast(Overloads overloads, String value) { overloads.jdkOrObject(value); }
}
"#,
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    for (name, signature, caller) in [
        (
            "pick",
            "public void pick(String value)",
            "::Calls::imported",
        ),
        (
            "pick",
            "public void pick(Object value)",
            "::Overloads::literal",
        ),
        (
            "exact",
            "public void exact(java.lang.String value)",
            "::Calls::literal",
        ),
        (
            "jdkOrObject",
            "public void jdkOrObject(Object value)",
            "::Calls::upcast",
        ),
    ] {
        let target = find_overload(&nodes, &format!("::Overloads::{name}"), signature);
        assert_eq!(
            caller_qualified_names(&ts, target).await,
            vec![find_method(&nodes, caller).qualified_name.clone()],
        );
    }
}

/// The resolution load compacts Java field declarations only: GDScript fields
/// keep the signature their receiver typing reads.
#[cfg(feature = "lang-gdscript")]
#[tokio::test]
async fn gdscript_field_receivers_keep_their_signatures() {
    let (_dir, ts) = index_files(&[
        ("repo.gd", "class_name Repo\n\nfunc save():\n\tpass\n"),
        ("other.gd", "class_name Other\n\nfunc save():\n\tpass\n"),
        ("holder.gd", "class_name Holder\n\nvar repo: Repo\n"),
        (
            "user.gd",
            "extends Node\n\nvar holder: Holder\n\nfunc run():\n\tholder.repo.save()\n",
        ),
        ("src/probe/Anchor.java", "package probe; class Anchor {}"),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let save = nodes
        .iter()
        .find(|n| n.name == "save" && n.file_path == "repo.gd")
        .expect("Repo.save");
    let callers = caller_qualified_names(&ts, save).await;
    assert_eq!(callers.len(), 1, "{callers:?}");
    assert!(callers[0].ends_with("run"), "{callers:?}");
}

/// A Java call on a Kotlin type still resolves by its qualified name, while a
/// same-named Java method gains no caller.
#[tokio::test]
async fn java_call_on_kotlin_receiver_resolves() {
    let (_dir, ts) = index_files(&[
        (
            "src/probe/KotlinRepo.kt",
            "package probe\n\nclass KotlinRepo {\n    fun load() {}\n}\n",
        ),
        (
            "src/other/KotlinRepo.kt",
            "package other\n\nclass KotlinRepo {\n    fun load() {}\n}\n",
        ),
        (
            "src/probe/User.java",
            "package probe;\nclass Decoy { void load() {} }\n\
             class User {\n\
                 void run(KotlinRepo repo) { repo.load(); }\n\
                 void qualified(other.KotlinRepo repo) { repo.load(); }\n\
             }\n",
        ),
        (
            "src/client/Client.java",
            "package client;\nimport other.KotlinRepo;\n\
             class Client { void imported(KotlinRepo repo) { repo.load(); } }\n",
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let load = nodes
        .iter()
        .find(|n| n.name == "load" && n.file_path == "src/probe/KotlinRepo.kt")
        .expect("probe.KotlinRepo.load");
    let run = find_method(&nodes, "::User::run").qualified_name.clone();
    assert_eq!(caller_qualified_names(&ts, load).await, vec![run]);
    let decoy = find_method(&nodes, "::Decoy::load");
    assert!(caller_qualified_names(&ts, decoy).await.is_empty());
    let other = nodes
        .iter()
        .find(|n| n.name == "load" && n.file_path == "src/other/KotlinRepo.kt")
        .expect("other.KotlinRepo.load");
    let imported = find_method(&nodes, "::Client::imported")
        .qualified_name
        .clone();
    let qualified = find_method(&nodes, "::User::qualified")
        .qualified_name
        .clone();
    assert_eq!(
        caller_qualified_names(&ts, other).await,
        vec![imported, qualified]
    );
}

#[tokio::test]
async fn java_static_import_of_a_nested_kotlin_or_scala_type_resolves() {
    let (_dir, ts) = index_files(&[
        (
            "src/lib/Outer.kt",
            "package lib\n\nclass Outer {\n    class Worker {\n        fun run() {}\n    }\n}\n",
        ),
        (
            "src/sc/Holder.scala",
            "package sc\n\nclass Holder {\n  class Task {\n    def go(): Unit = {}\n  }\n}\n",
        ),
        (
            "src/client/Client.java",
            "package client;\nimport static lib.Outer.Worker;\nimport static sc.Holder.Task;\n\
             class Client {\n\
                 void kotlin(Worker worker) { worker.run(); }\n\
                 void scala(Task task) { task.go(); }\n\
             }\n",
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    for (target, caller) in [("run", "::Client::kotlin"), ("go", "::Client::scala")] {
        let target = nodes.iter().find(|n| n.name == target).expect("target");
        let caller = find_method(&nodes, caller).qualified_name.clone();
        assert_eq!(caller_qualified_names(&ts, target).await, vec![caller]);
    }
}

#[tokio::test]
async fn java_external_receiver_does_not_bind_to_kotlin_type_in_another_package() {
    let (_dir, ts) = index_files(&[
        (
            "src/probe/Date.kt",
            "package probe\n\nclass Date { fun getTime(): Long = 1 }\n",
        ),
        (
            "src/probe/User.java",
            "package probe;\nimport java.util.Date;\n\
             class User {\n\
                 long imported(Date date) { return date.getTime(); }\n\
                 long qualified(java.util.Date date) { return date.getTime(); }\n\
             }\n",
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let decoy = find_method(&nodes, "::Date::getTime");
    assert!(caller_qualified_names(&ts, decoy).await.is_empty());
}

/// Anonymous classes: initializer calls are recorded, their supertype is the
/// created type, and they keep private access to the enclosing type.
#[tokio::test]
async fn java_anonymous_class_initializers_supertype_and_outer_access() {
    let (_dir, ts) = index_files(&[(
        "src/probe/Outer.java",
        r#"package probe;
class Repo { void save() {} }
class Decoy { void save() {} Repo create() { return null; } void init() {} }
class Factory { Repo create() { return null; } }
class Base {
    protected Repo repo;
    void init() {}
}
class Outer {
    private Factory factory;
    private void helper() {}
    void m() {
        new Base() {
            Repo r = factory.create();
            { this.init(); }
            void run() {
                Outer.this.helper();
                repo.save();
            }
        };
    }
}
"#,
    )])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let anonymous_caller = |names: Vec<String>| {
        assert_eq!(names.len(), 1, "{names:?}");
        assert!(names[0].contains("<anonymous>"), "{names:?}");
    };
    anonymous_caller(caller_qualified_names(&ts, find_method(&nodes, "::Factory::create")).await);
    anonymous_caller(caller_qualified_names(&ts, find_method(&nodes, "::Base::init")).await);
    anonymous_caller(caller_qualified_names(&ts, find_method(&nodes, "::Outer::helper")).await);
    anonymous_caller(caller_qualified_names(&ts, find_method(&nodes, "::Repo::save")).await);
    for decoy in ["::Decoy::save", "::Decoy::create", "::Decoy::init"] {
        assert!(caller_qualified_names(&ts, find_method(&nodes, decoy))
            .await
            .is_empty());
    }
}

/// A method declared on the receiver resolves however deep its hierarchy.
#[tokio::test]
async fn java_method_on_receiver_with_a_deep_hierarchy() {
    let mut source = String::from("package probe;\nclass C0 extends C1 { void ping() {} }\n");
    for level in 1..20 {
        source.push_str(&format!("class C{level} extends C{} {{}}\n", level + 1));
    }
    source.push_str("class C20 {}\nclass Decoy { void ping() {} }\n");
    source.push_str("class User { void run(C0 c) { c.ping(); } }\n");
    let (_dir, ts) = index_files(&[("src/probe/Deep.java", &source)]).await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let run = find_method(&nodes, "::User::run").qualified_name.clone();
    assert_eq!(
        caller_qualified_names(&ts, find_method(&nodes, "::C0::ping")).await,
        vec![run]
    );
}

#[tokio::test]
async fn java_dimensions_after_a_parameter_or_loop_variable_name_select_the_array_overload() {
    let src = r#"package probe;
class A {
    void f(String s) {}
    void f(String[] s) {}
    void main(String args[]) { this.f(args); }
    void loop(String[][] m) { for (String row[] : m) { this.f(row); } }
}
"#;
    let (_dir, ts) = index_files(&[("src/probe/A.java", src)]).await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let scalar = find_overload(&nodes, "::A::f", "void f(String s)");
    let array = find_overload(&nodes, "::A::f", "void f(String[] s)");
    assert!(caller_qualified_names(&ts, scalar).await.is_empty());
    assert_eq!(
        caller_qualified_names(&ts, array).await,
        vec![
            find_method(&nodes, "::A::loop").qualified_name.clone(),
            find_method(&nodes, "::A::main").qualified_name.clone(),
        ]
    );
}

#[tokio::test]
async fn java_inner_type_fields_hide_outer_fields_of_the_same_name() {
    let src = r#"package probe;
class Foo { void save() {} void run() {} }
class Bar { void save() {} void run() {} }
class Base { protected Bar x; }
class Outer {
    Foo repo;
    Foo x;
    interface I {
        Bar repo = new Bar();
        default void viaThis() { this.repo.save(); }
        default void bare() { repo.save(); }
    }
    class Inner extends Base {
        void inherited() { x.run(); }
    }
    Object anonymous() {
        return new Base() {
            void inheritedAnonymously() { x.run(); }
        };
    }
    class Plain {
        void outer() { x.run(); }
    }
}
"#;
    let (_dir, ts) = index_files(&[("src/probe/Outer.java", src)]).await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let callers = |suffix: &str| caller_qualified_names(&ts, find_method(&nodes, suffix));
    let caller = |suffix: &str| find_method(&nodes, suffix).qualified_name.clone();

    assert!(callers("::Foo::save").await.is_empty());
    assert_eq!(
        callers("::Bar::save").await,
        vec![caller("::I::bare"), caller("::I::viaThis")]
    );
    // An inherited field hides the outer one; without inheritance the outer
    // field is used.
    assert_eq!(
        callers("::Bar::run").await,
        vec![
            caller("::Inner::inherited"),
            caller("::inheritedAnonymously")
        ]
    );
    assert_eq!(callers("::Foo::run").await, vec![caller("::Plain::outer")]);
}

#[tokio::test]
async fn java_earlier_resource_is_in_scope_in_a_later_resource() {
    let src = r#"package probe;
class Conn implements AutoCloseable { Stmt create() { return null; } public void close() {} }
class Stmt implements AutoCloseable { public void close() {} }
class Cache { Stmt create() { return null; } }
class Dao {
    Cache c;
    Conn open() { return new Conn(); }
    void run() {
        try (Conn c = open(); Stmt s = c.create()) {}
    }
}
"#;
    let (_dir, ts) = index_files(&[("src/probe/Dao.java", src)]).await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let callers = |suffix: &str| caller_qualified_names(&ts, find_method(&nodes, suffix));
    assert!(callers("::Cache::create").await.is_empty());
    assert_eq!(
        callers("::Conn::create").await,
        vec![find_method(&nodes, "::Dao::run").qualified_name.clone()]
    );
}

#[tokio::test]
async fn java_catch_parameters_and_inherited_this_fields_are_typed() {
    let src = r#"package probe;
class AppException extends RuntimeException { void report() {} }
class Audit { void report() {} }
class Repo { void save() {} }
class Other { void save() {} }
abstract class BaseService { protected Repo repo; }
class Service extends BaseService {
    void caught() {
        try { } catch (AppException e) { e.report(); }
    }
    void inherited() { this.repo.save(); }
}
"#;
    let (_dir, ts) = index_files(&[("src/probe/Service.java", src)]).await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let callers = |suffix: &str| caller_qualified_names(&ts, find_method(&nodes, suffix));
    let caller = |suffix: &str| find_method(&nodes, suffix).qualified_name.clone();
    assert_eq!(
        callers("::AppException::report").await,
        vec![caller("::Service::caught")]
    );
    assert!(callers("::Audit::report").await.is_empty());
    assert_eq!(
        callers("::Repo::save").await,
        vec![caller("::Service::inherited")]
    );
    assert!(callers("::Other::save").await.is_empty());
}

#[tokio::test]
async fn java_call_with_an_unknown_receiver_is_recorded_as_ambiguous() {
    let src = r#"package probe;
import java.util.List;
class A { void save() {} }
class B { void save() {} }
class C { void close() {} }
class D { void close() {} }
class Caller {
    void run(List<Object> items, StringBuilder builder) {
        items.forEach(x -> x.save());
        builder.close();
    }
}
"#;
    let path = "src/probe/Caller.java";
    let (_dir, ts) = index_files(&[(path, src)]).await;
    let ambiguous = ts
        .db()
        .get_ambiguous_calls(Some(path), 100)
        .await
        .expect("ambiguous calls");
    let names: Vec<&str> = ambiguous
        .iter()
        .map(|call| call.reference_name.rsplit('.').next().unwrap_or_default())
        .collect();
    // The untyped lambda parameter is a genuine tie; a call on a known
    // library type is not.
    assert_eq!(names, vec!["save"], "{ambiguous:?}");
    assert_eq!(ambiguous[0].candidate_node_ids.len(), 2);
}

#[tokio::test]
async fn java_header_ending_in_a_line_comment_still_resolves() {
    let src = "package probe;\n\
        class Base {\n    void inherited() {}\n}\n\
        class Repo extends Base // header note\n{\n\
            public void save(String name) // NOSONAR\n    {\n    }\n\
            public void save(int id) // NOSONAR\n    {\n    }\n}\n\
        class Other extends Base { public void save(String name) {} }\n\
        class User {\n    void run(Repo repo) { repo.save(\"x\"); repo.inherited(); }\n}\n";
    let (_dir, ts) = index_files(&[("src/probe/Repo.java", src)]).await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let callers = |suffix: &str| caller_qualified_names(&ts, find_method(&nodes, suffix));
    let caller = find_method(&nodes, "::User::run").qualified_name.clone();
    let by_name = find_overload(
        &nodes,
        "::Repo::save",
        "public void save(String name) // NOSONAR",
    );
    let by_id = find_overload(
        &nodes,
        "::Repo::save",
        "public void save(int id) // NOSONAR",
    );
    assert_eq!(
        caller_qualified_names(&ts, by_name).await,
        vec![caller.clone()]
    );
    assert!(caller_qualified_names(&ts, by_id).await.is_empty());
    assert!(callers("::Other::save").await.is_empty());
    assert_eq!(callers("::Base::inherited").await, vec![caller]);
}

#[tokio::test]
async fn java_targeted_sync_of_a_deleted_supertype_drops_inherited_call_edges() {
    let b_path = "src/probe/B.java";
    let (dir, ts) = index_files(&[
        ("src/probe/A.java", "package probe; class A extends B {}"),
        (b_path, "package probe; class B extends C {}"),
        (
            "src/probe/C.java",
            "package probe; class C { void foo() {} }",
        ),
        (
            "src/probe/D.java",
            "package probe; class D { void run(A a) { a.foo(); } }",
        ),
    ])
    .await;
    let nodes = ts.get_all_nodes().await.expect("get nodes");
    let foo = find_method(&nodes, "::C::foo").clone();
    assert_eq!(
        caller_qualified_names(&ts, &foo).await,
        vec![find_method(&nodes, "::D::run").qualified_name.clone()]
    );

    fs::remove_file(dir.path().join(b_path)).expect("delete the intermediate supertype");
    ts.sync_if_stale(&[b_path.to_string()])
        .await
        .expect("targeted sync");
    assert!(caller_qualified_names(&ts, &foo).await.is_empty());
}
