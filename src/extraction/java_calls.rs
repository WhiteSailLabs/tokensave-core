//! Call-site evidence shared by Java extraction and project-wide resolution.

use std::cell::RefCell;

use serde::{Deserialize, Serialize};
use tree_sitter::{Node, Parser};

use crate::types::NodeKind;

const PREFIX: &str = "<java-call:";
const METHOD_REFERENCE_PREFIX: &str = "<java-method-ref:";

thread_local! {
    static PARSER: RefCell<Option<Parser>> = RefCell::new({
        let mut parser = Parser::new();
        parser
            .set_language(&super::ts_provider::language("java"))
            .ok()
            .map(|()| parser)
    });
}

pub(crate) fn parse_declaration<T>(
    source: &str,
    inspect: impl FnOnce(Node<'_>) -> Option<T>,
) -> Option<T> {
    let tree = PARSER.with_borrow_mut(|parser| parser.as_mut()?.parse(source, None))?;
    inspect(tree.root_node().named_child(0)?)
}

pub(crate) fn has_modifier(declaration: Node<'_>, name: &str) -> bool {
    let mut cursor = declaration.walk();
    let found = declaration
        .named_children(&mut cursor)
        .filter(|child| child.kind() == "modifiers")
        .any(|modifiers| {
            let mut cursor = modifiers.walk();
            let found = modifiers
                .children(&mut cursor)
                .any(|modifier| modifier.kind() == name);
            found
        });
    found
}

/// Receiver chains deeper than this are recorded as [`Receiver::Unknown`]:
/// every link nests the evidence of the links before it, so an unbounded
/// builder chain would grow quadratically in storage.
pub(crate) const MAX_CHAIN_DEPTH: usize = 8;

/// Upper bound on an encoded reference name. Hosts read `reference_name`
/// as call-site text and may refuse longer names (tokensave-mcp's
/// vulnerability evidence scan stops at 512 bytes), so longer evidence is
/// dropped rather than stored.
pub(crate) const MAX_ENCODED_REFERENCE: usize = 512;

#[derive(Serialize, Deserialize)]
pub(crate) enum Receiver {
    Enclosing,
    Super(Option<String>),
    Value(String),
    Type(String),
    /// The lexically selected class in the caller's file. Two block-local
    /// declarations can have the same qualified name, even on the same line.
    Local {
        name: String,
        line: u32,
        column: u32,
        static_only: bool,
    },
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
    /// Prefixes `spelling` with this evidence. Should serialization fail, or
    /// the result exceed [`MAX_ENCODED_REFERENCE`], the bare spelling is kept
    /// and resolves as a reference without evidence.
    pub fn encode(&self, spelling: &str) -> String {
        serde_json::to_string(self)
            .ok()
            .map(|evidence| format!("{PREFIX}{evidence}>::{spelling}"))
            .filter(|encoded| encoded.len() <= MAX_ENCODED_REFERENCE)
            .unwrap_or_else(|| spelling.to_string())
    }

    pub fn decode(reference: &str) -> Option<Self> {
        let (evidence, _) = reference.strip_prefix(PREFIX)?.split_once(">::")?;
        serde_json::from_str(evidence).ok()
    }
}

/// Method reference evidence has its own marker so a failed lookup cannot
/// fall through to ordinary `Uses` name matching.
pub(crate) fn encode_method_reference(receiver: &Receiver, spelling: &str) -> String {
    let evidence = serde_json::to_string(receiver).unwrap_or_default();
    let encoded = format!("{METHOD_REFERENCE_PREFIX}{evidence}>::{spelling}");
    if encoded.len() <= MAX_ENCODED_REFERENCE {
        encoded
    } else {
        format!("{METHOD_REFERENCE_PREFIX}>::{spelling}")
    }
}

pub(crate) fn decode_method_reference(reference: &str) -> Option<Receiver> {
    let (evidence, _) = reference
        .strip_prefix(METHOD_REFERENCE_PREFIX)?
        .split_once(">::")?;
    serde_json::from_str(evidence).ok()
}

pub(crate) fn is_method_reference(reference: &str) -> bool {
    reference.starts_with(METHOD_REFERENCE_PREFIX)
}

/// Constructor references are indexed by the class or constructor name.
pub(crate) fn constructor_reference_leaf(reference: &str) -> Option<&str> {
    if !is_method_reference(reference) {
        return None;
    }
    let owner = spelling(reference).strip_suffix("::new")?;
    let mut depth = 0usize;
    let mut leaf_start = 0;
    for (index, ch) in owner.bytes().enumerate() {
        match ch {
            b'<' => depth += 1,
            b'>' => depth = depth.saturating_sub(1),
            b'.' if depth == 0 => leaf_start = index + 1,
            _ => {}
        }
    }
    owner[leaf_start..].split('<').next().map(str::trim)
}

/// The reference as written in the source, without its call evidence.
pub(crate) fn spelling(reference: &str) -> &str {
    reference
        .strip_prefix(PREFIX)
        .or_else(|| reference.strip_prefix(METHOD_REFERENCE_PREFIX))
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
            Some(with_dimensions(element, node))
        }
        "type_identifier" | "integral_type" | "floating_point_type" | "boolean_type" => {
            Some(node.utf8_text(source).ok()?.to_string())
        }
        _ => None,
    }
}

