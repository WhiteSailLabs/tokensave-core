//! Call-site evidence shared by Java extraction and project-wide resolution.

use serde::{Deserialize, Serialize};
use tree_sitter::Node;

const PREFIX: &str = "<java-call:";

#[derive(Serialize, Deserialize)]
pub(crate) enum Receiver {
    Enclosing,
    Super(Option<String>),
    Value(String),
    Type(String),
    Result(Box<Invocation>, String),
    Unknown,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Invocation {
    pub receiver: Receiver,
    pub arguments: Vec<Option<String>>,
}

impl Invocation {
    pub fn encode(&self, spelling: &str) -> String {
        let evidence = serde_json::to_string(self).expect("Java call evidence is serializable");
        format!("{PREFIX}{evidence}>::{spelling}")
    }

    pub fn decode(reference: &str) -> Option<Self> {
        let (evidence, _) = reference.strip_prefix(PREFIX)?.split_once(">::")?;
        serde_json::from_str(evidence).ok()
    }
}

pub(crate) fn spelling(reference: &str) -> &str {
    reference
        .strip_prefix(PREFIX)
        .and_then(|encoded| encoded.split_once(">::"))
        .map_or(reference, |(_, spelling)| spelling)
}

/// Erase generic arguments while retaining qualification and array rank.
pub(crate) fn type_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "generic_type" => type_name(node.named_child(0)?, source),
        "scoped_type_identifier" => {
            let mut cursor = node.walk();
            let mut parts = node
                .named_children(&mut cursor)
                .filter_map(|part| type_name(part, source));
            Some(format!("{}.{}", parts.next()?, parts.next()?))
        }
        "array_type" => {
            let element = type_name(node.child_by_field_name("element")?, source)?;
            let dimensions = node
                .child_by_field_name("dimensions")?
                .utf8_text(source)
                .ok()?;
            Some(format!(
                "{element}{}",
                "[]".repeat(dimensions.matches('[').count())
            ))
        }
        "type_identifier" | "integral_type" | "floating_point_type" | "boolean_type" => {
            Some(node.utf8_text(source).ok()?.to_string())
        }
        _ => None,
    }
}
