/// Tree-sitter based Java source code extractor.
///
/// Parses Java source files and emits nodes and edges for the code graph.
use std::collections::HashMap;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tree_sitter::{Node as TsNode, Parser, Tree};

use crate::extraction::complexity::{count_complexity, JAVA_COMPLEXITY};
use crate::types::{
    generate_node_id, Edge, EdgeKind, ExtractionResult, Node, NodeKind, UnresolvedRef, Visibility,
};

/// Extracts code graph nodes and edges from Java source files using tree-sitter.
pub struct JavaExtractor;

pub(crate) const JAVA_LOCAL_CALL_REF_PREFIX: &str = "<local-receiver>::";

struct BodyClassMethod {
    id: String,
    parameter_count: usize,
    variadic: bool,
}

struct BodyClassMethods {
    owner_id: String,
    has_explicit_base: bool,
    by_name: HashMap<String, Vec<BodyClassMethod>>,
}

/// Internal state used during AST traversal.
struct ExtractionState {
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    unresolved_refs: Vec<UnresolvedRef>,
    errors: Vec<String>,
    /// Stack of (name, `node_id`) for building qualified names and parent edges.
    node_stack: Vec<(String, String)>,
    file_path: String,
    source: Vec<u8>,
    timestamp: u64,
    /// Track nesting depth to distinguish inner classes from top-level classes.
    class_depth: usize,
    /// Track whether we are inside an interface (for abstract method detection).
    inside_interface: bool,
    /// The source position distinguishes method-local types with the same name.
    body_class_scope: Option<String>,
    body_class_methods: Option<BodyClassMethods>,
    has_local_classes: bool,
    local_receiver_methods: HashMap<usize, BodyClassMethods>,
}

impl ExtractionState {
    fn new(file_path: &str, source: &str) -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self {
            nodes: Vec::new(),
            edges: Vec::new(),
            unresolved_refs: Vec::new(),
            errors: Vec::new(),
            node_stack: Vec::new(),
            file_path: file_path.to_string(),
            source: source.as_bytes().to_vec(),
            timestamp,
            class_depth: 0,
            inside_interface: false,
            body_class_scope: None,
            body_class_methods: None,
            has_local_classes: false,
            local_receiver_methods: HashMap::new(),
        }
    }

    fn node_id(&self, kind: &NodeKind, name: &str, line: u32) -> String {
        match &self.body_class_scope {
            Some(scope) => {
                generate_node_id(&self.file_path, kind, &format!("{scope}::{name}"), line)
            }
            None => generate_node_id(&self.file_path, kind, name, line),
        }
    }

    /// Returns the current qualified name prefix from the node stack.
    fn qualified_prefix(&self) -> String {
        crate::extraction::ts_state::scoped_qualified_name(&self.file_path, &self.node_stack)
    }

    /// Returns the current parent node ID, or None if at file root level.
    fn parent_node_id(&self) -> Option<&str> {
        self.node_stack.last().map(|(_, id)| id.as_str())
    }

    /// Gets the text of a tree-sitter node from the source.
    fn node_text(&self, node: TsNode<'_>) -> String {
        node.utf8_text(&self.source)
            .unwrap_or("<invalid utf8>")
            .to_string()
    }
}

impl JavaExtractor {
    /// Extract code graph nodes and edges from a Java source file.
    ///
    /// `file_path` is used for qualified names and node IDs (not for I/O).
    /// `source` is the Java source code to parse.
    pub fn extract_java(file_path: &str, source: &str) -> ExtractionResult {
        let start = Instant::now();
        let mut state = ExtractionState::new(file_path, source);

        let tree = match Self::parse_source(source) {
            Ok(tree) => tree,
            Err(msg) => {
                state.errors.push(msg);
                return Self::build_result(state, start);
            }
        };

        // Create the File root node.
        let file_node = Node {
            id: generate_node_id(file_path, &NodeKind::File, file_path, 0),
            kind: NodeKind::File,
            name: file_path.to_string(),
            qualified_name: file_path.to_string(),
            file_path: file_path.to_string(),
            start_line: 0,
            attrs_start_line: 0,
            end_line: source.lines().count().saturating_sub(1) as u32,
            start_column: 0,
            end_column: 0,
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
            updated_at: state.timestamp,
            parent_id: None,
        };
        let file_node_id = file_node.id.clone();
        state.nodes.push(file_node);
        state.node_stack.push((file_path.to_string(), file_node_id));

        // Walk the AST.
        let root = tree.root_node();
        state.has_local_classes = Self::has_local_classes(root);
        Self::visit_children(&mut state, root);

        state.node_stack.pop();

        Self::build_result(state, start)
    }

    /// Parse source code into a tree-sitter AST.
    fn parse_source(source: &str) -> Result<Tree, String> {
        let mut parser = Parser::new();
        let language = crate::extraction::ts_provider::language("java");
        parser
            .set_language(&language)
            .map_err(|e| format!("failed to load Java grammar: {e}"))?;
        parser
            .parse(source, None)
            .ok_or_else(|| "tree-sitter parse returned None".to_string())
    }

