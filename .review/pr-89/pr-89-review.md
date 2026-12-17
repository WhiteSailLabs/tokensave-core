# Review: perf(db): invalidate resolved edges with set-based deletes (#89)

Refs #78

Reviewed at `473b4e3` (3 commits on `main` = `494db58`). All 10 checks pass.
Product SQLite is 3.47.0, the libsql-ffi 0.10.0 bundle.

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
suggests, moves the problem instead of fixing it. Measured with the bundled
SQLite 3.47.0: one high fan-out caller (5,000 edges on distinct lines), 5,000
keys, one statement, median of 3, invalidation step only.

| Target names | `ANALYZE` | PR as is | `CROSS JOIN` caller first | `CROSS JOIN` name first | + index `(source, kind, line)` |
|---|---|---|---|---|---|
| unique | no | 12,604 ms | 10,235 ms | 26 ms | 35 ms |
| unique | yes | 31 ms | 10,434 ms | 20 ms | 24 ms |
| 10 names × 500 nodes | no | 10,136 ms | 9,643 ms | 4,482 ms | 21 ms |
| 10 names × 500 nodes | yes | 5,734 ms | 10,795 ms | 4,397 ms | 22 ms |

On a broader synthetic graph (120k edges, about 24 edges per caller, 30% of
nodes sharing 20 popular names, `ANALYZE`d), the statement as is takes
12,844 ms for 120k keys in 25k batches. The old per-reference `DELETE`, run
in one transaction, takes 7,450 ms on the same data.

These are SQLite-only measurements on synthetic data, without the libsql
async layer. They show the plan's shape, not end-to-end sync time.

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
   statistics.** Of everything tried, only an index on those columns was fast
   in every case above: 21–35 ms, against 4–13 s for each join order alone.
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

Without a schema change, a staged-keys variant (keys in a materialized CTE,
one pass over each caller's edges) was also tried. Without an index on the
staged keys it was slower (136 s on the broad graph). An indexed temporary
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

## Reproduction

The SQLite measurements above come from small C harnesses linked against the
`libsql-ffi 0.10.0` bundled `sqlite3.c`, on synthetic schemas restricted to
the `nodes` and `edges` columns the statement uses. Scripts are available on
request. They should be replaced by the plan test and the #77 measurements
in the resolution plan.
