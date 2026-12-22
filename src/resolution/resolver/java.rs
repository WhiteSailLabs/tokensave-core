//! Resolve Java calls using their receiver, hierarchy and argument evidence.

use std::sync::OnceLock;

use super::{
    lang_from_path, qualified_name_without_file_prefix, simple_ref_name, HashMap, HashSet,
};
use super::{
    Node, NodeKind, ReferenceResolver, ResolvedBy, ResolvedRef, UnresolvedRef, Visibility,
};
use crate::extraction::java_calls::{
    decode_method_reference, field_declaration, has_modifier, parse_declaration, spelling,
    type_name, with_dimensions, FieldDeclaration, Invocation, Receiver,
};

#[derive(Default)]
pub(super) struct JavaIndex<'a> {
    packages: HashMap<&'a str, Option<&'a str>>,
    imports: HashMap<&'a str, Vec<&'a Node>>,
    types: HashMap<&'a str, OnceLock<Hierarchy>>,
    methods: HashMap<&'a str, OnceLock<Option<Method>>>,
    fields: HashMap<&'a str, OnceLock<Option<FieldDeclaration>>>,
}

#[derive(Default)]
struct Hierarchy {
    superclass: Option<String>,
    interfaces: Vec<String>,
}

#[derive(Clone, Copy)]
enum MethodReceiver {
    Any,
    Static,
    Instance,
}

impl From<bool> for MethodReceiver {
    fn from(static_only: bool) -> Self {
        if static_only {
            Self::Static
        } else {
            Self::Any
        }
    }
}

struct Method {
    parameters: Vec<CallType>,
    variadic: bool,
    is_static: bool,
    is_private: bool,
    returns: Option<String>,
}

struct CallType {
    name: String,
    indexed: bool,
}

impl CallType {
    fn is_known_reference(&self) -> bool {
        self.indexed || self.name.contains('.') || self.name.ends_with("[]")
    }
}

impl Method {
    fn parse(node: &Node, resolve_type: impl Fn(&str) -> CallType) -> Option<Self> {
        // A newline keeps a trailing `//` comment from swallowing the `;`.
        let source = format!("class Holder {{ {}\n; }}", node.signature.as_deref()?);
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
                let ty = with_dimensions(type_name(ty, source.as_bytes())?, parameter);
                result.parameters.push(resolve_type(&ty));
            }
            Some(result)
        })
    }

    fn applicability(&self, arguments: &[Option<CallType>]) -> Option<(bool, bool)> {
        let fixed = self.parameters.len() - usize::from(self.variadic);
        if arguments.len() < fixed || (!self.variadic && arguments.len() != fixed) {
            return None;
        }
        let mut exact = true;
        for (argument, parameter) in arguments[..fixed].iter().zip(&self.parameters) {
            exact &= compatible(argument.as_ref(), parameter)?;
        }
        if !self.variadic {
            return Some((true, exact));
        }
        let element = &self.parameters[fixed];
        if let [argument] = &arguments[fixed..] {
            let array = format!("{}[]", element.name);
            if argument.as_ref().is_some_and(|ty| ty.name == array) {
                return Some((true, exact));
            }
        }
        for argument in &arguments[fixed..] {
            exact &= compatible(argument.as_ref(), element)?;
        }
        Some((false, exact))
    }
}

