//! Resolve Java calls using their receiver, hierarchy and argument evidence.

use std::cell::RefCell;
use std::sync::OnceLock;

use tree_sitter::{Node as SyntaxNode, Parser};

use super::{
    lang_from_path, qualified_name_without_file_prefix, simple_ref_name, HashMap, HashSet,
};
use super::{
    Node, NodeKind, ReferenceResolver, ResolvedBy, ResolvedRef, UnresolvedRef, Visibility,
};
use crate::extraction::java_calls::{spelling, type_name, Invocation, Receiver};

#[derive(Default)]
pub(super) struct JavaIndex<'a> {
    packages: HashMap<&'a str, &'a str>,
    imports: HashMap<&'a str, Vec<&'a Node>>,
    types: HashMap<&'a str, OnceLock<Hierarchy>>,
    methods: HashMap<&'a str, OnceLock<Option<Method>>>,
    fields: HashMap<&'a str, OnceLock<Option<Field>>>,
}

#[derive(Default)]
struct Hierarchy {
    superclass: Option<String>,
    interfaces: Vec<String>,
}

struct Method {
    parameters: Vec<String>,
    variadic: bool,
    is_static: bool,
    is_private: bool,
    returns: Option<String>,
}

struct Field {
    ty: String,
    is_private: bool,
}

thread_local! {
    // `None` if the grammar cannot be loaded: declarations then parse to
    // nothing and Java calls stay unresolved.
    static PARSER: RefCell<Option<Parser>> = RefCell::new({
        let mut parser = Parser::new();
        parser
            .set_language(&crate::extraction::ts_provider::language("java"))
            .ok()
            .map(|()| parser)
    });
}

