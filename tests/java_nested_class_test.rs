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
