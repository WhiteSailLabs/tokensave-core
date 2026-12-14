//! Call-site evidence shared by Java extraction and project-wide resolution.

use serde::{Deserialize, Serialize};
use tree_sitter::Node;

use crate::types::NodeKind;

const PREFIX: &str = "<java-call:";

/// Receiver chains deeper than this are recorded as [`Receiver::Unknown`]:
/// every link nests the evidence of the links before it, so an unbounded
/// builder chain would grow quadratically in storage.
pub(crate) const MAX_CHAIN_DEPTH: usize = 8;

#[derive(Serialize, Deserialize)]
pub(crate) enum Receiver {
    Enclosing,
    Super(Option<String>),
    Value(String),
    Type(String),
    Result(Box<Invocation>, String),
    /// A simple name with no lexical binding: a field the enclosing types
    /// inherit, resolved against their hierarchies.
    Field(String),
    /// A qualified `Outer.this`.
    Outer(String),
    Unknown,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Invocation {
    pub receiver: Receiver,
    pub arguments: Vec<Option<String>>,
}

impl Invocation {
    /// Prefixes `spelling` with this evidence. Should serialization fail, the
    /// bare spelling is kept and resolves as a reference without evidence.
    pub fn encode(&self, spelling: &str) -> String {
        serde_json::to_string(self).map_or_else(
            |_| spelling.to_string(),
            |evidence| format!("{PREFIX}{evidence}>::{spelling}"),
        )
    }

    pub fn decode(reference: &str) -> Option<Self> {
        let (evidence, _) = reference.strip_prefix(PREFIX)?.split_once(">::")?;
        serde_json::from_str(evidence).ok()
    }
}

/// The reference as written in the source, without its call evidence.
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

/// Node kinds whose declarations Java call resolution reads: packages and
/// imports to name types, type headers for the hierarchy, and method and
/// field declarations for overloads, return types and field types.
const SURFACE_KINDS: &[NodeKind] = &[
    NodeKind::Package,
    NodeKind::Use,
    NodeKind::Class,
    NodeKind::InnerClass,
    NodeKind::Interface,
    NodeKind::Enum,
    NodeKind::Method,
    NodeKind::AbstractMethod,
    NodeKind::Field,
];

/// One comparable entry of a Java file's resolution surface, or `None` for a
/// node that resolution does not read.
pub(crate) fn surface_key(
    kind: &NodeKind,
    qualified_name: &str,
    signature: Option<&str>,
) -> Option<String> {
    SURFACE_KINDS.contains(kind).then(|| {
        format!(
            "{}\u{1f}{qualified_name}\u{1f}{}",
            kind.as_str(),
            signature.unwrap_or_default()
        )
    })
}

/// The sorted resolution surface of a file's extracted nodes. A change to it
/// can rebind calls made from other files, through a superclass, interface,
/// return type or field type; a body-only edit leaves it unchanged.
pub(crate) fn surface(nodes: &[crate::types::Node]) -> Vec<String> {
    let mut keys: Vec<String> = nodes
        .iter()
        .filter_map(|node| surface_key(&node.kind, &node.qualified_name, node.signature.as_deref()))
        .collect();
    keys.sort_unstable();
    keys
}

/// Whether a path is a Java source file.
pub(crate) fn is_java_path(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|extension| extension == "java")
}

/// The part of a Java field declaration before its first initializer: the
/// modifiers, type and first declarator. An `=` inside annotation arguments,
/// string or character literals, or comments does not start an initializer.
pub(crate) fn field_header(declaration: &str) -> &str {
    let bytes = declaration.as_bytes();
    let mut depth = 0usize;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            quote @ (b'"' | b'\'') => {
                index += 1;
                while index < bytes.len() && bytes[index] != quote {
                    index += if bytes[index] == b'\\' { 2 } else { 1 };
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'/') => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                index += 2;
                while index + 1 < bytes.len() && &bytes[index..index + 2] != b"*/" {
                    index += 1;
                }
                index += 1;
            }
            b'=' if depth == 0 => return declaration[..index].trim_end(),
            _ => {}
        }
        index += 1;
    }
    declaration
}

#[cfg(test)]
mod tests {
    use super::field_header;

    #[test]
    fn field_header_stops_at_the_initializer() {
        assert_eq!(field_header("private Repo repo;"), "private Repo repo;");
        assert_eq!(
            field_header("static final int[] SIZES = {1, 2};"),
            "static final int[] SIZES"
        );
        assert_eq!(
            field_header(r#"@Value(key = "a=b") @Named(value = ')') String name = "x=y";"#),
            r#"@Value(key = "a=b") @Named(value = ')') String name"#
        );
        assert_eq!(
            field_header(
                "/* a = b */ Map<String, List<Integer>> map // c = d\n = new HashMap<>();"
            ),
            "/* a = b */ Map<String, List<Integer>> map // c = d"
        );
        assert_eq!(field_header("int a = 1, b = 2;"), "int a");
    }
}
