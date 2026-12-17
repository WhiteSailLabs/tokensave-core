# planbench — SQLite 3.47.0 (libsql-ffi 0.10.0)

cap 2000 ms per run · scale 1 · 4 thread(s)

## broad / skewed names

20000 nodes, 42000 edges · 41963 keys in 2 statement(s) · built in 134 ms

| ANALYZE | index | PR 473b4e3 | CROSS caller first | CROSS name first | old per-reference | staged CTE | deleted | same edges |
|---|---|---|---|---|---|---|---|---|
| no | fresh | 210 ms | 220 ms | > 2000 ms ⏱ | 1994 ms | > 2000 ms ⏱ | 40065 | yes |
| no | + (source, kind, line) | 148 ms | 148 ms | > 2000 ms ⏱ | 1375 ms | > 2000 ms ⏱ | 40065 | yes |
| yes | fresh | > 2000 ms ⏱ | 172 ms | > 2000 ms ⏱ | 1495 ms | > 2000 ms ⏱ | 40065 | yes |
| yes | + (source, kind, line) | 148 ms | 147 ms | 1877 ms | 1271 ms | > 2000 ms ⏱ | 40065 | yes |

Plan of the PR statement:

- ANALYZE no, fresh: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE no, + (source, kind, line): keys → e: idx_edges_source_kind_line (source=? AND kind=? AND line=?) → n: pk
- ANALYZE no, migrated: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE no, no idx_edges_unique: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE yes, fresh: keys → n: idx_nodes_name (name=?) → e: idx_edges_unique (source=? AND target=? AND kind=?)
- ANALYZE yes, + (source, kind, line): keys → e: idx_edges_source_kind_line (source=? AND kind=? AND line=?) → n: pk
- ANALYZE yes, migrated: keys → n: idx_nodes_name (name=?) → e: idx_edges_unique (source=? AND target=? AND kind=?)
- ANALYZE yes, no idx_edges_unique: keys → n: idx_nodes_name (name=?) → e: idx_edges_target_kind (target=? AND kind=?)

## broad / names shared by 2 nodes

20000 nodes, 42000 edges · 42000 keys in 2 statement(s) · built in 131 ms

| ANALYZE | index | PR 473b4e3 | CROSS caller first | CROSS name first | old per-reference | staged CTE | deleted | same edges |
|---|---|---|---|---|---|---|---|---|
| no | fresh | 211 ms | 220 ms | 181 ms | 258 ms | > 2000 ms ⏱ | 40065 | yes |
| no | + (source, kind, line) | 187 ms | 179 ms | 204 ms | 217 ms | > 2000 ms ⏱ | 40065 | yes |
| yes | fresh | 175 ms | 215 ms | 170 ms | 505 ms | > 2000 ms ⏱ | 40065 | yes |
| yes | + (source, kind, line) | 157 ms | 155 ms | 194 ms | 419 ms | > 2000 ms ⏱ | 40065 | yes |

Plan of the PR statement:

- ANALYZE no, fresh: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE no, + (source, kind, line): keys → e: idx_edges_source_kind_line (source=? AND kind=? AND line=?) → n: pk
- ANALYZE no, migrated: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE no, no idx_edges_unique: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE yes, fresh: keys → n: idx_nodes_name (name=?) → e: idx_edges_unique (source=? AND target=? AND kind=?)
- ANALYZE yes, + (source, kind, line): keys → e: idx_edges_source_kind_line (source=? AND kind=? AND line=?) → n: pk
- ANALYZE yes, migrated: keys → n: idx_nodes_name (name=?) → e: idx_edges_unique (source=? AND target=? AND kind=?)
- ANALYZE yes, no idx_edges_unique: keys → n: idx_nodes_name (name=?) → e: idx_edges_target_kind (target=? AND kind=?)

## fan-out caller / unique names

caller with 5000 edges, 25000 edges in total · 5000 keys in 1 statement(s) · built in 56 ms

