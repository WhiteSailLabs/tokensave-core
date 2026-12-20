#![cfg(feature = "lang-rattle")]
#![allow(clippy::unwrap_used)]

use std::fs;

use tempfile::TempDir;
use tokensave_core::extraction::{ts_provider, LanguageRegistry};
use tokensave_core::tokensave::TokenSave;
use tokensave_core::types::{EdgeKind, NodeKind};

const ROOT: &str = r#"
mod helpers;
use crate::helpers::increment;

pub struct Counter {
    pub value: u32,
}

impl Counter {
    pub fn next(&self) -> u32
        requires { True }
        ensures { result >= self.now.value }
    {
        increment(self.value)
    }
}

pub fn min(a: u32, b: u32) -> u32 {
    if a < b { a } else { b }
}

pub fn evaluate(counter: &Counter) -> u32 {
    let value = counter.next();
    std::cmp::min(value, 100)
}
"#;

const HELPERS: &str = r#"
pub fn increment(value: u32) -> u32
    requires { value < 100 }
    ensures { result = value + 1 }
{
    prove! { trivial };
    value + 1
}
"#;

#[test]
fn rattle_and_rust_have_distinct_grammars() {
    let registry = LanguageRegistry::new();
    assert_eq!(
        registry
            .extractor_for_file("lib.rt")
            .unwrap()
            .language_name(),
        "Rattle"
    );
    assert_eq!(
        registry
            .extractor_for_file("lib.rs")
            .unwrap()
            .language_name(),
        "Rust"
    );

    let mut parser = tree_sitter::Parser::new();
    for (path, source) in [
        ("lib.rt", ROOT),
        ("helpers.rt", HELPERS),
        ("lib.rs", "fn rust() { let ghost = 1; }"),
    ] {
        parser
            .set_language(&ts_provider::language_for_path(path).unwrap())
            .unwrap();
        let tree = parser.parse(source, None).unwrap();
        let root = tree.root_node();
        assert!(!root.has_error(), "{path}: {}", root.to_sexp());
    }
}

#[tokio::test]
async fn indexes_rattle_symbols_and_resolves_imports_and_calls() {
    let project = TempDir::new().unwrap();
    fs::create_dir(project.path().join("src")).unwrap();
    fs::write(project.path().join("src/lib.rt"), ROOT).unwrap();
    fs::write(project.path().join("src/helpers.rt"), HELPERS).unwrap();

    let cg = TokenSave::init(project.path()).await.unwrap();
    cg.index_all().await.unwrap();

    let nodes = cg.get_all_nodes().await.unwrap();
    let edges = cg.get_all_edges().await.unwrap();
    let find = |kind, name, file| {
        nodes
            .iter()
            .find(|node| node.kind == kind && node.name == name && node.file_path == file)
            .unwrap_or_else(|| panic!("missing {name} in {file}"))
    };
    find(NodeKind::Struct, "Counter", "src/lib.rt");
    let next = find(NodeKind::Method, "next", "src/lib.rt");
    assert_eq!(next.signature.as_deref(), Some("pub fn next(&self) -> u32"));
    let evaluate = find(NodeKind::Function, "evaluate", "src/lib.rt");
    let import = find(NodeKind::Use, "crate::helpers::increment", "src/lib.rt");
    let increment = find(NodeKind::Function, "increment", "src/helpers.rt");

    for (kind, source, target) in [
        (EdgeKind::Uses, import, increment),
        (EdgeKind::Calls, next, increment),
        (EdgeKind::Calls, evaluate, next),
    ] {
        let targets: Vec<_> = edges
            .iter()
            .filter(|edge| edge.kind == kind && edge.source == source.id)
            .map(|edge| edge.target.as_str())
            .collect();
        assert_eq!(targets, [&*target.id], "{kind:?} from {}", source.name);
    }

    let unresolved = cg.db().get_unresolved_refs().await.unwrap();
    assert!(unresolved.iter().any(|reference| {
        reference.reference_kind == EdgeKind::Calls
            && reference.from_node_id == evaluate.id
            && reference.reference_name == "std::cmp::min"
    }));
}