fn parse_declaration<T>(
    source: &str,
    inspect: impl FnOnce(SyntaxNode<'_>) -> Option<T>,
) -> Option<T> {
    let tree = PARSER.with_borrow_mut(|parser| parser.as_mut()?.parse(source, None))?;
    inspect(tree.root_node().named_child(0)?)
}

fn has_modifier(declaration: SyntaxNode<'_>, name: &str) -> bool {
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

impl Method {
    fn parse(node: &Node) -> Option<Self> {
        let source = format!("class Holder {{ {}; }}", node.signature.as_deref()?);
        parse_declaration(&source, |class| {
            let body = class.child_by_field_name("body")?;
            let mut cursor = body.walk();
            let method = body
                .named_children(&mut cursor)
                .find(|child| child.kind() == "method_declaration")?;
            let mut result = Self {
                parameters: Vec::new(),
                variadic: false,
                is_static: has_modifier(method, "static"),
                is_private: has_modifier(method, "private"),
                returns: type_name(method.child_by_field_name("type")?, source.as_bytes()),
            };
            let parameters = method.child_by_field_name("parameters")?;
            let mut cursor = parameters.walk();
            for parameter in parameters.named_children(&mut cursor) {
                let ty = match parameter.kind() {
                    "formal_parameter" => parameter.child_by_field_name("type")?,
                    "spread_parameter" => {
                        result.variadic = true;
                        // `final` and annotations precede the element type.
                        let mut cursor = parameter.walk();
                        let ty = parameter
                            .named_children(&mut cursor)
                            .find(|child| child.kind() != "modifiers")?;
                        ty
                    }
                    "receiver_parameter" | "line_comment" | "block_comment" => continue,
                    _ => return None,
                };
                let mut ty = type_name(ty, source.as_bytes())?;
                if let Some(dimensions) = parameter.child_by_field_name("dimensions") {
                    ty.push_str(
                        &"[]".repeat(
                            dimensions
                                .utf8_text(source.as_bytes())
                                .ok()?
                                .matches('[')
                                .count(),
                        ),
                    );
                }
                result.parameters.push(ty);
            }
            Some(result)
        })
    }

    fn applicability(&self, arguments: &[Option<String>]) -> Option<(bool, bool)> {
        let fixed = self.parameters.len() - usize::from(self.variadic);
        if arguments.len() < fixed || (!self.variadic && arguments.len() != fixed) {
            return None;
        }
        let mut exact = true;
        for (argument, parameter) in arguments[..fixed].iter().zip(&self.parameters) {
            exact &= compatible(argument.as_deref(), parameter)?;
        }
        if !self.variadic {
            return Some((true, exact));
        }
        let element = &self.parameters[fixed];
        if let [argument] = &arguments[fixed..] {
            let array = format!("{element}[]");
            if argument
                .as_deref()
                .is_some_and(|argument| same_type(argument, &array))
            {
                return Some((true, exact));
            }
        }
        for argument in &arguments[fixed..] {
            exact &= compatible(argument.as_deref(), element)?;
        }
        Some((false, exact))
    }
}

impl Field {
    /// Parses the declared type of a field from its stored declaration, which
    /// the resolution query truncates: only the type and declarators, which
    /// precede the initializer, have to survive.
    fn parse(node: &Node) -> Option<Self> {
        let source = format!("class Holder {{ {}\n}}", node.signature.as_deref()?);
        parse_declaration(&source, |class| {
            let body = class.child_by_field_name("body")?;
            let mut cursor = body.walk();
            let field = body
                .named_children(&mut cursor)
                .find(|child| child.kind() == "field_declaration")?;
            let mut cursor = field.walk();
            let declares =
                field
                    .children_by_field_name("declarator", &mut cursor)
                    .any(|declarator| {
                        declarator
                            .child_by_field_name("name")
                            .and_then(|name| name.utf8_text(source.as_bytes()).ok())
                            == Some(node.name.as_str())
                    });
            let ty = field.child_by_field_name("type")?;
            if !declares || ty.has_error() {
                return None;
            }
            Some(Self {
                ty: type_name(ty, source.as_bytes())?,
                is_private: has_modifier(field, "private"),
            })
        })
    }
}

impl Hierarchy {
    fn parse(node: &Node) -> Self {
        let Some(signature) = &node.signature else {
            return Self::default();
        };
        let source = format!("{signature} {{}}");
        parse_declaration(&source, |declaration| {
            let mut hierarchy = Self::default();
            let mut cursor = declaration.walk();
            for child in declaration.named_children(&mut cursor) {
                match child.kind() {
                    "superclass" => {
                        hierarchy.superclass = child
                            .named_child(0)
                            .and_then(|ty| type_name(ty, source.as_bytes()));
                    }
                    "super_interfaces" | "extends_interfaces" => {
                        if let Some(list) = child.named_child(0) {
                            let mut cursor = list.walk();
                            hierarchy.interfaces.extend(
                                list.named_children(&mut cursor)
                                    .filter_map(|ty| type_name(ty, source.as_bytes())),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Some(hierarchy)
        })
        .unwrap_or_default()
    }
}

impl<'a> JavaIndex<'a> {
    pub(super) fn insert(&mut self, node: &'a Node) {
        if lang_from_path(&node.file_path) != "java" {
            return;
        }
        match node.kind {
            NodeKind::Package => {
                self.packages.insert(&node.file_path, &node.name);
            }
            NodeKind::Use => self.imports.entry(&node.file_path).or_default().push(node),
            NodeKind::Method | NodeKind::AbstractMethod => {
                self.methods.insert(&node.id, OnceLock::new());
            }
            NodeKind::Field => {
                self.fields.insert(&node.id, OnceLock::new());
            }
            NodeKind::Class | NodeKind::InnerClass | NodeKind::Interface | NodeKind::Enum => {
                self.types.insert(&node.id, OnceLock::new());
            }
            _ => {}
        }
    }

    fn package(&self, file: &str) -> &str {
        self.packages.get(file).copied().unwrap_or_default()
    }

    fn hierarchy(&self, owner: &Node) -> Option<&Hierarchy> {
        Some(
            self.types
                .get(owner.id.as_str())?
                .get_or_init(|| Hierarchy::parse(owner)),
        )
    }

    fn method(&self, node: &Node) -> Option<&Method> {
        self.methods
            .get(node.id.as_str())?
            .get_or_init(|| Method::parse(node))
            .as_ref()
    }

    fn field(&self, node: &Node) -> Option<&Field> {
        self.fields
            .get(node.id.as_str())?
            .get_or_init(|| Field::parse(node))
            .as_ref()
    }
}

impl<'a> ReferenceResolver<'a> {
    pub(super) fn resolve_java_call(&self, reference: &UnresolvedRef) -> Option<ResolvedRef> {
        let raw = &reference.reference_name;
        let name = simple_ref_name(raw);
        let caller = *self.node_id_cache.get(reference.from_node_id.as_str())?;
        let owner = self.java_enclosing_type(caller)?;
        let target = if let Some(call) = Invocation::decode(raw) {
            self.java_invocation_target(owner, name, &call)?
        } else {
            // Older indexes contain unadorned receivers and a separate typed
            // sibling. Both can still use positive receiver evidence.
            if spelling(raw) != raw {
                return None;
            }
            let (start, static_only) = if let Some((ty, _)) = raw.rsplit_once("::") {
                (self.java_type(owner, ty)?, false)
            } else {
                let (receiver, _) = raw.rsplit_once('.')?;
                match (receiver, receiver.strip_suffix(".super")) {
                    ("this", _) => (owner, false),
                    ("super", _) => (self.java_superclass(owner)?, false),
                    (_, Some(qualifier)) => {
                        (self.java_super_receiver(owner, Some(qualifier))?, false)
                    }
                    (ty, None) => (self.java_type(owner, ty)?, true),
                }
            };
            self.java_method_target(start, owner, name, None, static_only)?
        };
        Some(ResolvedRef {
            original: reference.clone(),
            target_node_id: target.id.clone(),
            confidence: 0.95,
            resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
        })
    }

    fn java_enclosing_type(&self, node: &Node) -> Option<&'a Node> {
        if let Some(parent) = node
            .parent_id
            .as_deref()
            .and_then(|id| self.node_id_cache.get(id))
        {
            if self.java.types.contains_key(parent.id.as_str()) {
                return Some(parent);
            }
        }
        let (owner, _) = node.qualified_name.rsplit_once("::")?;
        unique(
            self.qualified_name_cache
                .get(owner)?
                .iter()
                .copied()
                .filter(|candidate| self.java.types.contains_key(candidate.id.as_str())),
        )
    }

    /// The outermost type around `node`: Java grants private access anywhere
    /// within the same top-level declaration.
    fn java_top_level(&self, node: &'a Node) -> &'a Node {
        let mut top = node;
        for _ in 0..super::MAX_SCOPE_OWNER_DEPTH {
            match self.java_enclosing_type(top) {
                Some(enclosing) => top = enclosing,
                None => break,
            }
        }
        top
    }

    /// The declared type of field `name`, looked up through `owner`'s
    /// hierarchy and then through each enclosing type's, as a simple name is
    /// in Java. The type is resolved in the file that declares the field.
    fn java_field_type(&self, owner: &'a Node, name: &str) -> Option<&'a Node> {
        let named = self.name_cache.get(name)?;
        let mut scope = owner;
        for _ in 0..super::MAX_SCOPE_OWNER_DEPTH {
            if let Some((node, field)) = self.java_member_field(scope, named) {
                return self.java_type(node, &field.ty);
            }
            scope = self.java_enclosing_type(scope)?;
        }
        None
    }

    fn java_member_field(&self, scope: &'a Node, named: &[&'a Node]) -> Option<(&'a Node, &Field)> {
        let mut visited = HashSet::new();
        let mut pending = vec![scope];
        while let Some(owner) = pending.pop() {
            if !visited.insert(owner.id.as_str()) || visited.len() > super::MAX_SCOPE_OWNER_DEPTH {
                return None;
            }
            for node in named.iter().copied().filter(|node| {
                node.kind == NodeKind::Field
                    && node
                        .qualified_name
                        .rsplit_once("::")
                        .is_some_and(|(prefix, _)| prefix == owner.qualified_name)
                    && node
                        .parent_id
                        .as_deref()
                        .is_none_or(|parent| parent == owner.id)
            }) {
                let Some(field) = self.java.field(node) else {
                    continue;
                };
                // Private fields are not inherited; package-private ones only
                // within their package.
                let inherited = owner.id != scope.id;
                if inherited
                    && node.visibility == Visibility::Private
                    && owner.kind != NodeKind::Interface
                    && (field.is_private
                        || self.java.package(&owner.file_path)
                            != self.java.package(&scope.file_path))
                {
                    continue;
                }
                return Some((node, field));
            }
            let hierarchy = self.java.hierarchy(owner)?;
            pending.extend(
                hierarchy
                    .interfaces
                    .iter()
                    .rev()
                    .filter_map(|name| self.java_type(owner, name)),
            );
            // The superclass is searched before the interfaces.
            pending.extend(self.java_superclass(owner));
        }
        None
    }

    fn java_type(&self, context: &Node, spelling: &str) -> Option<&'a Node> {
        let (head, suffix) = spelling.split_once('.').unwrap_or((spelling, ""));
        let leaf = spelling.rsplit('.').next()?;
        let candidates = self
            .name_cache
            .get(leaf)?
            .iter()
            .copied()
            .filter(|node| self.java.types.contains_key(node.id.as_str()));
        let source_name = |node: &Node| qualified_name_without_file_prefix(node).replace("::", ".");
        let matches_full = |node: &Node, path: &str| {
            let package = self.java.package(&node.file_path);
            if package.is_empty() {
                source_name(node) == path
            } else {
                path.strip_prefix(package)
                    .and_then(|path| path.strip_prefix('.'))
                    .is_some_and(|path| source_name(node) == path)
            }
        };
        let using = self
            .java
            .imports
            .get(context.file_path.as_str())
            .into_iter()
            .flatten();
        let local = |node: &&Node| {
            let name = qualified_name_without_file_prefix(node);
            if !name.contains("::") {
                return false;
            }
            node.file_path == context.file_path
                && name.rsplit_once("::").is_some_and(|(parent, _)| {
                    let context_name = qualified_name_without_file_prefix(context);
                    context_name == parent
                        || context_name
                            .strip_prefix(parent)
                            .is_some_and(|tail| tail.starts_with("::"))
                })
        };
        if suffix.is_empty() {
            if let Some(node) = unique(candidates.clone().filter(local)) {
                return Some(node);
            }
        }
        if !suffix.is_empty() {
            if let Some(node) = unique(
                candidates
                    .clone()
                    .filter(|node| matches_full(node, spelling)),
            ) {
                return Some(node);
            }
        }
        let mut imports = using
            .clone()
            .filter(|import| import.name.rsplit('.').next() == Some(head));
        if let Some(import) = imports.next() {
            if imports.next().is_some() {
                return None;
            }
            let path = if suffix.is_empty() {
                import.name.clone()
            } else {
                format!("{}.{suffix}", import.name)
            };
            return unique(candidates.filter(|node| matches_full(node, &path)));
        }
        let package = self.java.package(&context.file_path);
        if let Some(node) = unique(candidates.clone().filter(|node| {
            self.java.package(&node.file_path) == package && source_name(node) == spelling
        })) {
            return Some(node);
        }
        unique(candidates.filter(|node| {
            source_name(node) == spelling
                && (self.java.package(&node.file_path) == "java.lang"
                    || using.clone().any(|import| {
                        import.name.strip_suffix(".*") == Some(self.java.package(&node.file_path))
                    }))
        }))
    }

    fn java_superclass(&self, owner: &Node) -> Option<&'a Node> {
        let superclass = self.java.hierarchy(owner)?.superclass.as_deref()?;
        self.java_type(owner, superclass)
            .filter(|base| base.id != owner.id && base.kind != NodeKind::Interface)
    }

    fn java_super_receiver(&self, owner: &'a Node, qualifier: Option<&str>) -> Option<&'a Node> {
        let Some(qualifier) = qualifier else {
            return self.java_superclass(owner);
        };
        let base = self.java_type(owner, qualifier)?;
        if base.kind == NodeKind::Interface {
            return self
                .java
                .hierarchy(owner)?
                .interfaces
                .iter()
                .any(|ty| {
                    self.java_type(owner, ty)
                        .is_some_and(|node| node.id == base.id)
                })
                .then_some(base);
        }
        let mut enclosing = owner;
        for _ in 0..super::MAX_SCOPE_OWNER_DEPTH {
            enclosing = self.java_enclosing_type(enclosing)?;
            if enclosing.id == base.id {
                return self.java_superclass(enclosing);
            }
        }
        None
    }

    fn java_invocation_target(
        &self,
        owner: &'a Node,
        name: &str,
        call: &Invocation,
    ) -> Option<&'a Node> {
        let (start, static_only) = match &call.receiver {
            Receiver::Unknown => return None,
            Receiver::Enclosing => (owner, false),
            Receiver::Super(qualifier) => (
                self.java_super_receiver(owner, qualifier.as_deref())?,
                false,
            ),
            Receiver::Value(ty) => (self.java_type(owner, ty)?, false),
            // An upper-case simple name can also be an inherited constant.
            Receiver::Type(ty) => match self.java_type(owner, ty) {
                Some(start) => (start, true),
                None if !ty.contains('.') => (self.java_field_type(owner, ty)?, false),
                None => return None,
            },
            Receiver::Field(field) => (self.java_field_type(owner, field)?, false),
            Receiver::Outer(qualifier) => {
                let outer = self.java_type(owner, qualifier)?;
                let mut enclosing = owner;
                for _ in 0..super::MAX_SCOPE_OWNER_DEPTH {
                    if enclosing.id == outer.id {
                        break;
                    }
                    enclosing = self.java_enclosing_type(enclosing)?;
                }
                (enclosing.id == outer.id).then_some(outer)?;
                (outer, false)
            }
            Receiver::Result(invocation, method) => {
                let target = self.java_invocation_target(owner, method, invocation)?;
                let returns = self.java.method(target)?.returns.as_deref()?;
                (self.java_type(target, returns)?, false)
            }
        };
        self.java_method_target(start, owner, name, Some(&call.arguments), static_only)
    }

    fn java_method_target(
        &self,
        start: &'a Node,
        caller: &'a Node,
        name: &str,
        arguments: Option<&[Option<String>]>,
        static_only: bool,
    ) -> Option<&'a Node> {
        let named = self.name_cache.get(name)?;
        let mut visited = HashSet::new();
        let mut signatures = HashSet::new();
        let mut candidates = Vec::new();
        let mut next = Some(start);
        let mut interfaces = Vec::new();
        let caller_top = self.java_top_level(caller).id.as_str();
        while let Some(owner) = next {
            if !visited.insert(owner.id.as_str()) || visited.len() > super::MAX_SCOPE_OWNER_DEPTH {
                return None;
            }
            let mut declared_here = HashSet::new();
            for node in named.iter().copied().filter(|node| {
                node.qualified_name
                    .rsplit_once("::")
                    .is_some_and(|(prefix, _)| prefix == owner.qualified_name)
                    && node
                        .parent_id
                        .as_deref()
                        .is_none_or(|parent| parent == owner.id)
            }) {
                let Some(method) = self.java.method(node) else {
                    continue;
                };
                if (static_only && !method.is_static)
                    || (method.is_private && self.java_top_level(owner).id != caller_top)
                    || (node.visibility == Visibility::Private
                        && owner.kind != NodeKind::Interface
                        && self.java.package(&caller.file_path)
                            != self.java.package(&owner.file_path))
                {
                    continue;
                }
                let Some(rank) =
                    arguments.map_or(Some((false, false)), |args| method.applicability(args))
                else {
                    continue;
                };
                let mut signature = method.parameters.clone();
                if method.variadic {
                    signature.last_mut()?.push_str("[]");
                }
                if !signatures.contains(&signature) {
                    declared_here.insert(signature);
                    candidates.push((rank, node));
                }
            }
            signatures.extend(declared_here);
            if !static_only {
                interfaces.extend(
                    self.java
                        .hierarchy(owner)?
                        .interfaces
                        .iter()
                        .filter_map(|name| self.java_type(owner, name)),
                );
            }
            next = self.java_superclass(owner).or_else(|| {
                interfaces
                    .pop()
                    .filter(|base| !visited.contains(base.id.as_str()))
                    .or_else(|| {
                        interfaces
                            .iter()
                            .rposition(|base| !visited.contains(base.id.as_str()))
                            .map(|index| interfaces.swap_remove(index))
                    })
            });
        }
        let best_rank = candidates.iter().map(|(rank, _)| *rank).max()?;
        unique(
            candidates
                .into_iter()
                .filter(|(rank, _)| *rank == best_rank)
                .map(|(_, node)| node),
        )
    }
}

fn unique<T>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn same_type(left: &str, right: &str) -> bool {
    left == right
        || left.strip_prefix("java.lang.") == Some(right)
        || right.strip_prefix("java.lang.") == Some(left)
}

// Unknown reference conversions remain possible. They cannot select an
// overload over an exact match, nor break a tie between possible candidates.
fn compatible(argument: Option<&str>, parameter: &str) -> Option<bool> {
    let Some(argument) = argument else {
        return Some(false);
    };
    if same_type(argument, parameter) {
        return Some(true);
    }
    let numeric: &[&str] = match argument {
        "byte" => &["short", "int", "long", "float", "double"],
        "short" | "char" => &["int", "long", "float", "double"],
        "int" => &["long", "float", "double"],
        "long" => &["float", "double"],
        "float" => &["double"],
        _ => &[],
    };
    let boxed = match parameter.strip_prefix("java.lang.").unwrap_or(parameter) {
        "Byte" => "byte",
        "Short" => "short",
        "Character" => "char",
        "Integer" => "int",
        "Long" => "long",
        "Float" => "float",
        "Double" => "double",
        "Boolean" => "boolean",
        _ => "",
    };
    if is_primitive(parameter) {
        return (numeric.contains(&parameter)
            || !is_primitive(argument)
                && !same_type(argument, "String")
                && !argument.ends_with("[]"))
        .then_some(false);
    }
    if is_primitive(argument) {
        if !boxed.is_empty() {
            return (argument == boxed).then_some(false);
        }
        if same_type(parameter, "String") || parameter.ends_with("[]") {
            return None;
        }
    }
    Some(false)
}

fn is_primitive(ty: &str) -> bool {
    matches!(
        ty,
        "byte" | "short" | "char" | "int" | "long" | "float" | "double" | "boolean"
    )
}
