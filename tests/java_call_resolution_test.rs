//! Regression tests for Java external receiver call resolution, `super` call
//! hierarchy/overload resolution, recursion cycle precision, and cross-language
//! `path-tail-match` compatibility (tokensave-dev/tokensave-cli#1437).

use std::collections::{HashMap, HashSet};
use std::fs;

use tempfile::TempDir;
use tokensave_core::graph::scc::tarjan_scc;
use tokensave_core::resolution::ReferenceResolver;
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{
    Edge, EdgeKind, Node, NodeKind, ResolvedBy, UnresolvedRef, Visibility,
};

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

#[test]
fn cross_language_path_tail_match_preserves_valid_modules_and_rejects_unknown_external_scopes() {
    let make_node = |id: &str, kind: NodeKind, name: &str, qn: &str, file: &str| Node {
        id: id.to_string(),
        kind,
        name: name.to_string(),
        qualified_name: qn.to_string(),
        file_path: file.to_string(),
        start_line: 1,
        attrs_start_line: 1,
        end_line: 5,
        start_column: 0,
        end_column: 1,
        signature: None,
        docstring: None,
        visibility: Visibility::Pub,
        is_async: false,
        branches: 0,
        loops: 0,
        returns: 0,
        max_nesting: 0,
        unsafe_blocks: 0,
        unchecked_calls: 0,
        assertions: 0,
        cognitive_complexity: 0,
        distinct_operators: 0,
        distinct_operands: 0,
        total_operators: 0,
        total_operands: 0,
        updated_at: 0,
        parent_id: None,
    };

    let nodes = vec![
        make_node(
            "file-utils",
            NodeKind::File,
            "src/utils.rs",
            "src/utils.rs",
            "src/utils.rs",
        ),
        make_node(
            "fn-total",
            NodeKind::Function,
            "compute_total",
            "src/utils.rs::compute_total",
            "src/utils.rs",
        ),
        make_node(
            "fn-main",
            NodeKind::Function,
            "main",
            "src/main.rs::main",
            "src/main.rs",
        ),
        make_node(
            "py-collision",
            NodeKind::Method,
            "append",
            "pkg/bag.py::Collision::append",
            "pkg/bag.py",
        ),
        make_node(
            "py-caller",
            NodeKind::Function,
            "run",
            "pkg/app.py::run",
            "pkg/app.py",
        ),
        make_node(
            "ts-collision",
            NodeKind::Method,
            "add",
            "src/collision.ts::Collision::add",
            "src/collision.ts",
        ),
        make_node(
            "ts-caller",
            NodeKind::Function,
            "run",
            "src/app.ts::run",
            "src/app.ts",
        ),
    ];

    let resolver = ReferenceResolver::from_nodes(&nodes);

    // Valid Rust `utils::compute_total` module path continues to resolve via `path-tail-match`.
    let rust_mod_call = UnresolvedRef {
        from_node_id: "fn-main".to_string(),
        reference_name: "utils::compute_total".to_string(),
        reference_kind: EdgeKind::Calls,
        line: 3,
        column: 4,
        file_path: "src/main.rs".to_string(),
    };
    let resolved = resolver
        .resolve_one(&rust_mod_call)
        .expect("Rust module path call must still resolve");
    assert_eq!(resolved.target_node_id, "fn-total");
    assert_eq!(resolved.resolved_by, ResolvedBy::PathTailMatch.as_str());

    // Valid Rust `crate::compute_total` relative path continues to resolve.
    let rust_crate_call = UnresolvedRef {
        reference_name: "crate::compute_total".to_string(),
        ..rust_mod_call.clone()
    };
    let crate_resolved = resolver
        .resolve_one(&rust_crate_call)
        .expect("Rust crate:: path call must still resolve");
    assert_eq!(crate_resolved.target_node_id, "fn-total");

    // External Python / TypeScript typed-receiver refs (`list::append`, `Set::add`)
    // must NOT confirm an unrelated project method via `path-tail-match`.
    let py_external = UnresolvedRef {
        from_node_id: "py-caller".to_string(),
        reference_name: "list::append".to_string(),
        reference_kind: EdgeKind::Calls,
        line: 4,
        column: 4,
        file_path: "pkg/app.py".to_string(),
    };
    assert!(
        resolver.resolve_one(&py_external).is_none(),
        "Python external list::append must not resolve via path-tail-match"
    );

    let ts_external = UnresolvedRef {
        from_node_id: "ts-caller".to_string(),
        reference_name: "Set::add".to_string(),
        reference_kind: EdgeKind::Calls,
        line: 4,
        column: 4,
        file_path: "src/app.ts".to_string(),
    };
    assert!(
        resolver.resolve_one(&ts_external).is_none(),
        "TypeScript external Set::add must not resolve via path-tail-match"
    );
}
