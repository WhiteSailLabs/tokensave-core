# Review: perf(db): invalidate resolved edges with set-based deletes (#89)

Refs #78

Reviewed at `473b4e3` (3 commits on `main` = `494db58`). All 10 checks pass,
and `cargo test --locked` passes locally (751 lib tests, all integration
suites). Measurements use the product's SQLite build: libsql-ffi 0.10.0,
SQLite 3.47.0, with `SQLITE_ENABLE_STAT4`.

## Summary

The change does what #78 asks for structurally. It deduplicates invalidation
keys, binds them as one JSON parameter and runs one `DELETE` per resolve batch.
The matching rules are unchanged and the tests cover them well. Dropping the
explicit transaction in `473b4e3` removes every transaction-handling risk from
the first revision (#563 collisions, an orphaned `BEGIN`, an ignored
`ROLLBACK`).

The remaining problem is the query plan. With the current indexes, no join
order is fast for every graph shape. Each order has an input that makes the
set-based statement slower than the per-reference loop it replaces, by
seconds per batch. #78's acceptance criterion ("measured latency
before/after", "no speedup is assumed") is therefore not met yet.

I suggest not merging until the plan is robust. The fix needs a schema change,
so it should be tracked in a follow-up issue (see "Resolution plan").

## Findings

### [P1] No join order is safe with the current indexes

`src/db/queries/edges.rs:9` (`DELETE_RESOLVED_EDGES_FOR_KEYS_SQL`)

The statement matches on `(source, kind, line)` and on the target's `name`.
No existing index covers `(source, kind, line)`, so the planner must choose
one of two paths:

- **Caller first** (`idx_edges_source_kind`). `line` is filtered after the
  probe, so a caller with K outgoing edges and K keys visits about K² rows.
  This is the path without `ANALYZE` statistics, which is the normal state of
  a production index: `ANALYZE` only runs in `Database::optimize`
  (`src/db/connection.rs:398`). The author's own review comment reports it:
  32.4 s against 109 ms.
- **Name first** (`idx_nodes_name` → `idx_edges_unique`). Every key visits
  every node with that name. Common names (`new`, `run`, `open`, `get`) make
  this explode. This is the path in the PR description's `EXPLAIN QUERY PLAN`,
  taken from an `ANALYZE`d fixture where each name has only two nodes.

Pinning either order with `CROSS JOIN`, as the review comment on line 9
suggests, moves the problem instead of fixing it. The table below shows one
run of the benchmark described under "How to run it locally", with all data
in memory. It ran on an Apple Silicon Mac with 4 threads, in an arm64 Linux
VM, built with Rust 1.91.1. A native macOS run gave the same plans and
timings within about 15%.

Each run is stopped at 2 s, and runs under 250 ms are the median of 3. Each
cell is the time of the invalidation step alone. The last column adds the
proposed index; the others use the current indexes.

| Graph | `ANALYZE` | PR as is | `CROSS JOIN` caller first | `CROSS JOIN` name first | old per-reference | PR + index `(source, kind, line)` |
|---|---|---|---|---|---|---|
| caller with 5,000 edges, unique names | no | > 2,000 ms | > 2,000 ms | 12 ms | 27 ms | 12 ms |
| caller with 5,000 edges, unique names | yes | 11 ms | > 2,000 ms | 14 ms | 51 ms | 17 ms |
| caller with 5,000 edges, 10 names × 500 nodes | no | > 2,000 ms | > 2,000 ms | > 2,000 ms | 1,326 ms | 13 ms |
| caller with 5,000 edges, 10 names × 500 nodes | yes | > 2,000 ms | > 2,000 ms | > 2,000 ms | 1,063 ms | 9.6 ms |
| 42k edges, 30% of nodes on 20 popular names | no | 210 ms | 220 ms | > 2,000 ms | 1,994 ms | 148 ms |
| 42k edges, 30% of nodes on 20 popular names | yes | > 2,000 ms | 172 ms | > 2,000 ms | 1,495 ms | 148 ms |
| 42k edges, each name on 2 nodes (as in the PR) | no | 211 ms | 220 ms | 181 ms | 258 ms | 187 ms |
| 42k edges, each name on 2 nodes (as in the PR) | yes | 175 ms | 215 ms | 170 ms | 505 ms | 157 ms |

