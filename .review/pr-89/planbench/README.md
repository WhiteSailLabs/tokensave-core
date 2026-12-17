# planbench

Query-plan benchmark for set-based invalidation of resolver-written edges
(tokensave-core #78, PR #89). It replaces the Python and C scripts in
`../planlab/`, which are kept only for reference.

```sh
cargo run --release              # full run
cargo run --release -- --quick   # smoke run: scale 0.25, cap 500 ms
cargo run --release -- --cap-ms 5000 --threads 1 --scale 2
```

The report is Markdown on stdout. The exit code is 2 if two variants that
completed left different edges.

## What it measures

- **SQLite build:** `libsql-ffi = "=0.10.0"`, the version in tokensave-core's
  `Cargo.lock`. It compiles SQLite 3.47.0 with the product's flags,
  including `SQLITE_ENABLE_STAT4`, which changes plans after `ANALYZE`.
- **Shapes:**
  - broad graph with 30% of nodes sharing 20 popular names;
  - broad graph where each name is shared by 2 nodes (the PR's own
    benchmark);
  - one caller with 5,000 edges on distinct lines, unique target names;
  - the same caller with 10 popular target names.
- **Cells:** each shape runs with and without `ANALYZE`, on fresh indexes and
  with the proposed index on `edges(source, kind, line)`. The plan of the PR
  statement is also printed for migrated databases and for a database
  missing `idx_edges_unique`.
- **Variants:**
  - the PR's statement as of `473b4e3`;
  - the same statement with `CROSS JOIN`, caller first;
  - the same statement with `CROSS JOIN`, name first;
  - the old per-reference `DELETE`;
  - a staged-keys CTE.
- **Check:** every variant that completes must leave the same edges, compared
  by count, sum of ids and sum of squared ids.

## Why it is fast

| Before (`planlab`) | Now |
|---|---|
| Pathological queries ran to completion, 3 times (10 s × 3) | A progress handler stops a run at the cap (`> cap ⏱`). Fast runs take the median of 3, slow runs are measured once. |
| Data inserted row by row from Python, written to disk | Generated inside SQLite with recursive CTEs, in memory, once per shape. Each cell is a backup-API copy. |
| One process per query, JSON passed through files | One process. Keys are bound as parameters. |
| Sequential | Shapes run in parallel, one thread per shape. |
| Harness compiled without STAT4, `plan.py` on the system SQLite | Same SQLite build and flags as the product. |

The broad graph uses 40k edges, not 120k. Plan pathologies scale with nodes
per name and edges per caller, not with the number of keys, so the ratios
are unchanged at a third of the cost.

Reference times (full run / `--quick`):

| Machine | Full | `--quick` |
|---|---|---|
| Apple Silicon Mac, native macOS, 4 threads | 28.1 s | 6.8 s |
| Apple Silicon Mac, arm64 Linux VM, Rust 1.91.1, 4 threads | 27.9 s | 6.7 s |
| x86_64 cloud VM, 2 threads | 59.5 s | 15 s |

Before, the same measurements took 10–15 minutes.

Requires Rust 1.91 or later and a C compiler. `last-run.md` holds the latest
full report.

## Limits

- Only SQLite is measured, without the libsql async layer. The per-reference
  variant runs in one transaction, so it understates the real per-statement
  autocommit cost.
- With `--threads > 1`, shapes share the CPU. Ratios within a cell stay
  comparable. Use `--threads 1` for absolute timings.