impl Hierarchy {
    fn parse(node: &Node) -> Self {
        let Some(signature) = &node.signature else {
            return Self::default();
        };
        // An anonymous class `new Base(args) { ... }` extends or implements
        // Base; `java_superclass` admits it only if it is a class.
        if let Some(creation) = signature.strip_prefix("new ") {
            let base = creation
                .split(['(', '<', '{'])
                .next()
                .unwrap_or_default()
                .trim();
            if base.is_empty() {
                return Self::default();
            }
            return Self {
                superclass: Some(base.to_string()),
                interfaces: vec![base.to_string()],
            };
        }
        let source = format!("{signature}\n{{}}");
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
        if matches!(node.kind, NodeKind::KotlinPackage | NodeKind::ScalaPackage) {
            // A Scala file can contain multiple package clauses. In that case
            // a file-wide package cannot identify its receiver types.
            self.packages
                .entry(&node.file_path)
                .and_modify(|package| *package = None)
                .or_insert(Some(&node.name));
            return;
        }
        if lang_from_path(&node.file_path) != "java" {
            return;
        }
        match node.kind {
            NodeKind::Package => {
                self.packages.insert(&node.file_path, Some(&node.name));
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
        self.packages
            .get(file)
            .copied()
            .flatten()
            .unwrap_or_default()
    }

    fn hierarchy(&self, owner: &Node) -> Option<&Hierarchy> {
        Some(
            self.types
                .get(owner.id.as_str())?
                .get_or_init(|| Hierarchy::parse(owner)),
        )
    }

    fn field(&self, node: &Node) -> Option<&FieldDeclaration> {
        self.fields
            .get(node.id.as_str())?
            .get_or_init(|| field_declaration(node.signature.as_deref()?, &node.name))
            .as_ref()
    }
}

impl<'a> ReferenceResolver<'a> {
    fn java_method(&self, node: &Node) -> Option<&Method> {
        self.java
            .methods
            .get(node.id.as_str())?
            .get_or_init(|| Method::parse(node, |ty| self.java_call_type(node, ty)))
            .as_ref()
    }

    pub(super) fn resolve_java_call(&self, reference: &UnresolvedRef) -> Option<ResolvedRef> {
        let raw = &reference.reference_name;
        let name = simple_ref_name(raw);
        let caller = *self.node_id_cache.get(reference.from_node_id.as_str())?;
        let owner = self.java_call_owner(caller)?;
        let target = if let Some(call) = Invocation::decode(raw) {
            if matches!(call.receiver, Receiver::Enclosing) && spelling(raw) == name {
                let Some(scope) = self.java_bare_call_scope(owner, name) else {
                    // Keep the existing lookup for bare calls without a declaration
                    // in the enclosing types, such as statically imported methods.
                    let mut bare = reference.clone();
                    bare.reference_name = name.to_string();
                    let mut resolved = self.try_exact_name_match(&bare)?;
                    resolved.original = reference.clone();
                    return Some(resolved);
                };
                self.java_method_target(
                    scope,
                    owner,
                    name,
                    Some(&call.arguments),
                    MethodReceiver::Any,
                )?
            } else {
                self.java_invocation_target(owner, name, &call)?
            }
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
            self.java_method_target(start, owner, name, None, static_only.into())?
        };
        Some(ResolvedRef {
            original: reference.clone(),
            target_node_id: target.id.clone(),
            confidence: 0.95,
            resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
        })
    }

    fn java_bare_call_scope(&self, mut owner: &'a Node, name: &str) -> Option<&'a Node> {
        let named = self.name_cache.get(name)?;
        for _ in 0..super::MAX_SCOPE_OWNER_DEPTH {
            if named.iter().any(|node| {
                matches!(node.kind, NodeKind::Method | NodeKind::AbstractMethod)
                    && node.parent_id.as_deref() == Some(owner.id.as_str())
            }) {
                return Some(owner);
            }
            owner = self.java_enclosing_type(owner)?;
        }
        None
    }

    pub(super) fn resolve_java_method_reference(
        &self,
        reference: &UnresolvedRef,
    ) -> Option<ResolvedRef> {
        let caller = *self.node_id_cache.get(reference.from_node_id.as_str())?;
        let owner = self.java_call_owner(caller)?;
        let receiver = decode_method_reference(&reference.reference_name)?;
        let written = spelling(&reference.reference_name);
        let constructor = written.ends_with("::new");
        let typed = written
            .split("::")
            .next()
            .is_some_and(|qualifier| qualifier.contains('<'));
        let (start, static_only) = match &receiver {
            // `X::new` and `X<T>::m` name a type even where a field `X` is in scope.
            Receiver::Type(ty) if constructor || typed => (self.java_type(owner, ty)?, true),
            _ => self.java_receiver_type(owner, &receiver)?,
        };
        let name = simple_ref_name(&reference.reference_name);
        let target = if constructor {
            self.java_constructor_reference(start)?
        } else {
            // A type qualifier can denote an unbound instance method or a
            // static method. A value qualifier binds an instance instead.
            let mode = if static_only {
                MethodReceiver::Any
            } else {
                MethodReceiver::Instance
            };
            // No functional-interface argument evidence is available here.
            self.java_method_target(start, owner, name, None, mode)?
        };
        Some(ResolvedRef {
            original: reference.clone(),
            target_node_id: target.id.clone(),
            confidence: 0.95,
            resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
        })
    }

    fn java_constructor_reference(&self, owner: &'a Node) -> Option<&'a Node> {
        if !matches!(owner.kind, NodeKind::Class | NodeKind::InnerClass) {
            return None;
        }
        let mut constructors = self
            .name_cache
            .get(owner.name.as_str())?
            .iter()
            .copied()
            .filter(|node| {
                node.kind == NodeKind::Constructor
                    && node.parent_id.as_deref() == Some(owner.id.as_str())
            });
        match (constructors.next(), constructors.next()) {
            (None, None) => Some(owner),
            (Some(constructor), None) => Some(constructor),
            _ => None,
        }
    }

    /// Resolve calls to a Kotlin or Scala receiver visible in the Java file.
    pub(super) fn resolve_java_call_on_jvm_type(
        &self,
        reference: &UnresolvedRef,
    ) -> Option<ResolvedRef> {
        let raw = &reference.reference_name;
        let name = simple_ref_name(raw);
        let caller = *self.node_id_cache.get(reference.from_node_id.as_str())?;
        let owner = self.java_call_owner(caller)?;
        let (ty, declared) = match Invocation::decode(raw) {
            Some(Invocation {
                receiver: Receiver::Value(ty),
                ..
            }) => (ty, true),
            Some(Invocation {
                receiver: Receiver::Type(ty),
                ..
            }) => (ty, false),
            Some(_) => return None,
            None => raw
                .rsplit_once("::")
                .or_else(|| raw.rsplit_once('.'))
                .map(|(ty, _)| (ty.to_string(), false))?,
        };
        if self.java_type(owner, &ty).is_some() {
            return None;
        }
        // A field in scope obscures a Kotlin or Scala type too, even when the
        // field's own type is not indexed. The declared type of a value is
        // always a type.
        let head = ty.split('.').next().unwrap_or(&ty);
        let field = (!declared)
            .then(|| self.java_scope_field(owner, head))
            .flatten();
        let (owner, ty) = match field {
            Some(_) if ty.contains('.') => return None,
            // The field itself can have a Kotlin or Scala type.
            Some((node, field)) => (node, field.ty.clone()),
            None => (owner, ty),
        };
        let receiver = self.java_type_in_scope(owner, &ty, |node| {
            matches!(
                node.kind,
                NodeKind::Class | NodeKind::InnerClass | NodeKind::Interface | NodeKind::Enum
            ) && matches!(lang_from_path(&node.file_path), "kotlin" | "scala")
                && !matches!(self.java.packages.get(node.file_path.as_str()), Some(None))
        })?;
        let qualified_name = format!("{}::{name}", receiver.qualified_name);
        let target = unique(
            self.qualified_name_cache
                .get(qualified_name.as_str())?
                .iter()
                .copied()
                .filter(|node| {
                    node.file_path == receiver.file_path && self.is_candidate(reference, node)
                }),
        )?;
        Some(ResolvedRef {
            original: reference.clone(),
            target_node_id: target.id.clone(),
            confidence: 0.95,
            resolved_by: ResolvedBy::QualifiedMatch.as_str().to_string(),
        })
    }

    /// The type whose members a call in `caller` sees: the caller itself for
    /// an anonymous class's field initializers and initializer blocks.
    fn java_call_owner(&self, caller: &'a Node) -> Option<&'a Node> {
        if self.java.types.contains_key(caller.id.as_str()) {
            return Some(caller);
        }
        self.java_enclosing_type(caller)
    }

    fn java_enclosing_type(&self, node: &Node) -> Option<&'a Node> {
        // A local or anonymous class is parented by the method declaring it.
        // A member of an enum constant's body is parented by the constant: the
        // body is an anonymous subclass of the enum, which owns the call.
        let mut parent = node.parent_id.as_deref();
        for _ in 0..super::MAX_SCOPE_OWNER_DEPTH {
            let Some(candidate) = parent.and_then(|id| self.node_id_cache.get(id)) else {
                break;
            };
            if self.java.types.contains_key(candidate.id.as_str()) {
                return Some(candidate);
            }
            if !is_java_scope_member(&candidate.kind) {
                break;
            }
            parent = candidate.parent_id.as_deref();
        }
        let mut name = node.qualified_name.as_str();
        for _ in 0..super::MAX_SCOPE_OWNER_DEPTH {
            let (owner, _) = name.rsplit_once("::")?;
            let named = self.qualified_name_cache.get(owner)?;
            if let Some(found) = unique(
                named
                    .iter()
                    .copied()
                    .filter(|candidate| self.java.types.contains_key(candidate.id.as_str())),
            ) {
                return Some(found);
            }
            // Climb past the method declaring a local or anonymous class, or
            // the enum constant whose body declares the caller.
            if !named
                .iter()
                .any(|candidate| is_java_scope_member(&candidate.kind))
            {
                return None;
            }
            name = owner;
        }
        None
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
        // Only a member: `this.x` never names a statically imported field.
        let (node, field) = self.java_owned_field(owner, self.name_cache.get(name)?)?;
        self.java_type(node, &field.ty)
    }

    /// The field that a simple name denotes in `owner`, imported ones included.
    fn java_scope_field(
        &self,
        owner: &'a Node,
        name: &str,
    ) -> Option<(&'a Node, &FieldDeclaration)> {
        let named = self.name_cache.get(name)?;
        // Most receiver names are type names that match no field.
        if !named.iter().any(|node| node.kind == NodeKind::Field) {
            return None;
        }
        self.java_owned_field(owner, named)
            .or_else(|| self.java_static_import_field(owner, named))
    }

    fn java_owned_field(
        &self,
        mut scope: &'a Node,
        named: &[&'a Node],
    ) -> Option<(&'a Node, &FieldDeclaration)> {
        for _ in 0..super::MAX_SCOPE_OWNER_DEPTH {
            if let Some(found) = self.java_member_field(scope, named) {
                return Some(found);
            }
            scope = self.java_enclosing_type(scope)?;
        }
        None
    }

    /// A field named by a static import: `import static p.Holder.Slot;`, or
    /// `import static p.Holder.*;` when no single import names it.
    fn java_static_import_field(
        &self,
        owner: &'a Node,
        named: &[&'a Node],
    ) -> Option<(&'a Node, &FieldDeclaration)> {
        let fields = |member: &'a str| {
            self.java
                .imports
                .get(owner.file_path.as_str())
                .into_iter()
                .flatten()
                .filter(|import| is_static_import(import))
                .filter_map(|import| import.name.rsplit_once('.'))
                .filter(move |(_, found)| *found == member)
                .filter_map(|(holder, _)| self.java_type(owner, holder))
                .filter_map(|holder| self.java_member_field(holder, named))
                // A static import brings in only static, accessible fields.
                .filter(|(node, field)| {
                    field.is_static
                        && !field.is_private
                        && (field.is_public
                            || self.java.package(&node.file_path)
                                == self.java.package(&owner.file_path))
                })
        };
        // A single import can name a method, so only a field it finds takes
        // precedence. Two holders can inherit the same field.
        let name = named.first()?.name.as_str();
        for member in [name, "*"] {
            let mut found = fields(member);
            if let Some(first) = found.next() {
                return found
                    .all(|(node, _)| node.id == first.0.id)
                    .then_some(first);
            }
        }
        None
    }

    fn java_member_field(
        &self,
        scope: &'a Node,
        named: &[&'a Node],
    ) -> Option<(&'a Node, &FieldDeclaration)> {
        let mut visited = HashSet::new();
        // Whether every type on the path from `scope` shares its package. A
        // package-private field is not inherited through another package.
        let mut pending = vec![(scope, true)];
        while let Some((owner, same_package)) = pending.pop() {
            // A shared interface is pushed once per path to it; past the cap
            // the search gives up on deeper types.
            if visited.len() >= super::MAX_SCOPE_OWNER_DEPTH {
                break;
            }
            if !visited.insert(owner.id.as_str()) {
                continue;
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
                    && (field.is_private || !same_package)
                {
                    continue;
                }
                return Some((node, field));
            }
            let hierarchy = self.java.hierarchy(owner)?;
            let interfaces = hierarchy
                .interfaces
                .iter()
                .rev()
                .filter_map(|name| self.java_type(owner, name));
            // The superclass is searched before the interfaces.
            let supertypes = interfaces.chain(self.java_superclass(owner));
            let package = self.java.package(&scope.file_path);
            pending.extend(supertypes.map(|parent| {
                let same = same_package && self.java.package(&parent.file_path) == package;
                (parent, same)
            }));
        }
        None
    }

    fn java_type(&self, context: &Node, spelling: &str) -> Option<&'a Node> {
        self.java_type_in_scope(context, spelling, |node| {
            self.java.types.contains_key(node.id.as_str())
        })
    }

    fn java_type_in_scope(
        &self,
        context: &Node,
        spelling: &str,
        is_receiver_type: impl Fn(&Node) -> bool + Clone,
    ) -> Option<&'a Node> {
        let (head, suffix) = spelling.split_once('.').unwrap_or((spelling, ""));
        let leaf = spelling.rsplit('.').next()?;
        let candidates = self
            .name_cache
            .get(leaf)?
            .iter()
            .copied()
            .filter(|node| is_receiver_type(node));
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
        let context_name = qualified_name_without_file_prefix(context);
        if suffix.is_empty() {
            let scoped = candidates.clone().filter_map(|node| {
                let (parent, _) = qualified_name_without_file_prefix(node).rsplit_once("::")?;
                (node.file_path == context.file_path
                    && (context_name == parent
                        || context_name
                            .strip_prefix(parent)
                            .is_some_and(|tail| tail.starts_with("::"))))
                .then_some((parent.len(), node))
            });
            // A local type shadows types in outer scopes. Two types in the
            // same indexed scope can still denote separate lexical blocks.
            if let Some(depth) = scoped.clone().map(|(depth, _)| depth).max() {
                return unique(scoped.filter_map(|(rank, node)| (rank == depth).then_some(node)));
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
        let imported_path = |import: &Node| {
            if suffix.is_empty() {
                import.name.clone()
            } else {
                format!("{}.{suffix}", import.name)
            }
        };
        // A static import that names only an indexed field hides no type. One
        // that names a type, or nothing indexed, still blocks the fallbacks.
        let mut imports = using
            .clone()
            .filter(|import| import.name.rsplit('.').next() == Some(head))
            .filter(|import| {
                !is_static_import(import) || {
                    let named = self.name_cache.get(head);
                    let mut denoted = named
                        .into_iter()
                        .flatten()
                        .filter(|node| matches_full(node, &import.name))
                        .peekable();
                    denoted.peek().is_none()
                        || denoted.any(|node| {
                            self.java.types.contains_key(node.id.as_str()) || is_type(&node.kind)
                        })
                }
            });
        if let Some(import) = imports.next() {
            if imports.next().is_some() {
                return None;
            }
            let path = imported_path(import);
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

    fn java_call_type(&self, context: &Node, spelling: &str) -> CallType {
        let base = spelling.trim_end_matches("[]");
        let dimensions = &spelling[base.len()..];
        let declaration = self.java_type(context, base);
        let name = if let Some(node) = declaration {
            let package = self.java.package(&node.file_path);
            let name = qualified_name_without_file_prefix(node).replace("::", ".");
            if package.is_empty() {
                name
            } else {
                format!("{package}.{name}")
            }
        } else {
            let (head, suffix) = base.split_once('.').unwrap_or((base, ""));
            let import = unique(
                self.java
                    .imports
                    .get(context.file_path.as_str())
                    .into_iter()
                    .flatten()
                    .map(|node| node.name.as_str())
                    .filter(|name| name.rsplit('.').next() == Some(head)),
            );
            match import {
                Some(import) if suffix.is_empty() => import.to_string(),
                Some(import) => format!("{import}.{suffix}"),
                None if matches!(
                    base,
                    "String"
                        | "Object"
                        | "CharSequence"
                        | "Comparable"
                        | "Byte"
                        | "Short"
                        | "Character"
                        | "Integer"
                        | "Long"
                        | "Float"
                        | "Double"
                        | "Boolean"
                ) =>
                {
                    format!("java.lang.{base}")
                }
                None => base.to_string(),
            }
        };
        CallType {
            name: format!("{name}{dimensions}"),
            indexed: declaration.is_some(),
        }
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
        let (start, static_only) = self.java_receiver_type(owner, &call.receiver)?;
        self.java_method_target(
            start,
            owner,
            name,
            Some(&call.arguments),
            static_only.into(),
        )
    }

    fn java_receiver_type(&self, owner: &'a Node, receiver: &Receiver) -> Option<(&'a Node, bool)> {
        let result = match receiver {
            Receiver::Unknown => return None,
            Receiver::Enclosing => (owner, false),
            Receiver::Super(qualifier) => (
                self.java_super_receiver(owner, qualifier.as_deref())?,
                false,
            ),
            Receiver::Value(ty) => (self.java_type(owner, ty)?, false),
            Receiver::Local {
                name,
                line,
                column,
                static_only,
            } => {
                let declaration =
                    unique(self.name_cache.get(name.as_str())?.iter().copied().filter(
                        |candidate| {
                            candidate.kind == NodeKind::InnerClass
                                && candidate.file_path == owner.file_path
                                && candidate.start_line == *line
                                && candidate.start_column == *column
                                && self.java.types.contains_key(candidate.id.as_str())
                        },
                    ))?;
                (declaration, *static_only)
            }
            Receiver::Type(ty) => {
                let (head, members) = ty.split_once('.').unwrap_or((ty, ""));
                // A field in scope obscures a type or package with the same simple
                // name (JLS 6.4.2), so `Slot.Inner` reads field `Inner` of field `Slot`.
                match self.java_scope_field(owner, head) {
                    Some((node, field)) => {
                        let mut start = self.java_type(node, &field.ty)?;
                        for member in members.split('.').filter(|member| !member.is_empty()) {
                            let named = self.name_cache.get(member)?;
                            let (node, field) = self.java_member_field(start, named)?;
                            start = self.java_type(node, &field.ty)?;
                        }
                        (start, false)
                    }
                    None => (self.java_type(owner, ty)?, true),
                }
            }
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
                let returns = self.java_method(target)?.returns.as_deref()?;
                (self.java_type(target, returns)?, false)
            }
        };
        Some(result)
    }

    fn java_method_target(
        &self,
        start: &'a Node,
        caller: &'a Node,
        name: &str,
        arguments: Option<&[Option<String>]>,
        receiver: MethodReceiver,
    ) -> Option<&'a Node> {
        let named = self.name_cache.get(name)?;
        let arguments = arguments.map(|args| {
            args.iter()
                .map(|arg| arg.as_deref().map(|ty| self.java_call_type(caller, ty)))
                .collect::<Vec<_>>()
        });
        let mut visited = HashSet::new();
        let mut signatures = HashSet::new();
        let mut candidates = Vec::new();
        let mut next = Some(start);
        let mut interfaces = Vec::new();
        let caller_top = self.java_top_level(caller).id.as_str();
        while let Some(owner) = next {
            // Stop at a cycle or at the cap, keeping the candidates found so
            // far: those of the nearest types take precedence anyway.
            if visited.len() >= super::MAX_SCOPE_OWNER_DEPTH || !visited.insert(owner.id.as_str()) {
                break;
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
                let Some(method) = self.java_method(node) else {
                    continue;
                };
                if (matches!(receiver, MethodReceiver::Static) && !method.is_static)
                    || (matches!(receiver, MethodReceiver::Instance) && method.is_static)
                    || (method.is_private && self.java_top_level(owner).id != caller_top)
                    || (node.visibility == Visibility::Private
                        && owner.kind != NodeKind::Interface
                        && self.java.package(&caller.file_path)
                            != self.java.package(&owner.file_path))
                {
                    continue;
                }
                let Some(rank) = arguments
                    .as_deref()
                    .map_or(Some((false, false)), |args| method.applicability(args))
                else {
                    continue;
                };
                let mut signature: Vec<_> =
                    method.parameters.iter().map(|ty| ty.name.clone()).collect();
                if method.variadic {
                    signature.last_mut()?.push_str("[]");
                }
                if !signatures.contains(&signature) {
                    declared_here.insert(signature);
                    candidates.push((rank, node));
                }
            }
            signatures.extend(declared_here);
            if !matches!(receiver, MethodReceiver::Static) {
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

/// A declaration between a member and the type that owns its calls: the
/// method declaring a local or anonymous class, or an enum constant with a
/// body.
fn is_java_scope_member(kind: &NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Method | NodeKind::Constructor | NodeKind::InitBlock | NodeKind::EnumVariant
    )
}

/// Whether `kind` is a type of any JVM language.
fn is_type(kind: &NodeKind) -> bool {
    matches!(
        kind,
        NodeKind::Class
            | NodeKind::InnerClass
            | NodeKind::Interface
            | NodeKind::Enum
            | NodeKind::Record
            | NodeKind::Trait
            | NodeKind::CaseClass
            | NodeKind::DataClass
            | NodeKind::SealedClass
            | NodeKind::ScalaObject
            | NodeKind::KotlinObject
            | NodeKind::CompanionObject
    )
}

/// Whether a Java import node is an `import static`.
fn is_static_import(import: &Node) -> bool {
    import
        .signature
        .as_deref()
        .is_some_and(|text| text.split_whitespace().nth(1) == Some("static"))
}

fn unique<T>(mut values: impl Iterator<Item = T>) -> Option<T> {
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

// Unknown reference conversions remain possible. They cannot select an
// overload over an exact match, nor break a tie between possible candidates.
fn compatible(argument: Option<&CallType>, parameter: &CallType) -> Option<bool> {
    const STRING: &str = "java.lang.String";

    let Some(argument) = argument else {
        return Some(false);
    };
    let parameter_name = parameter.name.as_str();
    if argument.name == parameter_name {
        return Some(true);
    }
    // String is final and cannot implement an arbitrary project interface.
    if parameter_name == STRING && argument.is_known_reference() {
        return None;
    }
    if argument.name == STRING
        && parameter.is_known_reference()
        && !matches!(
            parameter_name,
            "java.lang.Object"
                | "java.lang.CharSequence"
                | "java.lang.Comparable"
                | "java.io.Serializable"
                | "java.lang.constant.Constable"
                | "java.lang.constant.ConstantDesc"
        )
    {
        return None;
    }
    let argument = argument.name.as_str();
    let numeric: &[&str] = match argument {
        "byte" => &["short", "int", "long", "float", "double"],
        "short" | "char" => &["int", "long", "float", "double"],
        "int" => &["long", "float", "double"],
        "long" => &["float", "double"],
        "float" => &["double"],
        _ => &[],
    };
    let boxed = match parameter_name.strip_prefix("java.lang.").unwrap_or("") {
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
    if is_primitive(parameter_name) {
        return (numeric.contains(&parameter_name)
            || !is_primitive(argument) && argument != STRING && !argument.ends_with("[]"))
        .then_some(false);
    }
    if is_primitive(argument) {
        if !boxed.is_empty() {
            return (argument == boxed).then_some(false);
        }
        if parameter_name == STRING || parameter_name.ends_with("[]") {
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