Across all cells, measured against the fastest variant of the same cell, the
worst slowdowns are:

| Variant | Fresh indexes | With `(source, kind, line)` |
|---|---|---|
| PR as is | > 160× | 1.0× |
| `CROSS JOIN` caller first | > 189× | 1.0× |
| `CROSS JOIN` name first | > 11× | 160× |
| old per-reference | 9.5× | 64× |

The plans match the two paths above. Without statistics, the statement
probes `idx_edges_source_kind`. With `ANALYZE`, it takes
`idx_nodes_name` → `idx_edges_unique`. With the extra index, it probes
`(source, kind, line)` in all eight combinations of graph and statistics.
Every variant that completed left exactly the same edges.

The set-based approach itself is sound. With the index, the statement takes
148 ms where the per-reference loop takes 1,375 ms on the same graph, about
9× less. That loop ran in one transaction here. In the real code each
`DELETE` also commits and goes through the libsql async layer, so the gain
there should be larger.

These numbers measure SQLite alone, on synthetic data. They show the plan's
shape, not end-to-end sync time.

### [P2] The index named in the doc comment is not reliably used

`src/db/queries/edges.rs:7`

The comment says the key set "drives the lookup through
`idx_edges_source_kind`". The PR description shows a plan through
`idx_nodes_name` and `idx_edges_unique`. Both are correct for some
statistics, so neither statement holds in general. Once the plan is fixed,
the comment should name the index the statement is built for, and a test
should check it (see "Resolution plan").

### [P2] The statement count is asserted as `>= 1`

`src/db/queries/edges.rs:2385`

With one statement per call, the natural assertion is exactly one
`DbOp::DeleteResolvedEdgesForRefs` execution per non-empty call and none for
an empty one. That assertion is also the evidence for #78's "fewer SQL
executions" criterion. The current check passes even if the per-reference
loop came back. Isolating the recorder (drain before and after under the
test lock) would remove the concurrency caveat that forced `>=`.

### [P2] Doc comments from #77 now describe the old behavior

- `src/profile/ops.rs:260` (`ResolvePhase::Invalidate`): "One `DELETE` runs
  per attempted reference."
