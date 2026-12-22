use tokensave_core::extraction::{LanguageExtractor, VueExtractor};
use tokensave_core::resolution::ReferenceResolver;
use tokensave_core::types::{EdgeKind, NodeKind};

#[test]
fn options_are_component_members_with_local_calls() {
    let source = r#"<script>
export default {
    props: ['title'],
    data() { return { opened: false } },
    computed: { label() { return this.title.toUpperCase() } },
    methods: {
        open() { this.opened = true; this.track() },
        track() {},
    }
}
</script>"#;
    let result = VueExtractor.extract("Demo.vue", source);
    let member = |name: &str| {
        result
            .nodes
            .iter()
            .find(|n| n.name == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    for name in ["title", "opened", "label", "open", "track"] {
        let node = member(name);
        assert_eq!(node.parent_id.as_ref(), Some(&member("Demo").id));
        assert_eq!(node.qualified_name, format!("Demo.vue::Demo::{name}"));
        assert!(result.edges.iter().any(|e| e.kind == EdgeKind::Contains
            && e.source == member("Demo").id
            && e.target == node.id));
    }
    assert_eq!(member("title").kind, NodeKind::Field);
    assert_eq!(member("open").start_line, 6);
    assert!(result.edges.iter().any(|e| e.kind == EdgeKind::Calls
        && e.source == member("open").id
        && e.target == member("track").id));
}

#[test]
fn typed_options_skip_unrelated_objects() {
    let source = r#"<script lang="ts">
const other = { methods: { unrelated() {} } };
export default defineComponent({
    props: { name: String },
    computed: { total: { get() { return 1 }, set(v: number) {} } },
    watch: { nameChanged: { handler(value: string) {} } },
    methods: { reset: async function() { await load() }, ...other.methods },
})
</script>"#;
    let result = VueExtractor.extract("Example.vue", source);
    let reset = result
        .nodes
        .iter()
        .find(|node| node.name == "reset")
        .unwrap();
    assert!(reset.is_async);
    assert_eq!(reset.signature.as_deref(), Some("reset: async function()"));
    for name in ["name", "total", "nameChanged", "reset"] {
        assert_eq!(
            result.nodes.iter().filter(|node| node.name == name).count(),
            1,
            "{name}"
        );
    }
    assert!(!result.nodes.iter().any(|node| node.name == "unrelated"));
}

#[test]
fn only_static_members_and_local_receivers_are_linked() {
    let source = r#"<script>
export default {
  data: () => ({ visible: true, nested: { ignored: 1 } }),
  methods: {
    ...external,
    [dynamic]() {},
    invalid: { get() {} },
    run: function () { other.track(); this.track(); this.external() },
    track() {}
  },
  watch: { 'form.name': { handler() { this.track() } } },
  computed: { ready: { get() { this.track(); return true } } }
}
</script>"#;
    let result = VueExtractor.extract("src/Demo.vue", source);
    assert!(result.nodes.iter().any(|node| node.name == "visible"));
    for name in ["ignored", "dynamic", "invalid", "external"] {
        assert!(!result.nodes.iter().any(|node| node.name == name), "{name}");
    }
    let track = result.nodes.iter().find(|n| n.name == "track").unwrap();
    for name in ["run", "form.name", "ready"] {
        let caller = result.nodes.iter().find(|n| n.name == name).unwrap();
        assert_eq!(
            result
                .edges
                .iter()
                .filter(|e| e.source == caller.id
                    && e.target == track.id
                    && e.kind == EdgeKind::Calls)
                .count(),
            1
        );
    }
    for name in ["other.track", "this.external"] {
        assert!(result
            .unresolved_refs
            .iter()
            .any(|r| r.reference_name == name));
    }
    assert!(!result
        .unresolved_refs
        .iter()
        .any(|r| r.reference_name == "this.track"));
}

fn calls_for(options: &str) -> (Vec<(String, String)>, usize) {
    let source = format!("<script>export default {{ {options} }}</script>");
    let graph = VueExtractor.extract("Demo.vue", &source);
    let resolver = ReferenceResolver::from_nodes(&graph.nodes);
    let resolved = resolver.resolve_all(&graph.unresolved_refs);
    let resolved_edges = resolver.create_edges(&resolved.resolved);
    let name = |id: &str| {
        graph
            .nodes
            .iter()
            .find(|n| n.id == id)
            .expect("edge endpoint")
            .name
            .clone()
    };
    let calls = graph
        .edges
        .iter()
        .chain(&resolved_edges)
        .filter(|e| e.kind == EdgeKind::Calls)
        .map(|e| (name(&e.source), name(&e.target)))
        .collect();
    let pending = graph
        .unresolved_refs
        .iter()
        .filter(|r| r.reference_name == "this.track")
        .count();
    (calls, pending)
}

#[test]
fn this_follows_lexical_arrows_but_not_nested_functions() {
    let (calls, pending) = calls_for("methods: { run(other) { function invoke() { this.track() } invoke.call(other); queue(() => this.track()) }, track() {}, detached: () => this.track() }");
    assert_eq!(calls, [("run".to_owned(), "track".to_owned())]);
    assert_eq!(pending, 2);
}

#[test]
fn same_line_computed_and_watcher_have_distinct_endpoints() {
    let graph = VueExtractor.extract("Demo.vue", "<script>export default { computed: { total() { return this.count() } }, watch: { total() { this.refresh() } }, methods: { count() {}, refresh() {} } }</script>");
    let totals: Vec<_> = graph.nodes.iter().filter(|n| n.name == "total").collect();
    assert_eq!(totals.len(), 2);
    assert_ne!(totals[0].id, totals[1].id);
    for (node, target) in totals.iter().zip(["count", "refresh"]) {
        let callee = graph
            .nodes
            .iter()
            .find(|n| n.name == target)
            .expect("method");
        assert!(graph
            .edges
            .iter()
            .any(|e| e.kind == EdgeKind::Calls && e.source == node.id && e.target == callee.id));
    }
}

#[test]
fn watch_arrays_index_only_inline_callbacks_and_handlers() {
    let (calls, _) = calls_for("watch: { total: [function () { this.refresh() }, { handler() { this.reset() }, extra() { this.refresh() } }, 'reset', ...others] }, methods: { refresh() {}, reset() {} }");
    assert_eq!(
        calls,
        [
            ("total".to_owned(), "refresh".to_owned()),
            ("total".to_owned(), "reset".to_owned())
        ]
    );
}

#[test]
fn watch_callbacks_are_not_resolved_as_instance_methods() {
    let (calls, _) = calls_for(
        "data() { return { total: 0 } }, methods: { run() { this.total() } }, watch: { total() {} }",
    );
    assert!(calls.is_empty(), "{calls:?}");
}

#[test]
fn nested_property_calls_do_not_match_dotted_method_names() {
    let (calls, _) = calls_for(
        "data() { return { service: { save() {} } } },
         methods: {
             run() { this.service.save(); this.track().save() },
             'service.save'() {},
             track() {}
         }",
    );
    assert_eq!(calls, [("run".to_owned(), "track".to_owned())]);
}

#[test]
fn comments_do_not_hide_returned_data_fields() {
    let source = "<script>export default {
        data() { return /* initial state */ (/* properties */ { opened: false }) }
    }</script>";
    let graph = VueExtractor.extract("Demo.vue", source);
    assert!(graph.nodes.iter().any(|node| node.name == "opened"));
}

#[test]
fn normal_resolution_can_target_a_class_inside_the_vue_script() {
    let source = "<script>
        class Service { collectMetrics() {} }
        export default {
            methods: { run(other) { other.collectMetrics() }, collectMetrics() {} }
        }
    </script>";
    let graph = VueExtractor.extract("Demo.vue", source);
    let resolver = ReferenceResolver::from_nodes(&graph.nodes);
    let resolved = resolver.resolve_all(&graph.unresolved_refs);
    let [reference] = resolved.resolved.as_slice() else {
        panic!(
            "expected exactly one resolved call, got {:?}",
            resolved.resolved
        );
    };
    let method = graph
        .nodes
        .iter()
        .find(|node| node.qualified_name == "Demo.vue::Service::collectMetrics")
        .expect("inline class method");
    assert_eq!(reference.original.reference_name, "other.collectMetrics");
    assert_eq!(reference.target_node_id, method.id);
}

#[test]
fn literal_brackets_link_quoted_methods_only_on_the_component() {
    let (calls, _) = calls_for(
        "methods: {
             run(other, key) {
                 this['save-draft']();
                 other['save-draft']();
                 this[key]();
             },
             'save-draft'() {}
         }",
    );
    assert_eq!(calls, [("run".to_owned(), "save-draft".to_owned())]);
}

