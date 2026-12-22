//! An incremental sync must leave the same edges as a full index when a
//! declaration in another file changes what an unchanged reference binds to.

use std::collections::BTreeSet;
use std::path::Path;

use tokensave_core::tokensave::TokenSave;

/// Every edge as "source -kind-> target @line, resolver, also_direct".
async fn edges(index: &TokenSave) -> BTreeSet<String> {
    let mut rows = index
        .db()
        .conn()
        .query(
            "SELECT s.qualified_name || ' -' || e.kind || '-> ' || t.kind || ' '
                    || t.qualified_name || '@' || t.start_line || ' @' || COALESCE(e.line, -1)
                    || ' by ' || COALESCE(e.resolved_by, 'none') || ' ' || e.also_direct
             FROM edges e JOIN nodes s ON s.id = e.source JOIN nodes t ON t.id = e.target",
            (),
        )
        .await
        .unwrap();
    let mut edges = BTreeSet::new();
    while let Some(row) = rows.next().await.unwrap() {
        edges.insert(row.get::<String>(0).unwrap());
    }
    edges
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (path, source) in files {
        std::fs::write(root.join(path), source).unwrap();
    }
}

fn has_edge(edges: &BTreeSet<String>, source: &str, target: &str) -> bool {
    edges
        .iter()
        .any(|edge| edge.contains(source) && edge.contains(target))
}

/// Indexes `before`, applies `change`, syncs, and compares the result with a
/// full index. Returns the edges before and after the change.
async fn sync_matches_full_index(
    before: &[(&str, &str)],
    change: &[(&str, &str)],
) -> (BTreeSet<String>, BTreeSet<String>) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), before);
    let index = TokenSave::init(dir.path()).await.unwrap();
    index.index_all().await.unwrap();
    let old = edges(&index).await;
    write(dir.path(), change);
    index.sync().await.unwrap();
    let synced = edges(&index).await;
    index.index_all().await.unwrap();
    assert_eq!(synced, edges(&index).await);
    (old, synced)
}

#[tokio::test]
async fn csharp_constructor_call_follows_its_type() {
    let caller = (
        "Caller.cs",
        "class Caller {\n  void Make() { var x = new Widget(); }\n}\n",
    );
    let widget = ("Widget.cs", "class Widget { }\n");

    // The target moves within its file: the edge must come back.
    let (old, synced) = sync_matches_full_index(
        &[caller, widget],
        &[("Widget.cs", "\n\nclass Widget { }\n")],
    )
    .await;
    assert!(
        has_edge(&old, "Make", "class Widget.cs::Widget"),
        "{old:#?}"
    );
    assert!(has_edge(&synced, "Make", "class Widget.cs::Widget"));

    // A second type with that name makes the call ambiguous: the edge must go.
    let (_, synced) = sync_matches_full_index(
        &[caller, widget],
        &[("Other.cs", "namespace N { class Widget { } }\n")],
    )
    .await;
    assert!(
        !has_edge(&synced, "Make", "Widget.cs::Widget"),
        "{synced:#?}"
    );
}

#[tokio::test]
async fn csharp_typed_call_is_removed_when_its_receiver_is_ambiguous() {
    let (old, _) = sync_matches_full_index(
        &[
            (
                "Caller.cs",
                "class Caller {\n  void Use(Widget w) { w.Refresh(); }\n}\n",
            ),
            ("Widget.cs", "class Widget { public void Refresh() { } }\n"),
        ],
        &[(
            "Other.cs",
            "namespace N { class Widget { public void Refresh() { } } }\n",
        )],
    )
    .await;
    assert!(has_edge(&old, "Use", "Widget::Refresh"), "{old:#?}");
    assert!(!old.iter().any(|edge| edge.contains("Refresh")
        && edge.contains("-calls->")
        && edge.contains("by none")));
}

#[tokio::test]
async fn csharp_interface_base_is_removed_when_ambiguous() {
    let (old, _) = sync_matches_full_index(
        &[
            ("Impl.cs", "class Impl : Shape { }\n"),
            ("Shape.cs", "interface Shape { }\n"),
        ],
        &[("Other.cs", "namespace N { interface Shape { } }\n")],
    )
    .await;
    assert!(has_edge(&old, "Impl -implements->", "Shape"), "{old:#?}");
}

#[tokio::test]
async fn swift_typed_call_follows_its_receiver() {
    let (old, _) = sync_matches_full_index(
        &[
            (
                "Caller.swift",
                "class Caller {\n  func use(w: Widget) { w.refresh() }\n}\n",
            ),
            ("Widget.swift", "class Widget {\n  func refresh() { }\n}\n"),
        ],
        &[("Other.swift", "struct Widget {\n  func refresh() { }\n}\n")],
    )
    .await;
    assert!(has_edge(&old, "use", "Widget::refresh"), "{old:#?}");
}

#[tokio::test]
async fn full_index_records_a_direct_edge_that_is_also_resolved() {
    let go = "package a\n\ntype Box struct{}\n\nfunc (b *Box) Open() {}\n";
    let (old, _) = sync_matches_full_index(
        &[("box.go", go)],
        &[("box.go", &go.replace("package a\n", "package a\n\n"))],
    )
    .await;
    assert!(
        old.iter()
            .any(|edge| edge.contains("-receives->") && edge.ends_with(" 1")),
        "{old:#?}"
    );
}

/// Extraction keeps only the last segment of a receiver type, so a framework
/// type can bind to a project type with the same name. A rename must not treat
/// that call as certain.
#[tokio::test]
async fn typed_receiver_calls_stay_heuristic_for_rename() {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        &[
            (
                "Timer.cs",
                "class Timer {\n  public void Dispose() { }\n}\n",
            ),
            (
                "Caller.cs",
                "class Caller {\n  void Stop(System.Threading.Timer t) { t.Dispose(); }\n}\n",
            ),
            ("Widget.swift", "class Widget {\n  func refresh() { }\n}\n"),
            (
                "Caller.swift",
                "class SwiftCaller {\n  func use(w: Kit.Widget) { w.refresh() }\n}\n",
            ),
        ],
    );
    let index = TokenSave::init(dir.path()).await.unwrap();
    index.index_all().await.unwrap();
    for name in ["Dispose", "refresh"] {
        let nodes = index.get_all_nodes().await.unwrap();
        let target = nodes.iter().find(|node| node.name == name).unwrap();
        for edge in index.get_incoming_edges(&target.id).await.unwrap() {
            if let Some(resolver) = edge.resolved_by {
                assert!(!resolver.is_exact(), "{name}: {resolver:?}");
            }
        }
    }
}