| ANALYZE | index | PR 473b4e3 | CROSS caller first | CROSS name first | old per-reference | staged CTE | deleted | same edges |
|---|---|---|---|---|---|---|---|---|
| no | fresh | > 2000 ms ⏱ | > 2000 ms ⏱ | 12 ms | 27 ms | 1308 ms | 5000 | yes |
| no | + (source, kind, line) | 12 ms | 12 ms | 13 ms | 27 ms | 1325 ms | 5000 | yes |
| yes | fresh | 11 ms | > 2000 ms ⏱ | 14 ms | 51 ms | 1297 ms | 5000 | yes |
| yes | + (source, kind, line) | 17 ms | 16 ms | 17 ms | 70 ms | 1286 ms | 5000 | yes |

Plan of the PR statement:

- ANALYZE no, fresh: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE no, + (source, kind, line): keys → e: idx_edges_source_kind_line (source=? AND kind=? AND line=?) → n: pk
- ANALYZE no, migrated: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE no, no idx_edges_unique: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE yes, fresh: keys → n: idx_nodes_name (name=?) → e: idx_edges_unique (source=? AND target=? AND kind=?)
- ANALYZE yes, + (source, kind, line): keys → e: idx_edges_source_kind_line (source=? AND kind=? AND line=?) → n: idx_nodes_name (name=?)
- ANALYZE yes, migrated: keys → n: idx_nodes_name (name=?) → e: idx_edges_unique (source=? AND target=? AND kind=?)
- ANALYZE yes, no idx_edges_unique: keys → n: idx_nodes_name (name=?) → e: idx_edges_target_kind (target=? AND kind=?)

## fan-out caller / popular names

caller with 5000 edges, 25000 edges in total · 5000 keys in 1 statement(s) · built in 49 ms

| ANALYZE | index | PR 473b4e3 | CROSS caller first | CROSS name first | old per-reference | staged CTE | deleted | same edges |
|---|---|---|---|---|---|---|---|---|
| no | fresh | > 2000 ms ⏱ | > 2000 ms ⏱ | > 2000 ms ⏱ | 1326 ms | 1295 ms | 5000 | yes |
| no | + (source, kind, line) | 13 ms | 13 ms | 1841 ms | 734 ms | 1301 ms | 5000 | yes |
| yes | fresh | > 2000 ms ⏱ | > 2000 ms ⏱ | > 2000 ms ⏱ | 1063 ms | 1271 ms | 5000 | yes |
| yes | + (source, kind, line) | 9.6 ms | 9.5 ms | 1516 ms | 609 ms | 1255 ms | 5000 | yes |

Plan of the PR statement:

- ANALYZE no, fresh: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE no, + (source, kind, line): keys → e: idx_edges_source_kind_line (source=? AND kind=? AND line=?) → n: pk
- ANALYZE no, migrated: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE no, no idx_edges_unique: keys → e: idx_edges_source_kind (source=? AND kind=?) → n: pk
- ANALYZE yes, fresh: keys → n: idx_nodes_name (name=?) → e: idx_edges_unique (source=? AND target=? AND kind=?)
- ANALYZE yes, + (source, kind, line): keys → e: idx_edges_source_kind_line (source=? AND kind=? AND line=?) → n: pk
- ANALYZE yes, migrated: keys → n: idx_nodes_name (name=?) → e: idx_edges_unique (source=? AND target=? AND kind=?)
- ANALYZE yes, no idx_edges_unique: keys → n: idx_nodes_name (name=?) → e: idx_edges_target_kind (target=? AND kind=?)

## Worst slowdown against the fastest variant of the same cell

| variant | fresh indexes | + (source, kind, line) |
|---|---|---|
| PR 473b4e3 | > 160.6× | 1.0× |
| CROSS caller first | > 189.1× | 1.0× |
| CROSS name first | > 11.6× | 160.1× |
| old per-reference | 9.5× | 64.3× |
| staged CTE | 122.6× | 132.5× |

⏱ = interrupted at the cap. Total wall time: 27.9 s. Result mismatches: 0.