    /// Visit all children of a node.
    fn visit_children(state: &mut ExtractionState, node: TsNode<'_>) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                Self::visit_node(state, child);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Visit a single AST node, dispatching on its type.
    fn visit_node(state: &mut ExtractionState, node: TsNode<'_>) {
        match node.kind() {
            "package_declaration" => Self::visit_package(state, node),
            "import_declaration" => Self::visit_import(state, node),
            "class_declaration" => Self::visit_class(state, node),
            "interface_declaration" => Self::visit_interface(state, node),
            "enum_declaration" => Self::visit_enum(state, node),
            "annotation_type_declaration" => Self::visit_annotation_type(state, node),
            "method_declaration" => Self::visit_method(state, node),
            "constructor_declaration" => Self::visit_constructor(state, node),
            "field_declaration" => Self::visit_field(state, node),
            "static_initializer" => Self::visit_static_initializer(state, node),
            "marker_annotation" | "annotation" => {
                // Annotations at the top level (not inside modifiers) are visited here.
                // But most annotations are inside modifiers of declarations; those are
                // handled in the declaration visitors directly.
            }
            _ => {
                // Recurse into children for any unhandled node types.
                Self::visit_children(state, node);
            }
        }
    }

    /// Extract a package declaration.
    fn visit_package(state: &mut ExtractionState, node: TsNode<'_>) {
        let text = state.node_text(node);
        // Package text is like "package com.example.app;"
        let pkg_name = text
            .trim()
            .strip_prefix("package ")
            .unwrap_or(&text)
            .trim_end_matches(';')
            .trim()
            .to_string();

        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), pkg_name);
        let id = generate_node_id(&state.file_path, &NodeKind::Package, &pkg_name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Package,
            name: pkg_name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(text.trim().to_string()),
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
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent (the file).
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    /// Extract an import declaration as a Use node.
    fn visit_import(state: &mut ExtractionState, node: TsNode<'_>) {
        let text = state.node_text(node);
        // Strip "import " prefix, optional "static ", and trailing ";"
        let path = text
            .trim()
            .strip_prefix("import ")
            .unwrap_or(&text)
            .trim()
            .strip_prefix("static ")
            .unwrap_or(text.trim().strip_prefix("import ").unwrap_or(&text).trim())
            .trim_end_matches(';')
            .trim()
            .to_string();

        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), path);
        let id = generate_node_id(&state.file_path, &NodeKind::Use, &path, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Use,
            name: path.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(text.trim().to_string()),
            docstring: None,
            visibility: Visibility::Private,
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
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Unresolved Uses reference.
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id: id,
            reference_name: path,
            reference_kind: EdgeKind::Uses,
            line: start_line,
            column: start_column,
            file_path: state.file_path.clone(),
        });
    }

    /// Extract a class declaration.
    fn visit_class(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let id = Self::push_class_node(state, node, &name);

        // Extract extends/implements.
        Self::extract_superclass(state, node, &id);
        Self::extract_super_interfaces(state, node, &id);

        // Extract generic type parameters.
        Self::extract_type_parameters(state, node, &id);

        Self::visit_class_body(state, name, id, node.child_by_field_name("body"));
    }

    /// Visits an anonymous class (`new Type() { ... }`) as a class named
    /// `<anonymous>` that holds the methods of its body.
    fn visit_anonymous_class(state: &mut ExtractionState, creation: TsNode<'_>, body: TsNode<'_>) {
        Self::with_body_class_identity(state, creation, "<anonymous>", |state| {
            let name = "<anonymous>".to_string();
            let id = Self::push_class_node(state, creation, &name);
            Self::visit_class_body(state, name, id, Some(body));
        });
    }

    fn with_body_class_identity<T>(
        state: &mut ExtractionState,
        declaration: TsNode<'_>,
        marker: &str,
        visit: impl FnOnce(&mut ExtractionState) -> T,
    ) -> T {
        let position = declaration.start_position();
        let outer_scope = state
            .body_class_scope
            .replace(format!("{marker}@{}:{}", position.row, position.column));
        let result = visit(state);
        state.body_class_scope = outer_scope;
        result
    }

    /// Visits the members of a class body with the class on the node stack.
    fn visit_class_body(
        state: &mut ExtractionState,
        name: String,
        id: String,
        body: Option<TsNode<'_>>,
    ) {
        let outer_methods = state.body_class_methods.take();
        if let Some(body) = body.filter(|_| state.body_class_scope.is_some()) {
            state.body_class_methods = Some(Self::body_class_methods(state, body, id.clone()));
        }

        state.node_stack.push((name, id));
        state.class_depth += 1;
        if let Some(body) = body {
            Self::visit_children(state, body);
        }
        state.class_depth -= 1;
        state.node_stack.pop();
        state.body_class_methods = outer_methods;
    }

    /// Visits the local and anonymous classes in a method or constructor body,
    /// scoped under that member. `extract_call_sites` skips their bodies.
    fn visit_body_classes(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        owner_name: &str,
        owner_id: &str,
    ) {
        let mut cursor = node.walk();
        if !cursor.goto_first_child() {
            return;
        }
        loop {
            let child = cursor.node();
            match child.kind() {
                "class_declaration" => {
                    Self::with_owner(state, owner_name, owner_id, |state| {
                        Self::with_body_class_identity(state, child, "<local>", |state| {
                            Self::visit_class(state, child);
                        });
                    });
                }
                "class_body" if node.kind() == "object_creation_expression" => {
                    Self::with_owner(state, owner_name, owner_id, |state| {
                        Self::visit_anonymous_class(state, node, child);
                    });
                }
                "method_declaration" | "constructor_declaration" => {}
                _ => Self::visit_body_classes(state, child, owner_name, owner_id),
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }

    /// Runs `visit` with a method or constructor as the enclosing scope of
    /// the classes it declares.
    fn with_owner(
        state: &mut ExtractionState,
        owner_name: &str,
        owner_id: &str,
        visit: impl FnOnce(&mut ExtractionState),
    ) {
        state
            .node_stack
            .push((owner_name.to_string(), owner_id.to_string()));
        visit(state);
        state.node_stack.pop();
    }

    /// Pushes a class or inner class node for `node` and its `Contains` edge
    /// from the enclosing scope, returning the node ID.
    fn push_class_node(state: &mut ExtractionState, node: TsNode<'_>, name: &str) -> String {
        let name = name.to_string();
        let visibility = Self::extract_java_visibility(node, state);
        let docstring = Self::extract_java_docstring(state, node);
        let signature = Some(Self::extract_declaration_signature(state, node));
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);

        // Determine if this is an inner class or a top-level class.
        let kind = if state.class_depth > 0 {
            NodeKind::InnerClass
        } else {
            NodeKind::Class
        };

        let id = state.node_id(&kind, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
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
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
        id
    }

    /// Extract an interface declaration.
    fn visit_interface(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_java_visibility(node, state);
        let docstring = Self::extract_java_docstring(state, node);
        let signature = Some(Self::extract_declaration_signature(state, node));
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.node_id(&NodeKind::Interface, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Interface,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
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
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Extract type parameters.
        Self::extract_type_parameters(state, node, &id);

        // Visit interface body. Methods inside an interface with no block are AbstractMethod.
        let prev_inside_interface = state.inside_interface;
        state.inside_interface = true;
        state.node_stack.push((name, id));
        state.class_depth += 1;
        if let Some(body) = node.child_by_field_name("body") {
            Self::visit_children(state, body);
        }
        state.class_depth -= 1;
        state.node_stack.pop();
        state.inside_interface = prev_inside_interface;
    }

    /// Extract an enum declaration with its constants.
    fn visit_enum(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_java_visibility(node, state);
        let docstring = Self::extract_java_docstring(state, node);
        let signature = Some(Self::extract_declaration_signature(state, node));
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.node_id(&NodeKind::Enum, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Enum,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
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
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        Self::extract_super_interfaces(state, node, &id);

        // Extract enum constants from the enum_body.
        let body = node.child_by_field_name("body");
        state.node_stack.push((name.clone(), id.clone()));
        if let Some(body) = body {
            Self::extract_enum_constants(state, body);
        }
        state.node_stack.pop();

        // Fields, constructors, methods and nested types follow the constants
        // in `enum_body_declarations`, and are members like a class's.
        let declarations = body.and_then(|body| {
            let mut cursor = body.walk();
            let found = body
                .named_children(&mut cursor)
                .find(|child| child.kind() == "enum_body_declarations");
            found
        });
        Self::visit_class_body(state, name, id, declarations);
    }

    /// Extract enum constants from an `enum_body` node.
    fn extract_enum_constants(state: &mut ExtractionState, body: TsNode<'_>) {
        let mut cursor = body.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "enum_constant" {
                    Self::extract_single_enum_constant(state, child);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract a single enum constant as an `EnumVariant` node.
    fn extract_single_enum_constant(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.node_id(&NodeKind::EnumVariant, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::EnumVariant,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(state.node_text(node).trim().to_string()),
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
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent (the enum).
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // A constant with a body (`A { void m() {} }`) is an anonymous
        // subclass of the enum; its members belong to the constant.
        if let Some(body) = node.child_by_field_name("body") {
            Self::with_body_class_identity(state, node, "<constant>", |state| {
                Self::visit_class_body(state, name, id, Some(body));
            });
        }
    }

    /// Extract an annotation type declaration (@interface).
    fn visit_annotation_type(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_java_visibility(node, state);
        let docstring = Self::extract_java_docstring(state, node);
        let signature = Some(Self::extract_declaration_signature(state, node));
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.node_id(&NodeKind::Annotation, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Annotation,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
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
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    fn has_method_body(node: TsNode<'_>) -> bool {
        node.child_by_field_name("body").is_some() || Self::has_child_of_kind(node, "block")
    }

    fn method_kind(state: &ExtractionState, node: TsNode<'_>, has_body: bool) -> NodeKind {
        if Self::has_modifier(node, state, "abstract") || (state.inside_interface && !has_body) {
            NodeKind::AbstractMethod
        } else {
            NodeKind::Method
        }
    }

    fn visit_method(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_java_visibility(node, state);
        let docstring = Self::extract_java_docstring(state, node);
        let signature = Some(Self::extract_declaration_signature(state, node));
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);

        let has_body = Self::has_method_body(node);
        let kind = Self::method_kind(state, node, has_body);

        let id = state.node_id(&kind, &name, start_line);
        let metrics = count_complexity(node, &JAVA_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: metrics.branches,
            loops: metrics.loops,
            returns: metrics.returns,
            max_nesting: metrics.max_nesting,
            unsafe_blocks: metrics.unsafe_blocks,
            unchecked_calls: metrics.unchecked_calls,
            assertions: metrics.assertions,
            cognitive_complexity: metrics.cognitive_complexity,
            distinct_operators: metrics.distinct_operators,
            distinct_operands: metrics.distinct_operands,
            total_operators: metrics.total_operators,
            total_operands: metrics.total_operands,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Extract annotations on this method from its modifiers.
        Self::extract_annotations_from_modifiers(state, node, &id);

        // Extract type references from parameter and return type.
        Self::extract_type_refs(state, node, &id);

        // Extract call sites from the method body.
        if has_body {
            Self::extract_member_calls(state, node, &id);
            Self::visit_body_classes(state, node, &name, &id);
        }
    }

    /// Extract a constructor declaration.
    fn visit_constructor(state: &mut ExtractionState, node: TsNode<'_>) {
        let name = Self::extract_name(state, node).unwrap_or_else(|| "<anonymous>".to_string());
        let visibility = Self::extract_java_visibility(node, state);
        let docstring = Self::extract_java_docstring(state, node);
        let signature = Some(Self::extract_declaration_signature(state, node));
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.node_id(&NodeKind::Constructor, &name, start_line);
        let metrics = count_complexity(node, &JAVA_COMPLEXITY, &state.source);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::Constructor,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature,
            docstring,
            visibility,
            is_async: false,
            branches: metrics.branches,
            loops: metrics.loops,
            returns: metrics.returns,
            max_nesting: metrics.max_nesting,
            unsafe_blocks: metrics.unsafe_blocks,
            unchecked_calls: metrics.unchecked_calls,
            assertions: metrics.assertions,
            cognitive_complexity: metrics.cognitive_complexity,
            distinct_operators: metrics.distinct_operators,
            distinct_operands: metrics.distinct_operands,
            total_operators: metrics.total_operators,
            total_operands: metrics.total_operands,
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id.clone(),
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }

        // Extract type references from parameter types.
        Self::extract_type_refs(state, node, &id);

        // Extract call sites from the constructor body.
        Self::extract_member_calls(state, node, &id);
        Self::visit_body_classes(state, node, &name, &id);
    }

    /// Extract field declarations. Each `variable_declarator` in the field becomes a Field node.
    fn visit_field(state: &mut ExtractionState, node: TsNode<'_>) {
        let visibility = Self::extract_java_visibility(node, state);
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let signature_text = state.node_text(node).trim().to_string();

        // Iterate over variable_declarator children to extract each field name.
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "variable_declarator" {
                    // The variable_declarator contains an identifier as its "name" field.
                    let field_name = child.child_by_field_name("name").map_or_else(
                        || {
                            Self::extract_name(state, child)
                                .unwrap_or_else(|| "<anonymous>".to_string())
                        },
                        |n| state.node_text(n),
                    );

                    let qualified_name = format!("{}::{}", state.qualified_prefix(), field_name);
                    let id = state.node_id(&NodeKind::Field, &field_name, start_line);

                    let graph_node = Node {
                        id: id.clone(),
                        kind: NodeKind::Field,
                        name: field_name,
                        qualified_name,
                        file_path: state.file_path.clone(),
                        start_line,
                        attrs_start_line: start_line,
                        end_line,
                        start_column,
                        end_column,
                        signature: Some(signature_text.clone()),
                        docstring: None,
                        visibility: visibility.clone(),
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
                        updated_at: state.timestamp,
                        parent_id: None,
                    };
                    state.nodes.push(graph_node);

                    // Contains edge from parent.
                    if let Some(parent_id) = state.parent_node_id() {
                        state.edges.push(Edge {
                            source: parent_id.to_string(),
                            target: id,
                            kind: EdgeKind::Contains,
                            line: Some(start_line),
                            resolved_by: None,
                        });
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract a static initializer block.
    fn visit_static_initializer(state: &mut ExtractionState, node: TsNode<'_>) {
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let name = format!("<static_init>:{start_line}");
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
        let id = state.node_id(&NodeKind::InitBlock, &name, start_line);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::InitBlock,
            name,
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some("static { ... }".to_string()),
            docstring: None,
            visibility: Visibility::Private,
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
            updated_at: state.timestamp,
            parent_id: None,
        };
        state.nodes.push(graph_node);

        // Contains edge from parent.
        if let Some(parent_id) = state.parent_node_id() {
            state.edges.push(Edge {
                source: parent_id.to_string(),
                target: id,
                kind: EdgeKind::Contains,
                line: Some(start_line),
                resolved_by: None,
            });
        }
    }

    // ----------------------------
    // Helper extraction methods
    // ----------------------------

    /// Extract the name of a node by looking for a "name" field child.
    fn extract_name(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        node.child_by_field_name("name").map(|n| state.node_text(n))
    }

    /// Extract Java visibility from modifiers child.
    fn extract_java_visibility(node: TsNode<'_>, state: &ExtractionState) -> Visibility {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "modifiers" {
                    let text = state.node_text(child);
                    if text.contains("public") {
                        return Visibility::Pub;
                    } else if text.contains("protected") {
                        return Visibility::PubCrate;
                    } else if text.contains("private") {
                        return Visibility::Private;
                    }
                    // No access modifier → package-private, map to Private.
                    return Visibility::Private;
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        // No modifiers at all → package-private, map to Private.
        Visibility::Private
    }

    /// Check if a node has a specific modifier keyword.
    fn has_modifier(node: TsNode<'_>, state: &ExtractionState, modifier: &str) -> bool {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "modifiers" {
                    let text = state.node_text(child);
                    return text.split_whitespace().any(|w| w == modifier);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        false
    }

    /// Check if a node has a direct child of a given kind.
    fn has_child_of_kind(node: TsNode<'_>, kind: &str) -> bool {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                if cursor.node().kind() == kind {
                    return true;
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        false
    }

    /// Extract the declaration signature (text from start up to the opening `{`).
    fn extract_declaration_signature(state: &ExtractionState, node: TsNode<'_>) -> String {
        let text = state.node_text(node);
        if let Some(brace_pos) = text.find('{') {
            text[..brace_pos].trim().to_string()
        } else {
            // For declarations without a body (e.g., abstract methods ending with `;`).
            text.trim_end_matches(';').trim().to_string()
        }
    }

    /// Extract Java-style doc comments (/** ... */) preceding a declaration.
    fn extract_java_docstring(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let mut current = node.prev_named_sibling();
        while let Some(sibling) = current {
            match sibling.kind() {
                "block_comment" => {
                    let text = state.node_text(sibling);
                    if text.starts_with("/**") {
                        return Some(Self::clean_javadoc(&text));
                    }
                    // Skip non-javadoc block comments.
                    current = sibling.prev_named_sibling();
                }
                "line_comment" => {
                    current = sibling.prev_named_sibling();
                }
                _ => break,
            }
        }
        None
    }

    /// Clean a Javadoc comment block, stripping the /** and */ markers and leading * on each line.
    fn clean_javadoc(comment: &str) -> String {
        let trimmed = comment.trim();
        // Strip /** prefix and */ suffix.
        let inner = if trimmed.starts_with("/**") && trimmed.ends_with("*/") {
            if trimmed.len() >= 5 {
                &trimmed[3..trimmed.len() - 2]
            } else {
                "" // Handles "/**/"
            }
        } else {
            trimmed
        };

        inner
            .lines()
            .map(|line| {
                let l = line.trim();
                l.strip_prefix("* ")
                    .or_else(|| l.strip_prefix('*'))
                    .unwrap_or(l)
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string()
    }

    /// Extract superclass (extends) from a `class_declaration`.
    fn extract_superclass(state: &mut ExtractionState, node: TsNode<'_>, class_id: &str) {
        // In tree-sitter-java, `superclass` is a named child of class_declaration.
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "superclass" {
                    // The superclass node contains the type identifier.
                    let mut inner_cursor = child.walk();
                    if inner_cursor.goto_first_child() {
                        loop {
                            let inner_child = inner_cursor.node();
                            if inner_child.is_named()
                                && inner_child.kind() != "extends"
                                && inner_child.kind() != "superclass"
                            {
                                let type_name = state.node_text(inner_child);
                                state.unresolved_refs.push(UnresolvedRef {
                                    from_node_id: class_id.to_string(),
                                    reference_name: type_name,
                                    reference_kind: EdgeKind::Extends,
                                    line: inner_child.start_position().row as u32,
                                    column: inner_child.start_position().column as u32,
                                    file_path: state.file_path.clone(),
                                });
                                break;
                            }
                            if !inner_cursor.goto_next_sibling() {
                                break;
                            }
                        }
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract `super_interfaces` (implements) from a `class_declaration`.
    fn extract_super_interfaces(state: &mut ExtractionState, node: TsNode<'_>, class_id: &str) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "super_interfaces" {
                    // Inside super_interfaces there is a type_list containing type_identifiers.
                    Self::extract_type_list_as_implements(state, child, class_id);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract types from a `type_list` as Implements unresolved refs.
    fn extract_type_list_as_implements(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        class_id: &str,
    ) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.is_named()
                    && (child.kind() == "type_identifier" || child.kind() == "generic_type")
                {
                    let type_name = state.node_text(child);
                    state.unresolved_refs.push(UnresolvedRef {
                        from_node_id: class_id.to_string(),
                        reference_name: type_name,
                        reference_kind: EdgeKind::Implements,
                        line: child.start_position().row as u32,
                        column: child.start_position().column as u32,
                        file_path: state.file_path.clone(),
                    });
                } else if child.kind() == "type_list" {
                    // Recurse into nested type_list.
                    Self::extract_type_list_as_implements(state, child, class_id);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract type parameters (generics) from a declaration.
    fn extract_type_parameters(state: &mut ExtractionState, node: TsNode<'_>, parent_id: &str) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "type_parameters" {
                    Self::extract_type_params_from_list(state, child, parent_id);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract individual `type_parameter` nodes from a `type_parameters` node.
    fn extract_type_params_from_list(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        parent_id: &str,
    ) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "type_parameter" {
                    let param_name = state.node_text(child);
                    // Extract just the type name (first identifier).
                    let name = param_name.split_whitespace().next().unwrap_or(&param_name);
                    let start_line = child.start_position().row as u32;
                    let end_line = child.end_position().row as u32;
                    let start_column = child.start_position().column as u32;
                    let end_column = child.end_position().column as u32;
                    let qualified_name = format!("{}::{}", state.qualified_prefix(), name);
                    let id = state.node_id(&NodeKind::GenericParam, name, start_line);

                    let graph_node = Node {
                        id: id.clone(),
                        kind: NodeKind::GenericParam,
                        name: name.to_string(),
                        qualified_name,
                        file_path: state.file_path.clone(),
                        start_line,
                        attrs_start_line: start_line,
                        end_line,
                        start_column,
                        end_column,
                        signature: Some(param_name.trim().to_string()),
                        docstring: None,
                        visibility: Visibility::Private,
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
                        updated_at: state.timestamp,
                        parent_id: None,
                    };
                    state.nodes.push(graph_node);

                    // Contains edge from parent.
                    state.edges.push(Edge {
                        source: parent_id.to_string(),
                        target: id,
                        kind: EdgeKind::Contains,
                        line: Some(start_line),
                        resolved_by: None,
                    });
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract annotations from the modifiers of a declaration and create
    /// `AnnotationUsage` nodes and Annotates edges/refs.
    fn extract_annotations_from_modifiers(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        target_id: &str,
    ) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "modifiers" {
                    Self::extract_annotations_from_node(state, child, target_id);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Search inside a modifiers node for `marker_annotation` and annotation nodes.
    fn extract_annotations_from_node(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        target_id: &str,
    ) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "marker_annotation" || child.kind() == "annotation" {
                    let annot_name = Self::extract_annotation_name(state, child);
                    let start_line = child.start_position().row as u32;
                    let end_line = child.end_position().row as u32;
                    let start_column = child.start_position().column as u32;
                    let end_column = child.end_position().column as u32;
                    let qualified_name = format!("{}::@{}", state.qualified_prefix(), annot_name);
                    let id = state.node_id(&NodeKind::AnnotationUsage, &annot_name, start_line);

                    let graph_node = Node {
                        id: id.clone(),
                        kind: NodeKind::AnnotationUsage,
                        name: annot_name.clone(),
                        qualified_name,
                        file_path: state.file_path.clone(),
                        start_line,
                        attrs_start_line: start_line,
                        end_line,
                        start_column,
                        end_column,
                        signature: Some(state.node_text(child).trim().to_string()),
                        docstring: None,
                        visibility: Visibility::Private,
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
                        updated_at: state.timestamp,
                        parent_id: None,
                    };
                    state.nodes.push(graph_node);

                    // Annotates unresolved ref (annotation → target method/class).
                    state.unresolved_refs.push(UnresolvedRef {
                        from_node_id: id.clone(),
                        reference_name: annot_name,
                        reference_kind: EdgeKind::Annotates,
                        line: start_line,
                        column: start_column,
                        file_path: state.file_path.clone(),
                    });

                    // Also create a direct Annotates edge from the annotation to the target.
                    state.edges.push(Edge {
                        source: id,
                        target: target_id.to_string(),
                        kind: EdgeKind::Annotates,
                        line: Some(start_line),
                        resolved_by: None,
                    });
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract the name from an annotation node (e.g., "Override" from "@Override").
    fn extract_annotation_name(state: &ExtractionState, node: TsNode<'_>) -> String {
        // Annotation nodes have a child that is the name (identifier or scoped_identifier).
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.is_named()
                    && (child.kind() == "identifier" || child.kind() == "scoped_identifier")
                {
                    return state.node_text(child);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        // Fallback: extract from text.
        let text = state.node_text(node);
        text.trim_start_matches('@').to_string()
    }

    /// Extract type references from parameter types and return type.
    ///
    /// In Java, `formal_parameter` children contain a `type_identifier` (or
    /// `generic_type` wrapping one). The method's return type also appears as a
    /// `type_identifier` direct child.
    fn extract_type_refs(state: &mut ExtractionState, node: TsNode<'_>, fn_node_id: &str) {
        let java_builtins: &[&str] = &[
            "void",
            "int",
            "long",
            "short",
            "byte",
            "char",
            "float",
            "double",
            "boolean",
            "String",
            "Object",
            "Integer",
            "Long",
            "Short",
            "Byte",
            "Character",
            "Float",
            "Double",
            "Boolean",
            "Void",
        ];

        let mut cursor = node.walk();
        if !cursor.goto_first_child() {
            return;
        }
        loop {
            let child = cursor.node();
            match child.kind() {
                "formal_parameters" => {
                    Self::extract_type_refs(state, child, fn_node_id);
                }
                "formal_parameter" | "spread_parameter" | "type_identifier" | "generic_type" => {
                    Self::collect_java_type_ids(state, child, fn_node_id, java_builtins);
                }
                _ => {}
            }
            if !cursor.goto_next_sibling() {
                break;
            }
        }
    }

    /// Recursively collect `type_identifier` nodes and emit "uses" refs.
    fn collect_java_type_ids(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        fn_node_id: &str,
        builtins: &[&str],
    ) {
        if node.kind() == "type_identifier" {
            let type_name = state.node_text(node);
            if !builtins.contains(&type_name.as_str()) {
                state.unresolved_refs.push(UnresolvedRef {
                    from_node_id: fn_node_id.to_string(),
                    reference_name: type_name,
                    reference_kind: EdgeKind::Uses,
                    line: node.start_position().row as u32,
                    column: node.start_position().column as u32,
                    file_path: state.file_path.clone(),
                });
            }
            return;
        }
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                Self::collect_java_type_ids(state, cursor.node(), fn_node_id, builtins);
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Recursively find `method_invocation` and `object_creation_expression` nodes inside a
    /// given node and create unresolved Calls references.
    /// Type name of the nearest enclosing class (for `this` receivers).
    fn enclosing_class_type(state: &ExtractionState) -> Option<String> {
        state
            .node_stack
            .iter()
            .rev()
            .find(|(_, id)| id.starts_with("class:"))
            .map(|(name, _)| name.clone())
    }

    /// Normalizes a Java type expression to a bare type name: drops generics,
    /// array brackets, and any package/qualifier prefix. `List<Foo>` -> `List`,
    /// `com.x.Service[]` -> `Service`.
    fn normalize_type_name(raw: &str) -> Option<String> {
        let mut s = raw.trim();
        if let Some(p) = s.find(['<', '[', ' ']) {
            s = &s[..p];
        }
        let seg = s.rsplit('.').next().unwrap_or(s).trim();
        let first = seg.chars().next()?;
        if !first.is_alphabetic() && first != '_' {
            return None;
        }
        Some(seg.to_string())
    }

    /// Builds a `var-name -> type-name` table from typed parameters, local
    /// variable declarations (declared type, or `new T(...)` when `var`), and
    /// `this`.
    fn collect_var_types(
        state: &ExtractionState,
        fn_node: TsNode<'_>,
        self_type: Option<&str>,
    ) -> std::collections::HashMap<String, String> {
        let mut map = std::collections::HashMap::new();
        if let Some(t) = self_type {
            map.insert("this".to_string(), t.to_string());
        }
        if let Some(params) = fn_node.child_by_field_name("parameters") {
            let mut cursor = params.walk();
            if cursor.goto_first_child() {
                loop {
                    let p = cursor.node();
                    if p.kind() == "formal_parameter" {
                        if let (Some(ty), Some(name)) =
                            (p.child_by_field_name("type"), p.child_by_field_name("name"))
                        {
                            if let Some(tn) = Self::normalize_type_name(&state.node_text(ty)) {
                                map.insert(state.node_text(name), tn);
                            }
                        }
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
        if let Some(body) = fn_node.child_by_field_name("body") {
            Self::collect_local_types(state, body, &mut map);
        }
        map
    }

    /// Records `local_variable_declaration` types (declared type, or the
    /// constructed type for `var x = new T()`), skipping nested type bodies.
    fn collect_local_types(
        state: &ExtractionState,
        node: TsNode<'_>,
        map: &mut std::collections::HashMap<String, String>,
    ) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let c = cursor.node();
                if c.kind() == "local_variable_declaration" {
                    let declared = c
                        .child_by_field_name("type")
                        .map(|t| state.node_text(t))
                        .filter(|t| t != "var");
                    let mut dc = c.walk();
                    if dc.goto_first_child() {
                        loop {
                            let d = dc.node();
                            if d.kind() == "variable_declarator" {
                                if let Some(name) = d.child_by_field_name("name") {
                                    let ty = declared
                                        .as_deref()
                                        .and_then(Self::normalize_type_name)
                                        .or_else(|| {
                                            d.child_by_field_name("value").and_then(|v| {
                                                (v.kind() == "object_creation_expression")
                                                    .then(|| v.child_by_field_name("type"))
                                                    .flatten()
                                                    .and_then(|t| {
                                                        Self::normalize_type_name(
                                                            &state.node_text(t),
                                                        )
                                                    })
                                            })
                                        });
                                    if let Some(t) = ty {
                                        map.insert(state.node_text(name), t);
                                    }
                                }
                            }
                            if !dc.goto_next_sibling() {
                                break;
                            }
                        }
                    }
                }
                if !matches!(c.kind(), "class_declaration" | "method_declaration") {
                    Self::collect_local_types(state, c, map);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    fn extract_member_calls(state: &mut ExtractionState, node: TsNode<'_>, id: &str) {
        let self_type = if state.body_class_scope.is_none() {
            Self::enclosing_class_type(state)
        } else {
            None
        };
        let var_types = Self::collect_var_types(state, node, self_type.as_deref());
        // Keep the raw references ahead of typed fallbacks when both resolve
        // to the same edge.
        let mut typed_refs = Vec::new();
        Self::extract_call_sites(state, node, id, &var_types, &mut typed_refs);
        state.unresolved_refs.extend(typed_refs);
    }

    fn is_local_class(node: TsNode<'_>) -> bool {
        node.kind() == "class_declaration" && node.parent().is_some_and(Self::is_local_block)
    }

    fn is_local_block(node: TsNode<'_>) -> bool {
        matches!(
            node.kind(),
            "block" | "constructor_body" | "switch_block_statement_group"
        )
    }

    fn has_local_classes(node: TsNode<'_>) -> bool {
        let mut cursor = node.walk();
        loop {
            if Self::is_local_class(cursor.node()) {
                return true;
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return false;
                }
            }
        }
    }

    fn variable_declarator<'tree>(
        state: &ExtractionState,
        declaration: TsNode<'tree>,
        name: &str,
    ) -> Option<TsNode<'tree>> {
        let mut cursor = declaration.walk();
        let mut declarators = declaration
            .named_children(&mut cursor)
            .filter(|node| node.kind() == "variable_declarator");
        declarators.find(|node| {
            node.child_by_field_name("name")
                .is_some_and(|ident| state.node_text(ident) == name)
        })
    }

    fn declared_or_inferred_type<'tree>(
        state: &ExtractionState,
        declaration: TsNode<'tree>,
        binding: TsNode<'tree>,
    ) -> Option<TsNode<'tree>> {
        let ty = declaration.child_by_field_name("type")?;
        if state.node_text(ty) != "var" {
            return Some(ty);
        }
        let value = binding.child_by_field_name("value")?;
        (value.kind() == "object_creation_expression")
            .then(|| value.child_by_field_name("type"))
            .flatten()
    }

    fn receiver_declared_type<'tree>(
        state: &ExtractionState,
        object: TsNode<'tree>,
        name: &str,
    ) -> Option<TsNode<'tree>> {
        let has_name = |node: TsNode<'tree>| {
            node.child_by_field_name("name")
                .is_some_and(|ident| state.node_text(ident) == name)
        };
        for node in std::iter::successors(Some(object), TsNode::parent) {
            let Some(parent) = node.parent() else { break };
            if Self::is_local_block(parent) {
                for sibling in
                    std::iter::successors(node.prev_named_sibling(), TsNode::prev_named_sibling)
                        .filter(|sibling| sibling.kind() == "local_variable_declaration")
                {
                    if let Some(binding) = Self::variable_declarator(state, sibling, name) {
                        return Self::declared_or_inferred_type(state, sibling, binding);
                    }
                }
            }
            match parent.kind() {
                "method_declaration" | "constructor_declaration" | "lambda_expression" => {
                    let Some(parameters) = parent.child_by_field_name("parameters") else {
                        continue;
                    };
                    if parameters.kind() == "identifier" && state.node_text(parameters) == name {
                        return None;
                    }
                    let mut cursor = parameters.walk();
                    for parameter in parameters.named_children(&mut cursor) {
                        if has_name(parameter) {
                            return parameter.child_by_field_name("type");
                        }
                        if (parameter.kind() == "identifier" && state.node_text(parameter) == name)
                            || (parameter.kind() == "spread_parameter"
                                && Self::variable_declarator(state, parameter, name).is_some())
                        {
                            return None;
                        }
                    }
                }
                "class_body" => {
                    let mut cursor = parent.walk();
                    for field in parent
                        .named_children(&mut cursor)
                        .filter(|node| node.kind() == "field_declaration")
                    {
                        if Self::variable_declarator(state, field, name).is_some() {
                            return field.child_by_field_name("type");
                        }
                    }
                }
                "for_statement" => {
                    if let Some(init) = parent
                        .child_by_field_name("init")
                        .filter(|init| *init != node && init.kind() == "local_variable_declaration")
                    {
                        if let Some(binding) = Self::variable_declarator(state, init, name) {
                            return Self::declared_or_inferred_type(state, init, binding);
                        }
                    }
                }
                "enhanced_for_statement"
                    if parent.child_by_field_name("body") == Some(node) && has_name(parent) =>
                {
                    return parent.child_by_field_name("type");
                }
                "catch_clause" => {
                    let mut cursor = parent.walk();
                    if parent
                        .named_children(&mut cursor)
                        .any(|child| child.kind() == "catch_formal_parameter" && has_name(child))
                    {
                        return None;
                    }
                }
                "try_with_resources_statement"
                    if parent.child_by_field_name("body") == Some(node) =>
                {
                    if let Some(resources) = parent.child_by_field_name("resources") {
                        let mut cursor = resources.walk();
                        let resource = resources.named_children(&mut cursor).find(|r| has_name(*r));
                        if let Some(resource) = resource {
                            return Self::declared_or_inferred_type(state, resource, resource);
                        }
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn visible_local_class<'tree>(
        state: &ExtractionState,
        ty: TsNode<'tree>,
    ) -> Option<TsNode<'tree>> {
        let name_node = if ty.kind() == "generic_type" {
            ty.named_child(0)?
        } else {
            ty
        };
        if name_node.kind() != "type_identifier" {
            return None;
        }
        let name = state.node_text(name_node);
        for node in std::iter::successors(Some(ty), TsNode::parent) {
            if Self::is_local_class(node)
                && Self::extract_name(state, node).as_deref() == Some(name.as_str())
            {
                return Some(node);
            }
            if node.parent().is_some_and(Self::is_local_block) {
                for sibling in
                    std::iter::successors(node.prev_named_sibling(), TsNode::prev_named_sibling)
                {
                    if Self::is_local_class(sibling)
                        && Self::extract_name(state, sibling).as_deref() == Some(name.as_str())
                    {
                        return Some(sibling);
                    }
                }
            }
            if node.kind() == "class_body" {
                let mut cursor = node.walk();
                if node.named_children(&mut cursor).any(|member| {
                    member.kind() == "class_declaration"
                        && Self::extract_name(state, member).as_deref() == Some(name.as_str())
                }) {
                    return None;
                }
            }
        }
        None
    }

    fn local_receiver_class<'tree>(
        state: &ExtractionState,
        object: TsNode<'tree>,
    ) -> Option<(TsNode<'tree>, bool)> {
        if !state.has_local_classes || object.kind() != "identifier" {
            return None;
        }
        let ty = Self::receiver_declared_type(state, object, &state.node_text(object))?;
        let declared = Self::visible_local_class(state, ty)?;
        // A `var` initialized with an anonymous subclass can dispatch to its override.
        let exact = ty.parent().is_none_or(|parent| {
            parent.kind() != "object_creation_expression"
                || !Self::has_child_of_kind(parent, "class_body")
        });
        Some((declared, exact))
    }

    fn local_receiver_target(
        state: &mut ExtractionState,
        declaration: TsNode<'_>,
        invocation: TsNode<'_>,
    ) -> Option<String> {
        let key = declaration.id();
        if !state.local_receiver_methods.contains_key(&key) {
            let body = declaration.child_by_field_name("body")?;
            let name = Self::extract_name(state, declaration)?;
            let methods = Self::with_body_class_identity(state, declaration, "<local>", |state| {
                let id = state.node_id(
                    &NodeKind::InnerClass,
                    &name,
                    declaration.start_position().row as u32,
                );
                Self::body_class_methods(state, body, id)
            });
            state.local_receiver_methods.insert(key, methods);
        }
        Self::body_class_target(state, invocation, state.local_receiver_methods.get(&key)?)
    }

    fn body_class_methods(
        state: &ExtractionState,
        body: TsNode<'_>,
        owner_id: String,
    ) -> BodyClassMethods {
        BodyClassMethods {
            owner_id,
            has_explicit_base: body.parent().is_none_or(|declaration| {
                declaration.kind() != "class_declaration"
                    || Self::has_child_of_kind(declaration, "superclass")
                    || Self::has_child_of_kind(declaration, "super_interfaces")
            }),
            by_name: Self::collect_body_class_methods(state, body),
        }
    }

    fn collect_body_class_methods(
        state: &ExtractionState,
        body: TsNode<'_>,
    ) -> HashMap<String, Vec<BodyClassMethod>> {
        let mut by_name: HashMap<String, Vec<BodyClassMethod>> = HashMap::new();
        let mut cursor = body.walk();
        for method in body.named_children(&mut cursor) {
            if method.kind() != "method_declaration" {
                continue;
            }
            let (Some(name), Some(parameters)) = (
                Self::extract_name(state, method),
                method.child_by_field_name("parameters"),
            ) else {
                continue;
            };
            let mut parameters_cursor = parameters.walk();
            let mut parameter_count = 0;
            let mut variadic = false;
            for param in parameters.named_children(&mut parameters_cursor) {
                match param.kind() {
                    "formal_parameter" => parameter_count += 1,
                    "spread_parameter" => variadic = true,
                    _ => {}
                }
            }
            let kind = Self::method_kind(state, method, Self::has_method_body(method));
            let id = state.node_id(&kind, &name, method.start_position().row as u32);
            by_name.entry(name).or_default().push(BodyClassMethod {
                id,
                parameter_count,
                variadic,
            });
        }
        by_name
    }

    fn body_class_this_target(state: &ExtractionState, invocation: TsNode<'_>) -> Option<String> {
        let scope = state.body_class_methods.as_ref()?;
        if state.parent_node_id() != Some(scope.owner_id.as_str())
            || invocation.child_by_field_name("object")?.kind() != "this"
        {
            return None;
        }
        Self::body_class_target(state, invocation, scope)
    }

    fn body_class_target(
        state: &ExtractionState,
        invocation: TsNode<'_>,
        scope: &BodyClassMethods,
    ) -> Option<String> {
        let name = state.node_text(invocation.child_by_field_name("name")?);
        let candidates = scope.by_name.get(&name)?;
        let arguments = invocation.child_by_field_name("arguments")?;
        let mut cursor = arguments.walk();
        let arity = arguments
            .named_children(&mut cursor)
            .filter(|argument| !argument.is_extra())
            .count();
        let mut applicable = candidates.iter().filter(|candidate| {
            candidate.parameter_count == arity
                || (candidate.variadic && candidate.parameter_count < arity)
        });
        let target = applicable.next()?;
        // Arity alone cannot rule out a better inherited overload.
        if (scope.has_explicit_base || matches!(name.as_str(), "equals" | "wait"))
            && (arity != 0 || target.variadic)
        {
            return None;
        }
        if applicable.next().is_some()
            || candidates
                .iter()
                .filter(|other| other.id == target.id)
                .count()
                != 1
        {
            return None;
        }
        Some(target.id.clone())
    }

    fn extract_method_call(
        state: &mut ExtractionState,
        invocation: TsNode<'_>,
        caller: &str,
        var_types: &HashMap<String, String>,
        typed_refs: &mut Vec<UnresolvedRef>,
    ) {
        let mut name = Self::extract_method_invocation_name(state, invocation);
        let object = invocation.child_by_field_name("object");
        let local = object.and_then(|object| Self::local_receiver_class(state, object));
        let target = if let Some((declaration, exact)) = local {
            // The extractor owns this binding even when it cannot select an overload.
            name.insert_str(0, JAVA_LOCAL_CALL_REF_PREFIX);
            exact
                .then(|| Self::local_receiver_target(state, declaration, invocation))
                .flatten()
        } else {
            Self::body_class_this_target(state, invocation)
        };
        if let Some(target) = target {
            state.edges.push(Edge {
                source: caller.to_string(),
                target,
                kind: EdgeKind::Calls,
                line: Some(invocation.start_position().row as u32),
                resolved_by: None,
            });
        }

        let reference = UnresolvedRef {
            from_node_id: caller.to_string(),
            reference_name: name,
            reference_kind: EdgeKind::Calls,
            line: invocation.start_position().row as u32,
            column: invocation.start_position().column as u32,
            file_path: state.file_path.clone(),
        };
        let receiver_type = object
            .filter(|node| local.is_none() && matches!(node.kind(), "this" | "identifier"))
            .and_then(|node| var_types.get(&state.node_text(node)));
        if let (Some(ty), Some(method)) = (receiver_type, invocation.child_by_field_name("name")) {
            typed_refs.push(UnresolvedRef {
                reference_name: format!("{ty}::{}", state.node_text(method)),
                ..reference.clone()
            });
        }
        state.unresolved_refs.push(reference);
    }

    fn extract_call_sites(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        fn_node_id: &str,
        var_types: &HashMap<String, String>,
        typed_refs: &mut Vec<UnresolvedRef>,
    ) {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "method_invocation" => {
                        Self::extract_method_call(state, child, fn_node_id, var_types, typed_refs);
                        // Recurse for nested calls inside arguments, etc.
                        Self::extract_call_sites(state, child, fn_node_id, var_types, typed_refs);
                    }
                    "object_creation_expression" => {
                        let type_name = Self::extract_object_creation_type(state, child);
                        state.unresolved_refs.push(UnresolvedRef {
                            from_node_id: fn_node_id.to_string(),
                            reference_name: format!("new {type_name}"),
                            reference_kind: EdgeKind::Calls,
                            line: child.start_position().row as u32,
                            column: child.start_position().column as u32,
                            file_path: state.file_path.clone(),
                        });
                        // Recurse for nested calls.
                        Self::extract_call_sites(state, child, fn_node_id, var_types, typed_refs);
                    }
                    // Skip nested method/constructor declarations.
                    "method_declaration" | "constructor_declaration" | "class_declaration" => {}
                    _ => {
                        Self::extract_call_sites(state, child, fn_node_id, var_types, typed_refs);
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Extract the method name from a `method_invocation` node.
    fn extract_method_invocation_name(state: &ExtractionState, node: TsNode<'_>) -> String {
        // method_invocation can be like:
        //   identifier "helper" + argument_list
        //   field_access "System.out" + "." + identifier "println" + argument_list
        // The tree-sitter "name" field gives the method name.
        if let Some(name_node) = node.child_by_field_name("name") {
            let name = state.node_text(name_node);
            // Optionally prefix with the object.
            if let Some(obj_node) = node.child_by_field_name("object") {
                let obj = state.node_text(obj_node);
                return format!("{obj}.{name}");
            }
            return name;
        }
        // Fallback: full text of invocation.
        let text = state.node_text(node);
        text.split('(').next().unwrap_or(&text).trim().to_string()
    }

    /// Extract the type name from an `object_creation_expression`.
    fn extract_object_creation_type(state: &ExtractionState, node: TsNode<'_>) -> String {
        // object_creation_expression: "new" type argument_list
        // The "type" field gives the type name.
        if let Some(type_node) = node.child_by_field_name("type") {
            return state.node_text(type_node);
        }
        // Fallback: try to extract the type from children.
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.is_named()
                    && (child.kind() == "type_identifier"
                        || child.kind() == "generic_type"
                        || child.kind() == "scoped_type_identifier")
                {
                    return state.node_text(child);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        "<unknown>".to_string()
    }

    /// Build the final `ExtractionResult` from the accumulated state.
    fn build_result(state: ExtractionState, start: Instant) -> ExtractionResult {
        ExtractionResult {
            nodes: state.nodes,
            edges: state.edges,
            unresolved_refs: state.unresolved_refs,
            errors: state.errors,
            duration_ms: start.elapsed().as_millis() as u64,
        }
    }
}

impl crate::extraction::LanguageExtractor for JavaExtractor {
    fn extensions(&self) -> &[&str] {
        &["java"]
    }

    fn language_name(&self) -> &'static str {
        "Java"
    }

    fn extract(&self, file_path: &str, source: &str) -> ExtractionResult {
        JavaExtractor::extract_java(file_path, source)
    }
}
