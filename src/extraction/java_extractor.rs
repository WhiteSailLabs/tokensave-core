/// Tree-sitter based Java source code extractor.
///
/// Parses Java source files and emits nodes and edges for the code graph.
use std::collections::{HashMap, HashSet};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use tree_sitter::{Node as TsNode, Parser, Tree};

use super::java_calls::{
    encode_method_reference, type_name, with_dimensions, Invocation, Receiver, MAX_CHAIN_DEPTH,
};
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
    /// Skip lambdas and method references, which the member's own node records.
    eager_calls_only: bool,
    local_receiver_methods: HashMap<usize, BodyClassMethods>,
    initializer_ids: HashSet<String>,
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
            eager_calls_only: false,
            local_receiver_methods: HashMap::new(),
            initializer_ids: HashSet::new(),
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
            "static_initializer" => Self::visit_initializer(state, node, "<static_init>"),
            // A constant of a local interface has no node, so its anonymous
            // classes belong to the interface.
            "constant_declaration" if state.body_class_scope.is_some() => {
                if let Some((name, id)) = state.node_stack.pop() {
                    Self::visit_body_classes(state, node, &name, &id);
                    state.node_stack.push((name, id));
                }
            }
            // Keep plain instance blocks out of the graph. A nested class
            // needs an owner even when the block has no deferred calls.
            "block"
                if node.parent().is_some_and(Self::is_type_body)
                    && Self::needs_initializer_owner(node, !Self::is_anonymous_member(node)) =>
            {
                Self::visit_initializer(state, node, "<init>");
            }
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

        let anonymous = state
            .body_class_scope
            .as_deref()
            .is_some_and(|scope| scope.starts_with("<anonymous>@"))
            .then(|| id.clone());
        state.node_stack.push((name, id));
        state.class_depth += 1;
        if let Some(body) = body {
            // `extract_call_sites` skips an anonymous class body, and the
            // member visitors record no calls for field initializers or
            // initializer blocks: the anonymous class owns those calls.
            if let Some(id) = anonymous {
                let mut cursor = body.walk();
                for member in body.named_children(&mut cursor) {
                    if matches!(member.kind(), "field_declaration" | "block") {
                        Self::extract_call_sites(state, member, &id, Some(EdgeKind::Calls));
                    }
                }
            }
            Self::visit_children(state, body);
        }
        state.class_depth -= 1;
        state.node_stack.pop();
        state.body_class_methods = outer_methods;
    }

    /// Visits local and anonymous classes in a member body or initializer,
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
                "enum_declaration" | "interface_declaration" => {
                    Self::with_owner(state, owner_name, owner_id, |state| {
                        Self::with_body_class_identity(state, child, "<local>", |state| {
                            Self::visit_node(state, child);
                        });
                    });
                }
                // Records have no node of their own. The generic walk indexes
                // their members, and an instance block that also declares a
                // class must not lose them.
                "record_declaration" if owner_name.starts_with("<init>") => {
                    Self::visit_children(state, child);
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

    /// Runs `visit` with the declaring member as the enclosing scope of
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
        let arguments = node.child_by_field_name("arguments");
        if let Some(arguments) = arguments {
            Self::visit_body_classes(state, arguments, &name, &id);
        }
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

    /// Keep overloads distinct when several declarations start on one line.
    fn callable_id(
        state: &ExtractionState,
        node: TsNode<'_>,
        kind: &NodeKind,
        name: &str,
    ) -> String {
        let position = node.start_position();
        let repeated = std::iter::successors(node.prev_named_sibling(), TsNode::prev_named_sibling)
            .take_while(|sibling| sibling.start_position().row == position.row)
            .any(|sibling| {
                sibling.kind() == node.kind()
                    && Self::extract_name(state, sibling).as_deref() == Some(name)
            });
        if repeated {
            state.node_id(
                kind,
                &format!("{name}@{}", position.column),
                position.row as u32,
            )
        } else {
            state.node_id(kind, name, position.row as u32)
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

        let id = Self::callable_id(state, node, &kind, &name);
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
            Self::extract_call_sites(state, node, &id, Some(EdgeKind::Calls));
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
        let id = Self::callable_id(state, node, &NodeKind::Constructor, &name);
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
        Self::extract_call_sites(state, node, &id, Some(EdgeKind::Calls));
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
                        name: field_name.clone(),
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
                            target: id.clone(),
                            kind: EdgeKind::Contains,
                            line: Some(start_line),
                            resolved_by: None,
                        });
                    }
                    if !Self::is_anonymous_member(node) {
                        Self::extract_call_sites(state, child, &id, None);
                    }
                    Self::visit_body_classes(state, child, &field_name, &id);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
    }

    /// Keep the first initializer's line-based name and distinguish later blocks by column.
    fn visit_initializer(state: &mut ExtractionState, node: TsNode<'_>, marker: &str) {
        let start_line = node.start_position().row as u32;
        let end_line = node.end_position().row as u32;
        let start_column = node.start_position().column as u32;
        let end_column = node.end_position().column as u32;
        let mut name = format!("{marker}:{start_line}");
        let mut id = state.node_id(&NodeKind::InitBlock, &name, start_line);
        if !state.initializer_ids.insert(id.clone()) {
            name = format!("{name}@{start_column}");
            id = state.node_id(&NodeKind::InitBlock, &name, start_line);
        }
        let qualified_name = format!("{}::{}", state.qualified_prefix(), name);

        let graph_node = Node {
            id: id.clone(),
            kind: NodeKind::InitBlock,
            name: name.clone(),
            qualified_name,
            file_path: state.file_path.clone(),
            start_line,
            attrs_start_line: start_line,
            end_line,
            start_column,
            end_column,
            signature: Some(if node.kind() == "static_initializer" {
                "static { ... }".to_string()
            } else {
                "{ ... }".to_string()
            }),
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
        // The anonymous class already owns direct calls in its instance
        // blocks. Only discover nested declarations in that case.
        if !Self::is_anonymous_member(node) || node.kind() == "static_initializer" {
            Self::extract_call_sites(state, node, &id, None);
        }
        Self::visit_body_classes(state, node, &name, &id);
    }

    fn is_anonymous_member(node: TsNode<'_>) -> bool {
        node.parent()
            .and_then(|body| body.parent())
            .is_some_and(|owner| owner.kind() == "object_creation_expression")
    }

    fn needs_initializer_owner(node: TsNode<'_>, include_deferred: bool) -> bool {
        match node.kind() {
            "class_declaration" => return true,
            "class_body" => {
                return node
                    .parent()
                    .is_some_and(|parent| parent.kind() == "object_creation_expression")
            }
            "lambda_expression" | "method_reference" if include_deferred => return true,
            _ => {}
        }
        let mut cursor = node.walk();
        let found = node
            .named_children(&mut cursor)
            .any(|child| Self::needs_initializer_owner(child, include_deferred));
        found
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
        if let Some(body) = node.child_by_field_name("body") {
            text[..body.start_byte() - node.start_byte()]
                .trim()
                .to_string()
        } else if node.kind() == "method_declaration" {
            text.trim_end_matches(';').trim().to_string()
        } else if let Some(brace_pos) = text.find('{') {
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
            return Some(if binding.child_by_field_name("dimensions").is_some() {
                binding
            } else {
                ty
            });
        }
        let value = binding.child_by_field_name("value")?;
        (value.kind() == "object_creation_expression")
            .then(|| value.child_by_field_name("type"))
            .flatten()
    }

    /// The declared type of a parameter or for-each variable, or the
    /// declaration itself when dimensions follow its name (`String args[]`),
    /// so [`Self::expression_type`] can add them.
    fn declared_type_with_dimensions(declaration: TsNode<'_>) -> Option<TsNode<'_>> {
        if declaration.child_by_field_name("dimensions").is_some() {
            return Some(declaration);
        }
        declaration
            .child_by_field_name("type")
            .or(Some(declaration))
    }

    /// The node holding a type's member declarations.
    fn is_type_body(node: TsNode<'_>) -> bool {
        matches!(
            node.kind(),
            "class_body" | "interface_body" | "enum_body_declarations" | "annotation_type_body"
        )
    }

    /// The declaration and declarator of field `name` declared directly in
    /// type body `body`.
    fn own_field<'tree>(
        state: &ExtractionState,
        body: TsNode<'tree>,
        name: &str,
    ) -> Option<(TsNode<'tree>, TsNode<'tree>)> {
        let mut cursor = body.walk();
        let found = body
            .named_children(&mut cursor)
            .filter(|node| matches!(node.kind(), "field_declaration" | "constant_declaration"))
            .find_map(|field| {
                Self::variable_declarator(state, field, name).map(|binding| (field, binding))
            });
        found
    }

    /// Whether the type owning `body` can inherit fields from an indexed
    /// type: it names a superclass or superinterface, or is anonymous.
    fn may_inherit_fields(body: TsNode<'_>) -> bool {
        let declaration = if body.kind() == "enum_body_declarations" {
            body.parent().and_then(|enum_body| enum_body.parent())
        } else {
            body.parent()
        };
        declaration.is_some_and(|declaration| match declaration.kind() {
            "object_creation_expression" | "enum_constant" => true,
            _ => {
                Self::has_child_of_kind(declaration, "superclass")
                    || Self::has_child_of_kind(declaration, "super_interfaces")
                    || Self::has_child_of_kind(declaration, "extends_interfaces")
            }
        })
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
        let mut crossed_inheriting_type = false;
        for node in std::iter::successors(Some(object), TsNode::parent) {
            let Some(parent) = node.parent() else { break };
            if Self::is_local_block(parent) {
                for sibling in
                    std::iter::successors(node.prev_named_sibling(), TsNode::prev_named_sibling)
                        .filter(|sibling| sibling.kind() == "local_variable_declaration")
                {
                    if let Some(binding) = Self::variable_declarator(state, sibling, name) {
                        return Self::declared_or_inferred_type(state, sibling, binding)
                            .or(Some(binding));
                    }
                }
            }
            match parent.kind() {
                "method_declaration" | "constructor_declaration" | "lambda_expression" => {
                    let Some(parameters) = parent.child_by_field_name("parameters") else {
                        continue;
                    };
                    if parameters.kind() == "identifier" && state.node_text(parameters) == name {
                        return Some(parameters);
                    }
                    let mut cursor = parameters.walk();
                    for parameter in parameters.named_children(&mut cursor) {
                        if has_name(parameter) {
                            return Self::declared_type_with_dimensions(parameter);
                        }
                        if (parameter.kind() == "identifier" && state.node_text(parameter) == name)
                            || (parameter.kind() == "spread_parameter"
                                && Self::variable_declarator(state, parameter, name).is_some())
                        {
                            return Some(parameter);
                        }
                    }
                }
                _ if Self::is_type_body(parent) => {
                    if let Some((field, binding)) = Self::own_field(state, parent, name) {
                        // A field an inner type inherits hides this one; the
                        // resolver looks it up through each hierarchy in turn.
                        if crossed_inheriting_type {
                            return None;
                        }
                        return Self::declared_or_inferred_type(state, field, binding);
                    }
                    crossed_inheriting_type |= Self::may_inherit_fields(parent);
                }
                "for_statement" => {
                    if let Some(init) = parent
                        .child_by_field_name("init")
                        .filter(|init| *init != node && init.kind() == "local_variable_declaration")
                    {
                        if let Some(binding) = Self::variable_declarator(state, init, name) {
                            return Self::declared_or_inferred_type(state, init, binding)
                                .or(Some(binding));
                        }
                    }
                }
                "enhanced_for_statement"
                    if parent.child_by_field_name("body") == Some(node) && has_name(parent) =>
                {
                    return Self::declared_type_with_dimensions(parent);
                }
                "catch_clause" => {
                    let mut cursor = parent.walk();
                    let parameter = parent
                        .named_children(&mut cursor)
                        .find(|child| child.kind() == "catch_formal_parameter" && has_name(*child));
                    if let Some(parameter) = parameter {
                        // A multi-catch `A | B` has no single static type.
                        let single = parameter
                            .named_children(&mut parameter.walk())
                            .find(|child| child.kind() == "catch_type")
                            .filter(|ty| ty.named_child_count() == 1)
                            .and_then(|ty| ty.named_child(0));
                        return single.or(Some(parent));
                    }
                }
                "resource_specification" => {
                    let earlier = std::iter::successors(
                        node.prev_named_sibling(),
                        TsNode::prev_named_sibling,
                    )
                    .find(|resource| resource.kind() == "resource" && has_name(*resource));
                    if let Some(resource) = earlier {
                        return Self::declared_or_inferred_type(state, resource, resource)
                            .or(Some(resource));
                    }
                }
                "try_with_resources_statement"
                    if parent.child_by_field_name("body") == Some(node) =>
                {
                    if let Some(resources) = parent.child_by_field_name("resources") {
                        let mut cursor = resources.walk();
                        let resource = resources.named_children(&mut cursor).find(|r| has_name(*r));
                        if let Some(resource) = resource {
                            return Self::declared_or_inferred_type(state, resource, resource)
                                .or(Some(resource));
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
        if !matches!(name_node.kind(), "type_identifier" | "identifier") {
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
        // An identifier returned for an untyped binding is not a declared type.
        if !matches!(ty.kind(), "type_identifier" | "generic_type") {
            return None;
        }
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
            let id = Self::callable_id(state, method, &kind, &name);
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
        kind: EdgeKind,
    ) {
        let mut name = Self::extract_method_invocation_name(state, invocation);
        let object = invocation.child_by_field_name("object");
        let local = object.and_then(|object| Self::local_receiver_class(state, object));
        let mut encode = true;
        let target = if let Some((declaration, exact)) = local {
            let target = exact
                .then(|| Self::local_receiver_target(state, declaration, invocation))
                .flatten();
            let declares_method = state
                .local_receiver_methods
                .get(&declaration.id())
                .is_some_and(|scope| {
                    invocation
                        .child_by_field_name("name")
                        .is_some_and(|method| scope.by_name.contains_key(&state.node_text(method)))
                });
            // Preserve extraction's direct bindings and overload uncertainty
            // for declared methods. The hierarchy resolver handles inherited ones.
            if !exact || declares_method {
                name.insert_str(0, JAVA_LOCAL_CALL_REF_PREFIX);
                encode = false;
            }
            target
        } else {
            let target = Self::body_class_this_target(state, invocation);
            // A direct edge needs no evidence; overloads are left to the resolver.
            encode = target.is_none()
                || state.body_class_scope.is_none()
                || object.is_none_or(|o| o.kind() != "this");
            // `this` there is the constant, but the resolver would search the enum.
            if target.is_none()
                && state.body_class_scope.is_some()
                && object.is_some_and(|o| o.kind() == "this")
                && Self::is_in_enum_constant_body(invocation)
            {
                encode = false;
            }
            target
        };
        if let Some(target) = target {
            state.edges.push(Edge {
                source: caller.to_string(),
                target,
                kind,
                line: Some(invocation.start_position().row as u32),
                resolved_by: None,
            });
        }

        if encode {
            name = Self::invocation_evidence(state, invocation, 0).encode(&name);
        }
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id: caller.to_string(),
            reference_name: name,
            reference_kind: kind,
            line: invocation.start_position().row as u32,
            column: invocation.start_position().column as u32,
            file_path: state.file_path.clone(),
        });
    }

    fn invocation_evidence(state: &ExtractionState, node: TsNode<'_>, depth: usize) -> Invocation {
        let object = node.child_by_field_name("object");
        let receiver = if Self::has_child_of_kind(node, "super") {
            Receiver::Super(
                object
                    .filter(|o| o.kind() != "super")
                    .map(|o| state.node_text(o)),
            )
        } else {
            object.map_or(Receiver::Enclosing, |o| {
                Self::call_receiver(state, o, depth)
            })
        };
        let arguments = node
            .child_by_field_name("arguments")
            .map_or_else(Vec::new, |args| {
                let mut cursor = args.walk();
                args.named_children(&mut cursor)
                    .filter(|arg| !arg.is_extra())
                    .map(|arg| Self::expression_type(state, arg))
                    .collect()
            });
        Invocation {
            receiver,
            arguments,
        }
    }

    fn local_receiver_evidence(
        state: &ExtractionState,
        declaration: TsNode<'_>,
        static_only: bool,
    ) -> Receiver {
        let Some(name) = Self::extract_name(state, declaration) else {
            return Receiver::Unknown;
        };
        let position = declaration.start_position();
        Receiver::Local {
            name,
            line: position.row as u32,
            column: position.column as u32,
            static_only,
        }
    }

    fn local_creation_receiver(state: &ExtractionState, creation: TsNode<'_>) -> Option<Receiver> {
        if !state.has_local_classes || Self::has_child_of_kind(creation, "class_body") {
            return None;
        }
        let mut cursor = creation.walk();
        let first = creation
            .children(&mut cursor)
            .find(|child| !child.is_extra())?;
        // A qualified creation such as instance.new Member() is a member
        // lookup on that instance, even if a local class shares its name.
        if first.kind() != "new" {
            return None;
        }
        let declaration = Self::visible_local_class(state, creation.child_by_field_name("type")?)?;
        Some(Self::local_receiver_evidence(state, declaration, false))
    }

    fn call_receiver(state: &ExtractionState, object: TsNode<'_>, depth: usize) -> Receiver {
        if depth >= MAX_CHAIN_DEPTH {
            return Receiver::Unknown;
        }
        match object.kind() {
            "this" => Receiver::Enclosing,
            "super" => Receiver::Super(None),
            "method_invocation" => {
                object
                    .child_by_field_name("name")
                    .map_or(Receiver::Unknown, |name| {
                        Receiver::Result(
                            Box::new(Self::invocation_evidence(state, object, depth + 1)),
                            state.node_text(name),
                        )
                    })
            }
            "parenthesized_expression" => {
                object.named_child(0).map_or(Receiver::Unknown, |inner| {
                    Self::call_receiver(state, inner, depth + 1)
                })
            }
            "field_access"
                if object
                    .child_by_field_name("field")
                    .is_some_and(|field| field.kind() == "this") =>
            {
                // `Outer.this`: the qualifier names an enclosing type.
                object
                    .child_by_field_name("object")
                    .filter(|qualifier| Self::is_type_shaped(state, *qualifier))
                    .map_or(Receiver::Unknown, |qualifier| {
                        Receiver::Outer(state.node_text(qualifier))
                    })
            }
            "object_creation_expression" => Self::local_creation_receiver(state, object)
                .or_else(|| Self::expression_type(state, object).map(Receiver::Value))
                .unwrap_or(Receiver::Unknown),
            "identifier" | "field_access" => {
                if let Some((declaration, exact)) = Self::local_receiver_class(state, object) {
                    return if exact {
                        Self::local_receiver_evidence(state, declaration, false)
                    } else {
                        Receiver::Unknown
                    };
                }
                if let Some(ty) = Self::expression_type(state, object) {
                    return Receiver::Value(ty);
                }
                let text = state.node_text(object);
                // `this.x` with no field `x` in the enclosing body: inherited.
                if let Some(field) = object
                    .child_by_field_name("object")
                    .filter(|object| object.kind() == "this")
                    .and_then(|_| object.child_by_field_name("field"))
                {
                    return Receiver::Field(state.node_text(field));
                }
                let mut root = object;
                while root.kind() == "field_access" {
                    let Some(next) = root.child_by_field_name("object") else {
                        return Receiver::Unknown;
                    };
                    root = next;
                }
                if root.kind() != "identifier" {
                    return Receiver::Unknown;
                }
                match Self::receiver_declared_type(state, root, &state.node_text(root)) {
                    // A `var` whose initializer is not a constructor has the
                    // static type of that initializer.
                    Some(binding) if root == object => binding
                        .child_by_field_name("value")
                        .filter(|_| matches!(binding.kind(), "variable_declarator" | "resource"))
                        .map_or(Receiver::Unknown, |value| {
                            Self::call_receiver(state, value, depth + 1)
                        }),
                    None if state.has_local_classes && root == object => {
                        if Self::binds_pattern_variable(state, object, &text) {
                            return Receiver::Unknown;
                        }
                        if let Some(declaration) = Self::visible_local_class(state, object) {
                            return Self::local_receiver_evidence(state, declaration, true);
                        }
                        if Self::is_type_shaped(state, object) {
                            Receiver::Type(text)
                        } else {
                            Receiver::Field(text)
                        }
                    }
                    // Only a type-shaped name with no lexical variable binding
                    // is eligible for static lookup. The resolver still checks
                    // visibility.
                    None if Self::is_type_shaped(state, object) => Receiver::Type(text),
                    // A simple name with no lexical binding is a field that an
                    // enclosing type declares or inherits.
                    None if root == object
                        && !Self::binds_pattern_variable(state, object, &text) =>
                    {
                        Receiver::Field(text)
                    }
                    _ => Receiver::Unknown,
                }
            }
            _ => Self::expression_type(state, object).map_or(Receiver::Unknown, Receiver::Value),
        }
    }

    /// Whether a pattern (`o instanceof Foo name`, `case Foo(var name)`) in
    /// the member around `node` declares `name`. Pattern scope is flow
    /// sensitive, so any such declaration rules out a field.
    fn binds_pattern_variable(state: &ExtractionState, node: TsNode<'_>, name: &str) -> bool {
        fn declares(state: &ExtractionState, node: TsNode<'_>, name: &str) -> bool {
            let bound = match node.kind() {
                "instanceof_expression" => node.child_by_field_name("name"),
                "type_pattern" | "record_pattern_component" => {
                    let mut cursor = node.walk();
                    let last = node.named_children(&mut cursor).last();
                    last.filter(|last| last.kind() == "identifier")
                }
                _ => None,
            };
            if bound.is_some_and(|bound| state.node_text(bound) == name) {
                return true;
            }
            let mut cursor = node.walk();
            let found = node
                .named_children(&mut cursor)
                .any(|child| declares(state, child, name));
            found
        }
        std::iter::successors(Some(node), TsNode::parent)
            .find(|ancestor| {
                matches!(
                    ancestor.kind(),
                    "method_declaration"
                        | "constructor_declaration"
                        | "static_initializer"
                        | "class_body"
                )
            })
            .is_some_and(|member| declares(state, member, name))
    }

    /// A dotted name whose last segment starts upper-case, like a type.
    fn is_type_shaped(state: &ExtractionState, node: TsNode<'_>) -> bool {
        if !matches!(node.kind(), "identifier" | "field_access") {
            return false;
        }
        let text = state.node_text(node);
        text.rsplit('.')
            .next()
            .is_some_and(|part| part.starts_with(char::is_uppercase))
            && text.split('.').all(|part| {
                part.chars()
                    .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
            })
    }

    fn expression_type(state: &ExtractionState, node: TsNode<'_>) -> Option<String> {
        let ty = match node.kind() {
            "identifier" => {
                let binding = Self::receiver_declared_type(state, node, &state.node_text(node))?;
                if binding.child_by_field_name("dimensions").is_some() {
                    // A declarator's type is on its declaration; a parameter's
                    // and a for-each variable's on themselves.
                    let ty = if binding.kind() == "variable_declarator" {
                        binding.parent()?.child_by_field_name("type")?
                    } else {
                        binding.child_by_field_name("type")?
                    };
                    return Some(with_dimensions(type_name(ty, &state.source)?, binding));
                }
                binding
            }
            "object_creation_expression" if !Self::has_child_of_kind(node, "class_body") => {
                node.child_by_field_name("type")?
            }
            "cast_expression" => node.child_by_field_name("type")?,
            "field_access" if node.child_by_field_name("object")?.kind() == "this" => {
                let name = state.node_text(node.child_by_field_name("field")?);
                let body = std::iter::successors(node.parent(), TsNode::parent)
                    .find(|parent| Self::is_type_body(*parent))?;
                let (field, binding) = Self::own_field(state, body, &name)?;
                let ty = type_name(field.child_by_field_name("type")?, &state.source)?;
                return Some(with_dimensions(ty, binding));
            }
            "parenthesized_expression" => {
                return Self::expression_type(state, node.named_child(0)?)
            }
            "binary_expression" => {
                let op = node.child_by_field_name("operator")?;
                let left = Self::expression_type(state, node.child_by_field_name("left")?)?;
                let right = Self::expression_type(state, node.child_by_field_name("right")?)?;
                return (left == right
                    && matches!(left.as_str(), "int" | "long" | "float" | "double")
                    && matches!(op.kind(), "+" | "-" | "*" | "/" | "%"))
                .then_some(left);
            }
            "string_literal" => return Some("java.lang.String".into()),
            "character_literal" => return Some("char".into()),
            "true" | "false" => return Some("boolean".into()),
            "decimal_integer_literal"
            | "hex_integer_literal"
            | "octal_integer_literal"
            | "binary_integer_literal" => {
                return Some(
                    if state.node_text(node).ends_with(['l', 'L']) {
                        "long"
                    } else {
                        "int"
                    }
                    .into(),
                );
            }
            _ => return None,
        };
        if ty.parent().is_some_and(|parent| {
            parent.kind() == "object_creation_expression"
                && Self::has_child_of_kind(parent, "class_body")
        }) {
            return None;
        }
        type_name(ty, &state.source)
    }

    /// Walk calls but keep class methods under their own graph nodes.
    /// Initializers outside an anonymous body only start emitting calls once
    /// the walk reaches a deferred body.
    fn extract_call_sites(
        state: &mut ExtractionState,
        node: TsNode<'_>,
        caller: &str,
        kind: Option<EdgeKind>,
    ) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "method_declaration"
                | "constructor_declaration"
                | "class_declaration"
                | "class_body" => continue,
                "enum_declaration" | "interface_declaration" => {
                    Self::extract_unowned_calls(state, child, caller, kind);
                    continue;
                }
                "lambda_expression" | "method_reference" if state.eager_calls_only => continue,
                "lambda_expression" => {
                    Self::extract_call_sites(state, child, caller, Some(EdgeKind::DeferredCalls));
                    continue;
                }
                "method_reference" => Self::extract_method_reference(state, child, caller),
                "method_invocation" => {
                    if let Some(kind) = kind {
                        Self::extract_method_call(state, child, caller, kind);
                    }
                }
                "object_creation_expression" => {
                    if let Some(reference_kind) = kind {
                        let type_name = Self::extract_object_creation_type(state, child);
                        state.unresolved_refs.push(UnresolvedRef {
                            from_node_id: caller.to_string(),
                            reference_name: format!("new {type_name}"),
                            reference_kind,
                            line: child.start_position().row as u32,
                            column: child.start_position().column as u32,
                            file_path: state.file_path.clone(),
                        });
                    }
                }
                _ => {}
            }
            Self::extract_call_sites(state, child, caller, kind);
        }
    }

    /// Extracts the calls in a local enum or interface that its own visit does
    /// not: enum constant arguments and interface constants have no caller
    /// node, and field and initializer nodes record only deferred calls, so
    /// the enclosing member keeps the others.
    fn extract_unowned_calls(
        state: &mut ExtractionState,
        declaration: TsNode<'_>,
        caller: &str,
        kind: Option<EdgeKind>,
    ) {
        if let Some(body) = declaration.child_by_field_name("body") {
            Self::extract_unowned_member_calls(state, body, caller, kind);
        }
    }

    fn extract_unowned_member_calls(
        state: &mut ExtractionState,
        body: TsNode<'_>,
        caller: &str,
        kind: Option<EdgeKind>,
    ) {
        let mut cursor = body.walk();
        for member in body.named_children(&mut cursor) {
            match member.kind() {
                "enum_body_declarations" => {
                    Self::extract_unowned_member_calls(state, member, caller, kind);
                }
                "enum_constant" => {
                    if let Some(arguments) = member.child_by_field_name("arguments") {
                        Self::extract_call_sites(state, arguments, caller, kind);
                    }
                }
                "constant_declaration" => Self::extract_call_sites(state, member, caller, kind),
                "field_declaration" | "static_initializer" | "block" => {
                    let outer = std::mem::replace(&mut state.eager_calls_only, true);
                    Self::extract_call_sites(state, member, caller, kind);
                    state.eager_calls_only = outer;
                }
                _ => {}
            }
        }
    }

    /// Whether `node` lies directly in the body of an enum constant, which has
    /// no type node of its own.
    fn is_in_enum_constant_body(node: TsNode<'_>) -> bool {
        let mut current = node.parent();
        while let Some(ancestor) = current {
            if Self::is_type_body(ancestor) {
                return ancestor
                    .parent()
                    .is_some_and(|owner| owner.kind() == "enum_constant");
            }
            current = ancestor.parent();
        }
        false
    }

    fn extract_method_reference(state: &mut ExtractionState, node: TsNode<'_>, caller: &str) {
        let mut cursor = node.walk();
        let mut children = node.children(&mut cursor).filter(|child| !child.is_extra());
        let (Some(object), Some(member)) = (children.next(), children.last()) else {
            return;
        };
        let constructor = member.kind() == "new";
        let receiver = if constructor || type_name(object, &state.source).is_some() {
            let name = type_name(object, &state.source).or_else(|| {
                matches!(object.kind(), "identifier" | "field_access")
                    .then(|| state.node_text(object))
            });
            let local = state
                .has_local_classes
                .then(|| Self::visible_local_class(state, object))
                .flatten();
            match (local, name) {
                (Some(local), _) => Self::local_receiver_evidence(state, local, true),
                (None, Some(name)) => Receiver::Type(name),
                (None, None) => Receiver::Unknown,
            }
        } else {
            Self::call_receiver(state, object, 0)
        };
        let spelling = format!("{}::{}", state.node_text(object), state.node_text(member));
        state.unresolved_refs.push(UnresolvedRef {
            from_node_id: caller.to_string(),
            reference_name: encode_method_reference(&receiver, &spelling),
            reference_kind: EdgeKind::Uses,
            line: node.start_position().row as u32,
            column: node.start_position().column as u32,
            file_path: state.file_path.clone(),
        });
    }

    /// Extract the method name from a `method_invocation` node.
    fn extract_method_invocation_name(state: &ExtractionState, node: TsNode<'_>) -> String {
        // method_invocation can be like:
        //   identifier "helper" + argument_list
        //   field_access "System.out" + "." + identifier "println" + argument_list
        // The tree-sitter "name" field gives the method name.
        if let Some(name_node) = node.child_by_field_name("name") {
            let name = state.node_text(name_node);
            if let Some(obj_node) = node.child_by_field_name("object") {
                let obj = state.node_text(obj_node);
                if obj_node.kind() != "super" && Self::has_child_of_kind(node, "super") {
                    return format!("{obj}.super.{name}");
                }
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
