//! Regression tests for the members of a Java enum: fields, constructors,
//! methods and nested types declared after its constants.

use std::fs;

use tempfile::TempDir;
use tokensave_core::extraction::{JavaExtractor, LanguageExtractor};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, NodeKind};

const PLANET_SRC: &str = r#"package probe;

interface Sized { double radius(); }

class Units {
    static double km(double value) { return value; }
}

enum Planet implements Sized {
    MERCURY(2439.7),
    EARTH(6371.0);

    private final double radius;

    Planet(double radius) {
        this.radius = radius;
    }

    @Override
    public double radius() {
        return Units.km(radius);
    }

    static class Catalog {
        Planet first() { return MERCURY; }
    }
}

class Outer {
    enum Nested { A; void run() { Units.km(1.0); } }
}
"#;

#[test]
fn enum_members_are_extracted_under_the_enum() {
    let result = JavaExtractor.extract("src/probe/Planet.java", PLANET_SRC);
    let find = |kind: NodeKind, qualified: &str| {
        result
            .nodes
            .iter()
            .find(|node| node.kind == kind && node.qualified_name.ends_with(qualified))
            .unwrap_or_else(|| {
                panic!(
                    "{kind:?} {qualified} not found in {:?}",
                    result
                        .nodes
                        .iter()
                        .map(|node| (&node.kind, &node.qualified_name))
                        .collect::<Vec<_>>()
                )
            })
    };
    let planet = find(NodeKind::Enum, "::Planet");
    let members = [
        find(NodeKind::EnumVariant, "::Planet::EARTH"),
        find(NodeKind::Field, "::Planet::radius"),
        find(NodeKind::Constructor, "::Planet::Planet"),
        find(NodeKind::Method, "::Planet::radius"),
        find(NodeKind::InnerClass, "::Planet::Catalog"),
    ];
    for member in members {
        assert!(
            result
                .edges
                .iter()
                .any(|edge| edge.kind == EdgeKind::Contains
                    && edge.source == planet.id
                    && edge.target == member.id),
            "{} is not contained in the enum",
            member.qualified_name
        );
    }
    find(NodeKind::Method, "::Outer::Nested::run");
    assert!(
        result
            .unresolved_refs
            .iter()
            .any(|reference| reference.reference_kind == EdgeKind::Implements
                && reference.from_node_id == planet.id
                && reference.reference_name == "Sized"),
        "the enum's `implements` clause is not recorded"
    );
}

#[tokio::test]
async fn calls_from_enum_methods_resolve() {
    let dir = TempDir::new().expect("create temp dir");
    let path = dir.path().join("src/probe/Planet.java");
    fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
    fs::write(&path, PLANET_SRC).expect("write fixture");
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.sync().await.expect("sync");

    let nodes = ts.get_all_nodes().await.expect("nodes");
    let km = nodes
        .iter()
        .find(|node| node.qualified_name.ends_with("::Units::km"))
        .expect("Units.km");
    let mut callers: Vec<String> = ts
        .get_callers(&km.id, 1)
        .await
        .expect("callers")
        .into_iter()
        .map(|(node, _)| node.qualified_name)
        .collect();
    callers.sort();
    assert_eq!(
        callers,
        vec![
            "src/probe/Planet.java::Outer::Nested::run".to_string(),
            "src/probe/Planet.java::Planet::radius".to_string(),
        ]
    );
}

const OPERATION_SRC: &str = r#"package probe;

class Log {
    static void plus() {}
    static void times() {}
}

enum Operation {
    PLUS {
        @Override
        int apply(int a, int b) { Log.plus(); return a + b; }
    },
    TIMES {
        @Override
        int apply(int a, int b) { Log.times(); return a * b; }
    };

    abstract int apply(int a, int b);
}
"#;

