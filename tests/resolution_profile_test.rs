//! Resolution phase instrumentation (tokensave-dev/tokensave-core#77).
//!
//! Its own test binary: it switches the process-wide profiler on and sets
//! `TOKENSAVE_FULL_RESOLVE`, so everything runs in one test, in order.

use std::fs;
use std::path::Path;
use std::process::Command;

use tokensave_core::cpu::CpuUsage;
use tokensave_core::profile::{self, Mode, ResolvePhase, SeriesSnapshot, Snapshot};
use tokensave_core::tokensave::TokenSave;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "core.hooksPath=", "-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(root)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run Git");
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

/// A resolved cross-file call (`helper`) and an ambiguous one (`area`).
fn fixture(root: &Path) {
    git(root, &["init", "-q", "-b", "main"]);
    fs::write(root.join(".gitignore"), ".tokensave/\n").expect("ignore state");
    fs::write(
        root.join("a.ts"),
        "export class A { area() { return 1; } }\nexport function helper() { return 0; }\n",
    )
    .expect("a.ts");
    fs::write(
        root.join("b.ts"),
        "export class B { area() { return 2; } }\n",
    )
    .expect("b.ts");
    write_caller(root, 1);
}

fn write_caller(root: &Path, version: u32) {
    fs::write(
        root.join("caller.ts"),
        format!(
            "import {{ helper }} from \"./a\";\n\
             export function caller{version}(x: any) {{ helper(); return x.area(); }}\n"
        ),
    )
    .expect("caller.ts");
}

async fn index(root: &Path) -> TokenSave {
    let ts = TokenSave::init_with_cpu_usage(root, Some(CpuUsage::Low))
        .await
        .expect("initialize project");
    ts.index_all().await.expect("index project");
    ts
}

async fn edge_rows(ts: &TokenSave) -> Vec<String> {
    let mut rows: Vec<String> = ts
        .get_all_edges()
        .await
        .expect("read edges")
        .iter()
        .map(|e| format!("{} {} {} {:?}", e.source, e.target, e.kind.as_str(), e.line))
        .collect();
    rows.sort_unstable();
    rows
}

fn drain() -> Snapshot {
    profile::recorder().expect("profiling enabled").drain()
}

fn series(snapshot: &Snapshot, phase: ResolvePhase) -> SeriesSnapshot {
    snapshot.get(phase.name()).cloned().unwrap_or_default()
}

#[tokio::test]
async fn resolution_phases_are_recorded_per_run_kind_without_changing_the_graph() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    fixture(root);

    // Baseline graph with profiling off.
    assert!(!profile::enabled());
    let baseline = {
        let ts = index(root).await;
        edge_rows(&ts).await
    };
    assert!(!baseline.is_empty());
    fs::remove_dir_all(root.join(".tokensave")).expect("drop the baseline index");

    profile::set_mode(Mode::Light);
    let _ = drain();

    // Full index: in-memory pass, no paging, no node load.
    let ts = index(root).await;
    let snap = drain();
    let pass = series(&snap, ResolvePhase::PassFullIndex);
    assert_eq!(pass.count, 1, "one full-index pass");
    assert!(pass.rows_returned >= 2, "both calls attempted: {pass:?}");
    assert!(
        pass.rows_affected >= 1,
        "the helper call resolves: {pass:?}"
    );
    for phase in [
        ResolvePhase::BuildCaches,
        ResolvePhase::Match,
        ResolvePhase::EdgeInsert,
        ResolvePhase::VariantPropagation,
    ] {
        assert_eq!(series(&snap, phase).count, 1, "{}", phase.name());
    }
    for phase in [
        ResolvePhase::PassIncremental,
        ResolvePhase::PassForcedFull,
        ResolvePhase::NodeLoad,
        ResolvePhase::RefFetch,
    ] {
        assert_eq!(series(&snap, phase).count, 0, "{}", phase.name());
    }
    assert_eq!(
        edge_rows(&ts).await,
        baseline,
        "profiling must not change the graph"
    );

    // Incremental sync: paged, filtered to the touched references.
    write_caller(root, 2);
    ts.sync().await.expect("incremental sync");
    let snap = drain();
    let pass = series(&snap, ResolvePhase::PassIncremental);
    assert_eq!(pass.count, 1, "one incremental pass");
    assert!(
        pass.rows_returned >= 2,
        "the changed caller is attempted: {pass:?}"
    );
    assert_eq!(series(&snap, ResolvePhase::PassForcedFull).count, 0);
    assert!(series(&snap, ResolvePhase::NodeLoad).rows_returned > 0);
    assert!(series(&snap, ResolvePhase::RefFetch).rows_returned >= pass.rows_returned);
    let filter = series(&snap, ResolvePhase::RefFilter);
    assert!(filter.count >= 1);
    assert!(filter.rows_affected <= filter.rows_returned.max(pass.rows_returned));
    let invalidate = series(&snap, ResolvePhase::Invalidate);
    assert!(invalidate.count >= 1);
    assert!(
        invalidate.rows_returned >= 1 && invalidate.rows_returned <= pass.rows_returned,
        "unique keys are bounded by the references: {invalidate:?}"
    );
    for phase in [
        ResolvePhase::Match,
        ResolvePhase::Finalize,
        ResolvePhase::AmbiguityWrite,
        ResolvePhase::EdgeInsert,
    ] {
        assert!(series(&snap, phase).count >= 1, "{}", phase.name());
    }

    // Forced full resolution: every stored reference, no filter.
    std::env::set_var("TOKENSAVE_FULL_RESOLVE", "1");
    write_caller(root, 3);
    let result = ts.sync().await;
    std::env::remove_var("TOKENSAVE_FULL_RESOLVE");
    result.expect("forced full sync");
    let snap = drain();
    let pass = series(&snap, ResolvePhase::PassForcedFull);
    assert_eq!(pass.count, 1, "one forced-full pass");
    assert_eq!(series(&snap, ResolvePhase::PassIncremental).count, 0);
    assert_eq!(
        series(&snap, ResolvePhase::RefFilter).count,
        0,
        "a forced-full pass does not narrow"
    );
    assert_eq!(
        series(&snap, ResolvePhase::RefFetch).rows_returned,
        pass.rows_returned,
        "a forced-full pass attempts every stored reference"
    );

    profile::set_mode(Mode::Off);
}