#[test]
fn nested_computed_names_use_the_enclosing_receiver() {
    let (calls, _) = calls_for(
        "methods: {
             objectMethod() { return { [this.makeKey()]() { this.foreign() } } },
             classMethod() {
                 return class {
                     [this.makeKey()]() { this.foreign() }
                     [this.makeFieldKey()] = this.foreign();
                     static value = this.foreign();
                     static { this.foreign() }
                 }
             },
             makeKey() { return 'key' },
             makeFieldKey() { return 'fieldKey' },
             foreign() {}
         }",
    );
    assert_eq!(
        calls,
        [
            ("objectMethod".to_owned(), "makeKey".to_owned()),
            ("classMethod".to_owned(), "makeKey".to_owned()),
            ("classMethod".to_owned(), "makeFieldKey".to_owned()),
        ]
    );
}

#[test]
fn typed_wrappers_preserve_literal_options() {
    for expression in [
        "{ props: ['title'] } satisfies ComponentOptions",
        "(defineComponent(({ props: ['title'] } as const)))",
    ] {
        let source = format!(r#"<script lang="ts">export default {expression}</script>"#);
        let graph = VueExtractor.extract("Demo.vue", &source);
        let component = graph
            .nodes
            .iter()
            .find(|node| node.name == "Demo")
            .expect("component node");
        assert!(
            graph.nodes.iter().any(|node| node.name == "title"
                && node.kind == NodeKind::Field
                && node.parent_id.as_ref() == Some(&component.id)),
            "{expression}"
        );
    }
}
