# Analysis — tokensave-core Issue #78 / PR #89 (rev. 2, head `473b4e3`)

**Set-based invalidation of resolver-written edges**

> Revision 2 (17 Dec 2026) supersedes the analysis of head `ca08d76`. The PR now has three commits on top of `main`; the latest one removes chunking and the explicit transaction.

| Item | Value |
|---|---|
| Issue | [#78 — perf: replace per-reference edge deletion with set-based invalidation](https://github.com/tokensave-dev/tokensave-core/issues/78) (open, `P1-high`, `database`, `enhancement`, `performance`) |
| PR | [#89 — perf(db): invalidate resolved edges with set-based deletes](https://github.com/tokensave-dev/tokensave-core/pull/89) (open, `Refs #78`, author atontini) |
| Base | `main` = `494db58` (includes PR #88 = issue #77 instrumentation) |
| PR head | `473b4e3` |
| Diff vs base | `src/db/queries/edges.rs` (+364/−23 net), `src/profile/ops.rs` (+2) |
| Product SQLite | 3.47.0 (libsql-ffi 0.10.0 bundle) |
| Related | [#77](https://github.com/tokensave-dev/tokensave-core/issues/77) instrumentation (merged via #88), #81 atomic bulk replacement (depends on #78), #563 shared-connection transactions, [tokensave-cli#630](https://github.com/tokensave-dev/tokensave-cli/issues/630) |

### Commit history of the PR
| Commit | Date | Content |
|---|---|---|
| `ca08d76` | 16 Dec | Set-based DELETE: dedup keys, JSON array param, ≤1,000 keys/statement, explicit `BEGIN/COMMIT/ROLLBACK`, new `DbOp`, 6 tests |
| `437d6c8` | 16 Dec 21:40 | Merge of `main` (PR #88 / #77): `delete_resolved_edges_for_refs_counted` returns deleted-row count for the `resolve.invalidate` span |
| `473b4e3` | 17 Dec 06:30 | **One DELETE per call, no transaction.** Chunking constant removed; atomicity now relies on single-statement atomicity; new test running inside an already-open transaction |

---

## 1. Background

- `nodes` — symbols with simple `name`; `edges` — `source → target`, `kind`, `line`, `resolved_by`; `unresolved_refs` — references the resolver turns into edges.
- `resolved_by` non-null = resolver-written (may be invalidated); null = extractor-written or legacy (must never be invalidated).
- tokensave-cli#630: incremental sync left stale edges for references in untouched files. Fix (cli#943): before re-resolving, delete resolver-written edges at each site `(caller, line, kind, simple name)`. Its cost was flagged then; #78 is the follow-up.
- Audit "Astra", finding S01 (core `18263d3`, 214 files, 10,913 nodes, 28,546 edges, 121,648 refs): source-derived execution counts, latency unmeasured.

## 2. The problem (Issue #78)

`delete_resolved_edges_for_refs`, called once per resolve batch from `resolve_all_streamed`, ran one prepared DELETE per attempted reference: 121,648 executions on a forced full sync, 557 on an incremental sync, up to 25,000 per batch (`RESOLVE_BATCH`). No dedup, no atomicity, not profiled.

Tasks: (1) use #77 timings/counters and `EXPLAIN QUERY PLAN`; (2) dedup keys; (3) set-based delete respecting parameter limits and atomicity; (4) preserve null provenance, qualified/overloaded targets, same-line siblings, cancellation; (5) tests for duplicates, multi-call lines, shared names, qualified refs, failures, rollback; (6) compare with clean indexing, benchmark full/incremental at 10k/100k/1M.
Acceptance: fewer SQL executions, measured latency before/after, zero graph-correctness change, no assumed speedup.

## 3. The solution at head `473b4e3`

```rust
let keys = invalidation_keys(refs);            // (source, line, kind, simple_ref_name) sorted + dedup
if keys.is_empty() { return Ok(0); }
let json = /* [[source, line, kind, name], …] — the whole batch */;
let _write_guard = self.lock_writes().await;
self.profiled_execute(DbOp::DeleteResolvedEdgesForRefs, DELETE_RESOLVED_EDGES_FOR_KEYS_SQL, params![json])
```
```sql
DELETE FROM edges WHERE id IN (
  SELECT e.id FROM json_each(?1) AS k
  JOIN edges AS e ON e.source = json_extract(k.value,'$[0]') AND e.kind = json_extract(k.value,'$[2]') AND e.line = json_extract(k.value,'$[1]')
  JOIN nodes AS n ON n.id = e.target AND n.name = json_extract(k.value,'$[3]')
  WHERE e.resolved_by IS NOT NULL)
```
- **Statements:** exactly 1 per call, so 1 per resolve batch (121,648 → 5 on the audit corpus).
- **Parameter limit:** one bound parameter; batch size is bounded by the caller (`RESOLVE_BATCH = 25,000`).
- **Atomicity:** a single SQLite statement is atomic (statement journal), so a failure part-way leaves every edge in place. No `BEGIN`.
- **Why no transaction (#563):** other writers on the shared connection open transactions without the write lock; an explicit `BEGIN` here could collide with theirs, stay open if the future is dropped, or outlive a failed `COMMIT`. Inside someone else's open transaction the DELETE now simply joins it and follows its outcome.
- **Profiling:** `DbOp::DeleteResolvedEdgesForRefs` per statement; `_counted` returns deleted rows for the `resolve.invalidate` span (#77).

### Tests (`mod invalidation_tests`, 7)
| Test | Covers |
|---|---|
| `keys_are_deduplicated_by_site_kind_and_leaf` | dedup, qualified/receiver-prefixed names, columns |
| `deletes_every_resolved_edge_of_a_key_and_nothing_else` | overloads cleared; other line/kind/caller/case/sibling and null provenance kept |
| `null_provenance_edges_survive_a_matching_key` | extractor/legacy edges |
| `empty_and_unmatched_refs_change_nothing` | no-op inputs |
| `batched_deletion_matches_per_reference_deletion` | 1,250 lines with duplicates; equality with the per-reference oracle |
| `a_failure_part_way_rolls_back_the_whole_call` | trigger failure on a later key restores earlier deletions |
| `runs_inside_an_open_transaction_without_beginning_one` | no own `BEGIN`; follows the outer transaction's rollback |

## 4. What `473b4e3` fixes from the previous review

| Earlier finding | Status |
|---|---|
| `ROLLBACK` errors swallowed (`let _ =`) | ✅ resolved — no explicit transaction |
| `BEGIN` failing inside an open transaction / collision with #563 writers | ✅ resolved and tested |
| Transaction left open on dropped future or failed `COMMIT` | ✅ resolved |
| Chunk-boundary tests (999/1,000/1,001) | ➖ no longer applicable |
| Deferred `BEGIN` → `SQLITE_BUSY` on lock upgrade | ✅ no longer applicable |

## 5. Findings still open at `473b4e3`

### 5.1 Query plan pathology — **blocking** (unchanged query)
Measured with the product's SQLite 3.47.0 on synthetic data (120k edges, 120k keys, only the invalidation step, median of 3):

| Dataset | PR query, 1 statement per 25k batch | Same with `CROSS JOIN` | Old per-ref DELETE (1 tx) |
|---|---|---|---|
| skewed names (30% of nodes share 20 popular names: realistic) | **12,844 ms** | **1,495 ms** | 7,450 ms |
| pairs (each name shared by 2 nodes: the PR's own benchmark) | ~830 ms (1k chunks) | ~1,230 ms (1k chunks) | 967 ms |

With popular names the planner chooses `idx_nodes_name → idx_edges_unique` and iterates every node bearing the name for every key: the set-based query becomes **slower than the old per-reference loop**. The PR's benchmark cannot show this because each name is shared by only two nodes.
**Fix:** `CROSS JOIN` to pin `json_each → edges(source, kind[, line]) → nodes(PK)`, no schema change, no `INDEXED BY` (which errors when an index is missing, e.g. after an interrupted bulk load). Optional follow-up: replace `idx_edges_source_kind` with `(source, kind, line)` (~0.8 s).

### 5.2 Index documentation inconsistency — unchanged
`DELETE_RESOLVED_EDGES_FOR_KEYS_SQL` doc says the lookup runs "through `idx_edges_source_kind`"; the PR description's plan shows `idx_nodes_name` + `idx_edges_unique`. Both happen depending on statistics. Resolved by 5.1 plus a doc comment that states the pinned join order and why, plus a plan test (§6).

### 5.3 Stale docs from the #77 merge — unchanged
- `src/profile/ops.rs:260` (`ResolvePhase::Invalidate`): "One `DELETE` runs per attempted reference" — now one per batch.
- `src/tokensave/indexing.rs` `unique_invalidation_keys`: "one `DELETE` runs per reference either way… the redundant work #78 could remove" — now removed work.

### 5.4 Duplicate key definition — unchanged
`invalidation_keys` (edges.rs) and `unique_invalidation_keys` (indexing.rs) compute the same key twice per batch with different code. Unify or assert equality.

### 5.5 Weaker profiling assertion
`batched_deletion_matches_per_reference_deletion` now asserts only `series.count >= 1`. With exactly one statement per call, the natural assertion is **== 1 per call** (with an isolated recorder), which also proves the "fewer SQL executions" acceptance criterion.

### 5.6 New behavioural notes from `473b4e3`
1. **Joining a foreign transaction:** if another writer has an open transaction on the shared connection, the invalidation becomes part of it; if that writer rolls back, the invalidation is undone while resolution continues. The new test pins that behaviour; it should be documented as intended at the caller level (the subsequent edge inserts follow the same rules).
2. **Statement size:** 25k keys ≈ 0.9 MB of JSON on synthetic ids, a few MB with real ids — well within SQLite limits but one long, non-interruptible statement (~1.5 s worst case with the fix, ~13 s without).
3. **Batch bound is not strict:** incremental passes append same-site sibling references (`append_missing_site_refs`), so a batch can exceed `RESOLVE_BATCH`. Harmless, but the doc's "callers bound the batch size" is approximate.
4. Cancellation unchanged: `cancel::check("resolve")` before the call; nothing inside it.

### 5.7 Pre-existing / out of scope
- `tests/incremental_resolution_test.rs` is cited in 6 places in core but does not exist there: incremental == full equivalence is uncovered in core.
- `delete_call_edges_at_sites` (GDScript path) still row-by-row, untransacted.
- Delete and re-insert are still not atomic together (#81).

## 6. Acceptance coverage at `473b4e3`

| #78 requirement | Status |
|---|---|
| Fewer SQL executions | ✅ 1 per batch (assertion should be exact) |
| Dedup | ✅ |
| Set-based, parameter limit, atomicity | ✅ (single statement) |
| `EXPLAIN QUERY PLAN` inspected | ⚠️ inspected on PR-like data only; pathological on realistic data (5.1) |
| Preserve null provenance / overloads / siblings | ✅ tests |
| Preserve cancellation | ✅ by inspection; ➕ test missing |
| Tests: duplicates, multi-call, shared names, qualified, failure, rollback | ✅ |
| Measured latency before/after | ⚠️ synthetic, favourable distribution only |
| 1M benchmark; real corpus; graph equivalence vs clean index | ❌ (now measurable with #77 spans) |

## 7. Verdict

`473b4e3` is a clear improvement in robustness: it removes every transaction-handling risk raised in the first review and is simpler. It does **not** address the query-plan pathology, which on realistic name distributions makes the new path slower than the old one — so #78's "measured gain, no assumed speedup" criterion is not met yet. Before merge: `CROSS JOIN` + corrected doc comment + plan test, exact statement-count assertion, fix the two stale #77 doc comments, unify the key function; then measure on a real corpus with `TOKENSAVE_PROFILE` (`resolve.invalidate`, `resolve.pass_*`) against `494db58`.
