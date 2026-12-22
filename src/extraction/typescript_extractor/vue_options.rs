//! Vue Options API members share the component's scope across option groups.
use std::collections::HashMap;

use tree_sitter::Node;

use super::ExtractionState;
use super::TypeScriptExtractor;
use crate::extraction::vue_extractor;
use crate::types::{Edge, EdgeKind};

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.named_child_count()).filter_map(move |i| node.named_child(i as u32))
}

fn options<'a>(state: &ExtractionState, export: Node<'a>) -> Option<Node<'a>> {
    let value = export.child_by_field_name("value")?;
    match value.kind() {
        "object" => Some(value),
        "call_expression"
            if state.node_text(value.child_by_field_name("function")?) == "defineComponent" =>
        {
            children(value.child_by_field_name("arguments")?)
                .find(|n| n.kind() != "comment")
                .filter(|n| n.kind() == "object")
        }
        _ => None,
    }
}

fn key(state: &ExtractionState, entry: Node<'_>) -> Option<String> {
    let name = match entry.kind() {
        "pair" => entry.child_by_field_name("key")?,
        "method_definition" => entry.child_by_field_name("name")?,
        "shorthand_property_identifier" | "string" => entry,
        _ => return None,
    };
    match name.kind() {
        "property_identifier" | "shorthand_property_identifier" => Some(state.node_text(name)),
        "string" => Some(state.node_text(name).trim_matches(['\'', '"']).to_owned()),
        _ => None,
    }
    .filter(|s| !s.is_empty())
}

fn value(entry: Node<'_>) -> Node<'_> {
    entry.child_by_field_name("value").unwrap_or(entry)
}

fn data_object(data: Node<'_>) -> Option<Node<'_>> {
    let body = data.child_by_field_name("body")?;
    let result = if body.kind() == "statement_block" {
        children(body)
            .find(|n| n.kind() == "return_statement")?
            .named_child(0)?
    } else {
        body
    };
    let object = if result.kind() == "parenthesized_expression" {
        result.named_child(0)?
    } else {
        result
    };
    (object.kind() == "object").then_some(object)
}

fn is_function(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "method_definition" | "function_expression" | "arrow_function" | "function"
    )
}

fn is_handler(state: &ExtractionState, group: &str, node: Node<'_>) -> bool {
    is_function(node)
        || (node.kind() == "object"
            && children(node).any(|item| {
                matches!(
                    (group, key(state, item).as_deref()),
                    ("watch", Some("handler")) | ("computed", Some("get" | "set"))
                ) && is_function(value(item))
            }))
}

pub(super) fn visit(state: &mut ExtractionState, root: Node<'_>) {
    let Some(object) = children(root)
        .filter(|n| n.kind() == "export_statement")
        .find_map(|n| options(state, n))
    else {
        return;
    };
    let Some((name, component)) = vue_extractor::component_identity(&state.file_path) else {
        return;
    };
    state.node_stack.push((name.to_owned(), component.clone()));
    let start = state.unresolved_refs.len();
    let mut methods = HashMap::new();
    for group in children(object) {
        let Some(label) = key(state, group) else {
            continue;
        };
        let container = value(group);
        let (members, fields) = match label.as_str() {
            "props" if matches!(container.kind(), "array" | "object") => (container, true),
            "data" => {
                let Some(fields) = data_object(container) else {
                    continue;
                };
                (fields, true)
            }
            "methods" | "computed" | "watch" if container.kind() == "object" => (container, false),
            _ => continue,
        };
        for entry in children(members) {
            let Some(member) = key(state, entry) else {
                continue;
            };
            let index = state.nodes.len();
            if fields {
                TypeScriptExtractor::named_field(state, entry, member);
            } else {
                if !is_handler(state, &label, value(entry)) {
                    continue;
                }
                let id = TypeScriptExtractor::named_method(state, entry, member.clone());
                if entry.kind() == "pair" {
                    // A pair has no body field. Keep the signature compact even
                    // when the value contains a full getter and setter.
                    let function = value(entry);
                    let end = function
                        .child_by_field_name("body")
                        .unwrap_or(function)
                        .start_byte();
                    state.nodes[index].signature = Some(
                        String::from_utf8_lossy(&state.source[entry.start_byte()..end])
                            .trim_end_matches([' ', ':'])
                            .to_owned(),
                    );
                    state.nodes[index].is_async =
                        TypeScriptExtractor::has_child_kind(function, "async");
                    TypeScriptExtractor::extract_call_sites(state, function, &id);
                }
                if label == "methods" {
                    methods.insert(member, id);
                }
            }
            state.nodes[index].parent_id = Some(component.clone());
        }
    }
    state.node_stack.pop();
    // Resolve forward calls only after all methods in the component are known.
    let calls = state.unresolved_refs.split_off(start);
    for reference in calls {
        if reference.reference_kind == EdgeKind::Calls {
            if let Some(target) = reference
                .reference_name
                .strip_prefix("this.")
                .and_then(|name| methods.get(name))
            {
                state.edges.push(Edge {
                    source: reference.from_node_id,
                    target: target.clone(),
                    kind: EdgeKind::Calls,
                    line: Some(reference.line),
                    resolved_by: None,
                });
                continue;
            }
        }
        state.unresolved_refs.push(reference);
    }
}