/// Java allows dimensions both in the shared type and after a declarator's name.
pub(crate) fn with_dimensions(mut ty: String, declaration: Node<'_>) -> String {
    if let Some(dimensions) = declaration.child_by_field_name("dimensions") {
        let mut cursor = dimensions.walk();
        let rank = dimensions
            .children(&mut cursor)
            .filter(|child| child.kind() == "[")
            .count();
        ty.push_str(&"[]".repeat(rank));
    }
    ty
}

pub(crate) struct FieldDeclaration {
    pub ty: String,
    pub is_private: bool,
    pub is_public: bool,
    pub is_static: bool,
}

impl FieldDeclaration {
    pub fn signature(&self, name: &str) -> String {
        let access = match (self.is_private, self.is_public) {
            (true, _) => "private ",
            (_, true) => "public ",
            _ => "",
        };
        let is_static = if self.is_static { "static " } else { "" };
        format!("{access}{is_static}{} {name}", self.ty)
    }
}

/// Read the named field's type and its access and static modifiers. The first declarator
/// can be read without parsing its initializer. Later ones require the full
/// tree because an initializer can itself contain commas.
pub(crate) fn field_declaration(declaration: &str, name: &str) -> Option<FieldDeclaration> {
    let parse = |declaration| {
        let source = format!("class Holder {{ {declaration}\n; }}");
        parse_declaration(&source, |class| {
            let body = class.child_by_field_name("body")?;
            let mut cursor = body.walk();
            let field = body
                .named_children(&mut cursor)
                .find(|child| child.kind() == "field_declaration")?;
            let mut cursor = field.walk();
            let declarator = field
                .children_by_field_name("declarator", &mut cursor)
                .find(|child| {
                    child
                        .child_by_field_name("name")
                        .and_then(|ident| ident.utf8_text(source.as_bytes()).ok())
                        == Some(name)
                })?;
            let ty = field.child_by_field_name("type")?;
            if ty.has_error() {
                return None;
            }
            Some(FieldDeclaration {
                ty: with_dimensions(type_name(ty, source.as_bytes())?, declarator),
                is_private: has_modifier(field, "private"),
                is_public: has_modifier(field, "public"),
                is_static: has_modifier(field, "static"),
            })
        })
    };
    let header = field_header(declaration);
    parse(header).or_else(|| {
        if header == declaration {
            None
        } else {
            parse(declaration)
        }
    })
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
    NodeKind::Constructor,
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
fn field_header(declaration: &str) -> &str {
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
    use super::{
        constructor_reference_leaf, encode_method_reference, field_header, spelling, Invocation,
        Receiver, MAX_ENCODED_REFERENCE,
    };

    #[test]
    fn constructor_reference_leaf_skips_generic_arguments() {
        for (owner, leaf) in [
            ("Outer<String>.Inner", "Inner"),
            ("Outer<Map<String, List<X>>>.Inner<T>", "Inner"),
            ("Outer<foo.Bar<Baz>>.Inner", "Inner"),
            ("Outer.Inner", "Inner"),
            ("ArrayList<String>", "ArrayList"),
            ("java.util.ArrayList", "ArrayList"),
        ] {
            let reference = encode_method_reference(&Receiver::Unknown, &format!("{owner}::new"));
            assert_eq!(
                constructor_reference_leaf(&reference),
                Some(leaf),
                "{owner}"
            );
        }
    }

    #[test]
    fn oversized_evidence_keeps_the_bare_spelling() {
        let small = Invocation {
            receiver: Receiver::Value("Repo".into()),
            arguments: vec![None],
        };
        let encoded = small.encode("repo.save");
        assert_ne!(encoded, "repo.save");
        assert_eq!(spelling(&encoded), "repo.save");

        let large = Invocation {
            receiver: Receiver::Value("R".repeat(MAX_ENCODED_REFERENCE)),
            arguments: vec![],
        };
        assert_eq!(large.encode("repo.save"), "repo.save");
    }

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
