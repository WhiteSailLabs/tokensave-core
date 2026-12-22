//! Vue Options API members share the component's scope across option groups.
use std::collections::{HashMap, HashSet};
use std::iter;

use tree_sitter::{Node, Point};

use super::ExtractionState;
use super::TypeScriptExtractor;
use crate::extraction::vue_extractor;
use crate::types::{Edge, EdgeKind, UnresolvedRef};

fn children(node: Node<'_>) -> impl Iterator<Item = Node<'_>> {
    (0..node.named_child_count()).filter_map(move |i| node.named_child(i as u32))
}

// These expressions preserve the runtime value of their operand.
fn unwrap_expression(mut node: Node<'_>) -> Option<Node<'_>> {
    loop {
        node = match node.kind() {
            "parenthesized_expression"
            | "as_expression"
            | "satisfies_expression"
            | "non_null_expression" => children(node).find(|child| !child.is_extra())?,
            "type_assertion" => children(node).filter(|child| !child.is_extra()).last()?,
            _ => return Some(node),
        };
    }
}

fn options<'a>(state: &ExtractionState, export: Node<'a>) -> Option<Node<'a>> {
    let value = unwrap_expression(export.child_by_field_name("value")?)?;
    match value.kind() {
        "object" => Some(value),
        "call_expression"
            if state.node_text(value.child_by_field_name("function")?) == "defineComponent" =>
        {
            children(value.child_by_field_name("arguments")?)
                .find(|child| !child.is_extra())
                .and_then(unwrap_expression)
                .filter(|n| n.kind() == "object")
        }
        _ => None,
    }
}

fn property_name<'source>(name: Node<'_>, source: &'source [u8]) -> Option<&'source str> {
    let text = name.utf8_text(source).ok()?;
    match name.kind() {
        "property_identifier" | "shorthand_property_identifier" => Some(text),
        "string" => {
            let quote = text.chars().next()?;
            text.strip_prefix(quote)?.strip_suffix(quote)
        }
        _ => None,
    }
    .filter(|name| !name.is_empty())
}

fn key(state: &ExtractionState, entry: Node<'_>) -> Option<String> {
    let name = match entry.kind() {
        "pair" => entry.child_by_field_name("key")?,
        "method_definition" => entry.child_by_field_name("name")?,
        "shorthand_property_identifier" | "string" => entry,
        _ => return None,
    };
    property_name(name, &state.source).map(str::to_owned)
}

fn value(entry: Node<'_>) -> Node<'_> {
    entry.child_by_field_name("value").unwrap_or(entry)
}

fn data_object(data: Node<'_>) -> Option<Node<'_>> {
    let body = data.child_by_field_name("body")?;
    let result = if body.kind() == "statement_block" {
        let statement = children(body).find(|n| n.kind() == "return_statement")?;
        children(statement).find(|n| !n.is_extra())?
    } else {
        body
    };
    let object = unwrap_expression(result)?;
    (object.kind() == "object").then_some(object)
}

fn is_function(node: Node<'_>) -> bool {
    matches!(
        node.kind(),
        "method_definition" | "function_expression" | "arrow_function" | "function"
    )
}

fn handlers<'a>(state: &ExtractionState, group: &str, node: Node<'a>) -> Vec<Node<'a>> {
    let mut result = Vec::new();
    let mut collect = |callback: Node<'a>| {
        if is_function(callback) {
            result.push(callback);
        } else if callback.kind() == "object" {
            for item in children(callback) {
                if matches!(
                    (group, key(state, item).as_deref()),
                    ("watch", Some("handler")) | ("computed", Some("get" | "set"))
                ) && is_function(value(item))
                {
                    result.push(value(item));
                }
            }
        }
    };
    if group == "watch" && node.kind() == "array" {
        children(node).for_each(collect);
    } else {
        collect(node);
    }
    result
}

// A nested arrow inherits its receiver. Ordinary functions introduce a new
// receiver, and Vue cannot bind a top-level arrow to the component.
fn component_receiver(call: Node<'_>, bound: &HashSet<usize>) -> bool {
    let mut child = call;
    while let Some(node) = child.parent() {
        match node.kind() {
            // A computed name is evaluated before the method or field
            // initializer gains its own receiver.
            "method_definition" | "field_definition" | "public_field_definition"
                if child.kind() == "computed_property_name" => {}
            "function_expression"
            | "function_declaration"
            | "function"
            | "method_definition"
            | "generator_function"
            | "generator_function_declaration" => return bound.contains(&node.id()),
            "field_definition" | "public_field_definition" | "class_static_block" => return false,
            _ => {}
        }
        child = node;
    }
    false
}

fn component_method_name<'source>(
    source: &'source [u8],
    root: Node<'_>,
    reference: &UnresolvedRef,
    bound: &HashSet<usize>,
) -> Option<&'source str> {
    if reference.reference_kind != EdgeKind::Calls || !reference.reference_name.contains("this") {
        return None;
    }
    let point = Point::new(reference.line as usize, reference.column as usize);
    let start = root.named_descendant_for_point_range(point, point);
    // Chained calls can share a start position. Match the callee of this ref
    // before deciding whether its receiver is the component.
    let calls = iter::successors(start, Node::parent)
        .take_while(|node| node.start_position() == point)
        .filter(|node| node.kind() == "call_expression");
    for call in calls {
        let Some(callee) = call.child_by_field_name("function") else {
            continue;
        };
        if callee.utf8_text(source).ok() != Some(reference.reference_name.as_str()) {
            continue;
        }
        let callee = unwrap_expression(callee)?;
        let receiver = unwrap_expression(callee.child_by_field_name("object")?)?;
        if receiver.kind() != "this" || !component_receiver(call, bound) {
            return None;
        }
        let name = match callee.kind() {
            "member_expression" => callee.child_by_field_name("property")?,
            "subscript_expression" => {
                let index = unwrap_expression(callee.child_by_field_name("index")?)?;
                (index.kind() == "string").then_some(index)?
            }
            _ => return None,
        };
        return property_name(name, source);
    }
    None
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
    let mut bound = HashSet::new();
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
                TypeScriptExtractor::named_field(state, entry, member, Some(&label));
            } else {
                let callbacks = handlers(state, &label, value(entry));
                if callbacks.is_empty() {
                    continue;
                }
                bound.extend(
                    callbacks
                        .iter()
                        .filter(|n| n.kind() != "arrow_function")
                        .map(Node::id),
                );
                let id =
                    TypeScriptExtractor::named_method(state, entry, member.clone(), Some(&label));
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
                    for callback in callbacks {
                        TypeScriptExtractor::extract_call_sites(state, callback, &id);
                    }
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
        if let Some(target) = component_method_name(&state.source, root, &reference, &bound)
            .and_then(|name| methods.get(name))
        {
            state.edges.push(Edge {
                source: reference.from_node_id,
                target: target.clone(),
                kind: EdgeKind::Calls,
                line: Some(reference.line),
                resolved_by: None,
            });
        } else {
            state.unresolved_refs.push(reference);
        }
    }
}
