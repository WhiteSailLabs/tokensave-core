use tokensave_core::extraction::{LanguageExtractor, VueExtractor};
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