#[test]
fn members_of_an_enum_constant_body_belong_to_the_constant() {
    let result = JavaExtractor.extract("src/probe/Operation.java", OPERATION_SRC);
    for constant in ["PLUS", "TIMES"] {
        let variant = result
            .nodes
            .iter()
            .find(|node| {
                node.kind == NodeKind::EnumVariant
                    && node
                        .qualified_name
                        .ends_with(&format!("::Operation::{constant}"))
            })
            .unwrap_or_else(|| panic!("constant {constant} not found"));
        let method = result
            .nodes
            .iter()
            .find(|node| {
                node.kind == NodeKind::Method
                    && node
                        .qualified_name
                        .ends_with(&format!("::Operation::{constant}::apply"))
            })
            .unwrap_or_else(|| {
                panic!(
                    "{constant}::apply not found in {:?}",
                    result
                        .nodes
                        .iter()
                        .map(|node| (&node.kind, &node.qualified_name))
                        .collect::<Vec<_>>()
                )
            });
        assert!(result
            .edges
            .iter()
            .any(|edge| edge.kind == EdgeKind::Contains
                && edge.source == variant.id
                && edge.target == method.id));
    }
    let ids: std::collections::HashSet<_> = result.nodes.iter().map(|node| &node.id).collect();
    assert_eq!(ids.len(), result.nodes.len(), "node ids collide");
}

#[tokio::test]
async fn calls_from_an_enum_constant_body_resolve() {
    let dir = TempDir::new().expect("create temp dir");
    let path = dir.path().join("src/probe/Operation.java");
    fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
    fs::write(&path, OPERATION_SRC).expect("write fixture");
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.sync().await.expect("sync");

    let nodes = ts.get_all_nodes().await.expect("nodes");
    for (target, caller) in [("plus", "PLUS"), ("times", "TIMES")] {
        let target = nodes
            .iter()
            .find(|node| node.qualified_name.ends_with(&format!("::Log::{target}")))
            .expect("Log method");
        let callers: Vec<String> = ts
            .get_callers(&target.id, 1)
            .await
            .expect("callers")
            .into_iter()
            .map(|(node, _)| node.qualified_name)
            .collect();
        assert_eq!(
            callers,
            vec![format!(
                "src/probe/Operation.java::Operation::{caller}::apply"
            )]
        );
    }
}

#[tokio::test]
async fn enum_constant_bodies_resolve_qualified_nested_static_factories() {
    let dir = TempDir::new().expect("create temp dir");
    for package in ["settings", "other"] {
        let path = dir.path().join(format!("src/{package}/Config.java"));
        fs::create_dir_all(path.parent().expect("parent")).expect("create package");
        fs::write(
            path,
            format!(
                r#"package {package};
import java.util.function.BiConsumer;
import java.util.function.Supplier;

public class Config {{
    public static class Validator {{
        public static Validator with(BiConsumer<String, Object> check,
                                     Supplier<String> description) {{
            return new Validator();
        }}
    }}
}}
"#
            ),
        )
        .expect("write factory");
    }

    let source = r#"package probe;
import settings.Config;

enum Mode {
    PRIMARY {
        @Override
        Object validator() {
            return Config.Validator.with((name, value) -> {}, () -> "primary");
        }
    },
    SECONDARY {
        @Override
        Object validator() {
            return other.Config.Validator.with((name, value) -> {}, () -> "secondary");
        }
    };

    abstract Object validator();
}
"#;
    let path = dir.path().join("src/probe/Mode.java");
    fs::create_dir_all(path.parent().expect("parent")).expect("create package");
    fs::write(&path, source).expect("write enum");
    let ts = TokenSave::init(dir.path()).await.expect("init");
    ts.sync().await.expect("sync");

    let nodes = ts.get_all_nodes().await.expect("nodes");
    for (package, variant, spelling) in [
        ("settings", "PRIMARY", "return Config.Validator.with"),
        ("other", "SECONDARY", "return other.Config.Validator.with"),
    ] {
        let target_name = format!("src/{package}/Config.java::Config::Validator::with");
        let target = nodes
            .iter()
            .find(|node| node.qualified_name == target_name)
            .expect("nested static factory");
        let callers = ts.get_callers(&target.id, 1).await.expect("callers");
        let [(caller, edge)] = callers.as_slice() else {
            panic!("expected exactly one caller of {target_name}, got {callers:?}");
        };
        assert_eq!(
            caller.qualified_name,
            format!("src/probe/Mode.java::Mode::{variant}::validator")
        );
        // The factory invocation itself happens outside both lambda bodies.
        let call_line = source.lines().position(|line| line.contains(spelling));
        assert_eq!(edge.kind, EdgeKind::Calls);
        assert_eq!(edge.line, call_line.map(|line| line as u32));
    }
}
