//! Narrow same-named Rust functions by the inline module that declares them.
//!
//! Scoring prefers the candidate nearest to the call. A unit test often has the
//! name of the function it tests and sits closer to the function's callers, so
//! without this step their calls bind to the test.

use super::{lang_from_path, module_name, path_scope, HashMap, HashSet, MAX_SCOPE_OWNER_DEPTH};
use super::{EdgeKind, Node, NodeKind, ReferenceResolver, UnresolvedRef};

/// Every identifier in the `use` declarations of each Rust file.
///
/// Covers grouped, renamed and glob imports without parsing them. An identifier
/// too many only leaves a candidate in place.
#[derive(Default)]
pub(super) struct RustImports<'a>(HashMap<&'a str, HashSet<&'a str>>);

impl<'a> RustImports<'a> {
    pub(super) fn insert(&mut self, node: &'a Node) {
        if node.kind == NodeKind::Use && lang_from_path(&node.file_path) == "rust" {
            let identifiers = node
                .name
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .filter(|identifier| !identifier.is_empty());
            self.0
                .entry(node.file_path.as_str())
                .or_default()
                .extend(identifiers);
        }
    }

    fn mentions(&self, file: &str, module: &str) -> bool {
        self.0
            .get(file)
            .is_some_and(|identifiers| identifiers.contains(module))
    }
}

impl<'a> ReferenceResolver<'a> {
    /// Drops functions that a Rust call cannot name from where it stands.
    ///
    /// Returns `candidates` unchanged when nothing would remain, so a module
    /// layout this does not model still resolves by score. A path that matches
    /// no function is also left alone: `helix_event::dispatch()` may name a
    /// re-export, and dropping every function would leave only methods.
    pub(super) fn narrow_rust_functions<'n>(
        &self,
        uref: &UnresolvedRef,
        candidates: Vec<&'n Node>,
    ) -> Vec<&'n Node> {
        if candidates.len() < 2
            || uref.reference_kind != EdgeKind::Calls
            || lang_from_path(&uref.file_path) != "rust"
        {
            return candidates;
        }
        let nameable: Vec<&Node> = candidates
            .iter()
            .copied()
            .filter(|node| node.kind != NodeKind::Function || self.can_name(uref, node))
            .collect();
        let is_path = uref.reference_name.contains("::");
        if nameable
            .iter()
            .any(|node| !is_path || node.kind == NodeKind::Function)
        {
            nameable
        } else {
            candidates
        }
    }

    /// Whether the path written in `uref` can name the function `node`.
    fn can_name(&self, uref: &UnresolvedRef, node: &Node) -> bool {
        let module = self.inline_module(node);
        let Some((qualifier, _)) = uref.reference_name.rsplit_once("::") else {
            return self.can_name_bare(uref, node, module);
        };
        if let Some(scope) = path_scope(qualifier) {
            // `path::parse` names an item of `path`, not of `path::tests`.
            return match module {
                Some(module) => module.name == scope,
                None => module_name(&node.file_path) == Some(scope),
            };
        }
        self.is_relative_module(uref, qualifier, module)
            .is_none_or(|named| named && node.file_path == uref.file_path)
    }

    /// A bare name reaches into an inline module of its own file only from
    /// inside that module or through an import.
    fn can_name_bare(&self, uref: &UnresolvedRef, node: &Node, module: Option<&Node>) -> bool {
        let Some(module) = module else {
            return true;
        };
        if node.file_path != uref.file_path
            || uref.reference_name.contains('.')
            || self.rust_imports.mentions(&uref.file_path, &module.name)
        {
            return true;
        }
        let mut enclosing = self.caller_module(uref);
        for _ in 0..MAX_SCOPE_OWNER_DEPTH {
            match enclosing {
                Some(current) if current.id == module.id => return true,
                Some(current) => enclosing = self.inline_module(current),
                None => return false,
            }
        }
        true
    }

    /// Whether `module`, or the top level of the file for `None`, is the one
    /// that a `self` or `super` path names. `None` for any other path, and for
    /// one that leaves the file.
    fn is_relative_module(
        &self,
        uref: &UnresolvedRef,
        qualifier: &str,
        module: Option<&Node>,
    ) -> Option<bool> {
        let mut named = self.caller_module(uref);
        for segment in qualifier.split("::") {
            match segment {
                "self" => {}
                "super" => named = self.inline_module(named?),
                _ => return None,
            }
        }
        Some(named.map(|named| named.id.as_str()) == module.map(|module| module.id.as_str()))
    }

    fn caller_module(&self, uref: &UnresolvedRef) -> Option<&'a Node> {
        let caller = self.node_id_cache.get(uref.from_node_id.as_str())?;
        self.inline_module(caller)
    }

    /// The nearest `mod name { ... }` around `node`, or `None` at the top level
    /// of its file.
    fn inline_module(&self, node: &Node) -> Option<&'a Node> {
        let mut owner = node.parent_id.as_deref();
        for _ in 0..MAX_SCOPE_OWNER_DEPTH {
            let parent = self.node_id_cache.get(owner?)?;
            if parent.kind == NodeKind::Module {
                return Some(parent);
            }
            owner = parent.parent_id.as_deref();
        }
        None
    }
}