- `src/tokensave/indexing.rs:601` (`unique_invalidation_keys`): "one `DELETE`
  runs per reference either way, so the gap between this and the reference
  count is the redundant work set-based invalidation (#78) could remove."

Both arrived with the merge of #88 and should be updated in this PR, since
this PR makes them false.

### [P3] The invalidation key is defined twice

`src/db/queries/edges.rs:26` (`invalidation_keys`) and
`src/tokensave/indexing.rs:605` (`unique_invalidation_keys`) build the same
`(source, line, kind, simple name)` key with different code, twice per batch
while profiling. If one changes, the `resolve.invalidate` rows stop matching
what the `DELETE` did. One function, or a test asserting they agree, would
prevent that.

### [P3] The batch bound in the doc comment is not strict

`src/db/queries/edges.rs:2068–2071`

I agree with the author's review comment. During an incremental pass,
`get_unresolved_refs_at_sites` and `append_missing_site_refs`
(`src/tokensave/indexing.rs:1311–1312`) add same-site references after the
`RESOLVE_BATCH` fetch. One statement can therefore carry more than 25,000
keys. That is harmless for SQLite's limits, but the comment and the PR
description should state the actual bound.

### [P3] Running inside another writer's transaction should be documented

`runs_inside_an_open_transaction_without_beginning_one` pins the new
behavior: if another writer holds an open transaction on the shared
connection, the invalidation joins it and follows its outcome. That is a
reasonable consequence of #563, but it is a contract. The function's doc
comment should state it, so that callers do not assume the deletion is
durable on return.

## Not blocking, noted for #78

- `tests/incremental_resolution_test.rs` is cited six times in core
  (`src/tokensave/indexing.rs:597`, `:1410`, `src/resolution/touched.rs`,
  `src/db/queries/nodes.rs:742`), but the file does not exist in this
  repository. Equivalence between incremental sync and a clean index, which
  #78 asks to check, has no coverage here.
- Cancellation is unchanged (`cancel::check("resolve")` before the call), but
  no test covers it.
- `delete_call_edges_at_sites` still deletes row by row, as the PR states.

## Resolution plan

This is an outline. Details and the implementation will be tracked in a
follow-up issue linked to #78.

1. **Make the probe selective on `(source, kind, line)` regardless of
   statistics.** Of everything tried, only an index on those columns kept the
   statement within 1.1× of the fastest variant in every case above, in both
   runs (9.6–187 ms). Each join order alone hits the 2 s cap in at least one case.
   Replacing `idx_edges_source_kind` with it, rather than adding one, is the
   likely shape, since its `(source, kind)` prefix still serves the existing
   queries. This is a schema change. Per CONTRIBUTING, it needs an explicit
   migration, and the index lists in `begin_bulk_load`, `end_bulk_load`
   (`src/db/connection.rs:558`, `:607`) and the repair path must follow.
   Its write cost on full indexing must be measured.
2. **Guard the plan with a test.** Run `EXPLAIN QUERY PLAN` through libsql,
   with and without `ANALYZE`, on fixtures with a high fan-out caller and with
   popular names. Check that no step scans `edges` or `nodes` and that `edges`
   is probed on all three columns.
3. **Measure on a real corpus with #77.** Compare `resolve.invalidate` and
   `resolve.pass_*` from `TOKENSAVE_PROFILE` between `494db58` and the fixed
   head, on forced full and incremental syncs, with graph equivalence against
   a clean index.

A staged-keys variant was also tried without a schema change. It puts the
keys in a materialized CTE and makes one pass over each caller's edges.
Without an index on the staged keys it was slower: about 1.3 s where the
indexed statement takes 12 ms, and over the 2 s cap on the broad graphs
(over 120×). An indexed temporary
table needs several statements, which brings back the transaction this
revision removed.

Whether #89 lands first with the index change as a follow-up, or waits for
it, is the maintainer's call. Landing it first would ship a path that can be
slower than today's on real repositories.

## Acceptance status against #78

| #78 item | Status at `473b4e3` |
|---|---|
| Fewer SQL executions | Met (one per batch). Assertion should be exact. |
| Deduplicated keys | Met |
| Set-based delete, parameter limit, atomicity | Met |
| `EXPLAIN QUERY PLAN` inspected | Partly. Inspected on one favorable fixture. Both plans degrade on other shapes. |
| Null provenance, overloads, same-line siblings kept | Met, tested |
| Cancellation kept | Met by inspection. No test. |
| Tests for duplicates, multi-call lines, shared names, qualified refs, failure, rollback | Met |
| Measured latency before/after | Not met. Synthetic and favorable only; regressions found. |
| Graph equivalence with a clean index; 10k/100k/1M full and incremental | Not met. Now measurable with #77. |

## How to run it locally

The benchmark is a standalone Rust crate on the `perf/edge-invalidation-plan`
branch of my fork. It is not part of the tokensave-core package.

```sh
git clone -b perf/edge-invalidation-plan https://github.com/paonath/tokensave-core
cd tokensave-core/.review/pr-89/planbench
cargo run --release              # full run: about 30 s on 4 cores
cargo run --release -- --quick   # smoke run: about 7 s (scale 0.25, cap 500 ms)
```

- Requirements: Rust 1.91 or later, and a C compiler for the bundled SQLite.
  The repository's `rust-toolchain.toml` (1.100.1) applies when rustup is
  installed.
- Options: `--cap-ms N` (default 2000), `--threads N` (default: number of
  cores, at most 4), `--scale F` (default 1.0). For absolute timings, use
  `--threads 1`.
- The report is printed as Markdown on stdout. The exit code is 2 if two
  variants that completed left different edges.

### What it does

The crate depends on `libsql-ffi = "=0.10.0"`, the version in `Cargo.lock`,
so SQLite 3.47.0 is compiled with the product's flags, STAT4 included. It:

- builds each graph once inside SQLite, in memory;
- copies the data for each combination of statistics and indexes, with the
  backup API;
- times each variant, stopping runs that pass the cap;
- prints the plan of the PR statement for fresh databases, migrated ones and
  ones missing `idx_edges_unique`;
- checks that every completed variant leaves the same edges (count, sum of
  ids, sum of squared ids).

These checks should become the plan test and the #77 measurements in the
resolution plan.
