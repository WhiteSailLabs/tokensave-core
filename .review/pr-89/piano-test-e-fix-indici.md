# Issue #78 / PR #89 — Ipotesi di soluzione, fix dell'incongruenza sugli indici e piano di test (copertura 100%)

Data: 17/12/2026 · Base `main` = `494db58` (con la #88) · PR = **`473b4e3`** (prima `437d6c8`, `ca08d76`)

> **Aggiornamento rev. 2 (`473b4e3`):** la PR ora esegue **una sola `DELETE` per chiamata, senza transazione esplicita** (vedi §0bis). Le righe della matrice su chunk, `BEGIN`, `COMMIT` e `ROLLBACK` sono aggiornate di conseguenza. Il problema del piano (§1–§2) **resta**: misurato di nuovo con 1 statement da 25k chiavi, query PR 12.844 ms contro 1.495 ms con `CROSS JOIN` (dataset skewed).

SQLite di prodotto = **3.47.0** (bundled in `libsql-ffi 0.10.0`)

---

## 0. Aggiornamento: commit `437d6c8` (nuovo head della PR #89)

`437d6c8` è un **merge di `main` nel branch della PR** (16/12/2026, 21:40). Porta dentro la **PR #88** (`d50d6ff` + `1bda014`), che implementa l'issue **#77**: la strumentazione delle fasi di risoluzione. La query di invalidazione **non cambia**: §1 e §2 restano validi.

### 0.1 Cosa porta
| Novità | Dove | Effetto su #78 |
|---|---|---|
| Nuova categoria `ResolvePhase` con span `pass_full_index` / `pass_forced_full` / `pass_incremental` | `src/profile/ops.rs` | distingue full, full forzato e incrementale (richiesto da #77) |
| Span `ResolvePhase::Invalidate`: *rows returned* = chiavi uniche, *rows affected* = archi cancellati | `src/tokensave/indexing.rs` | **misura isolata dello step di invalidazione** su un corpus reale → sblocca il punto T6c e l'accettazione "latenza misurata" |
| `delete_resolved_edges_for_refs_counted` → `u64` (somma dei `changes` dei chunk) | `src/db/queries/edges.rs` | il conteggio degli archi cancellati diventa un'asserzione possibile |
| `delete_call_edges_at_sites_counted` (percorso GDScript) | `edges.rs` | contato, ma **ancora riga per riga e senza transazione** |
| `DbOp::ReplaceAmbiguousCalls` | `src/db/queries/nodes.rs` | misura anche la scrittura delle ambiguità |
| Test `tests/resolution_profile_test.rs` | nuovo | verifica che il profiling non cambi il grafo e che le fasi vengano registrate per tipo di run |

### 0.2 Problemi introdotti o rimasti con il merge
1. **Documentazione obsoleta (2 punti), da correggere nella PR #89:**
   - `ResolvePhase::Invalidate` (`ops.rs:260`): *"One `DELETE` runs per attempted reference"* → falso dopo #78.
   - `unique_invalidation_keys` (`indexing.rs:600`): *"one `DELETE` runs per reference either way, so the gap… is the redundant work #78 could remove"* → falso. Ora il gap misura il lavoro **eliminato**.
2. **Definizione della chiave duplicata:** `invalidation_keys` (edges.rs, `Vec` + sort + dedup) e `unique_invalidation_keys` (indexing.rs, `HashSet`) calcolano la stessa chiave in due posti e due volte per batch. Se una cambia e l'altra no, il profilo mente. **Fix:** rendere `invalidation_keys` `pub(crate)` e far restituire a `_counted` `(chiavi_uniche, archi_cancellati)`, oppure riusare la funzione. **Test:** ➕ uguaglianza tra le due funzioni su riferimenti casuali, finché esistono entrambe.
3. **Test di equivalenza incrementale assente in core:** il codice cita `tests/incremental_resolution_test.rs` in 6 punti (`indexing.rs:597`, `:1410`, `touched.rs:28/96/209`, `nodes.rs:742`), ma **il file non esiste in tokensave-core**: è rimasto nel repo CLI dopo la separazione. Il fallback `TOKENSAVE_FULL_RESOLVE` e l'equivalenza incrementale == full non sono quindi coperti in core. È esattamente il test L3 di §4, che diventa **obbligatorio**, non opzionale.
4. `resolution_profile_test` usa `invalidate.count >= 1` e `rows_returned <= pass.rows_returned`: corretto per la #77, ma non verifica il numero di statement. Resta necessario il contatore esatto `DbOp::DeleteResolvedEdgesForRefs` (T1a).

### 0.3 Conseguenze sul piano
- **L5 e L4 cambiano strumento:** invece di un benchmark esterno si usa `TOKENSAVE_PROFILE=light` e si leggono `resolve.invalidate` (tempo, chiavi, archi) e `resolve.pass_*` su main ↔ PR. Attenzione: il *main* da confrontare è ora `494db58` (con la #88), non più `c98949d`, così entrambi i lati hanno la stessa strumentazione.
- **Nuova asserzione in L3:** `invalidate.rows_affected` (archi cancellati) deve essere uguale con l'oracolo per riferimento e con il set-based.

---

## 0bis. Commit `473b4e3` (17/12/2026 06:30): una DELETE, nessuna transazione

| Prima (`437d6c8`) | Ora (`473b4e3`) |
|---|---|
| chunk da 1.000 chiavi, N statement | **1 statement** con tutto il batch (≤ ~25k chiavi + fratelli dello stesso sito) |
| `BEGIN` / `COMMIT` / `ROLLBACK` esplicito | **nessuna transazione**: atomicità della singola istruzione SQLite |
| `ROLLBACK` ignorato, rischio collisione #563 | eliminati |
| test sui chunk | `batched_deletion_matches_per_reference_deletion`, `a_failure_part_way_rolls_back_the_whole_call`, **nuovo** `runs_inside_an_open_transaction_without_beginning_one` |

**Effetti sul piano di test**
- Spariscono T3e/T3f (errori di BEGIN, COMMIT e ROLLBACK) e i confini dei chunk (999/1.000/1.001).
- Si aggiungono:
  - **T3g** dimensione del batch: 0, 1, 25.000 chiavi e 25.000 + fratelli → 1 statement, risultato == oracolo;
  - **T3h** dentro una transazione esterna con esito COMMIT (non solo ROLLBACK, già testato);
  - **T3i** statement grande: id lunghi realistici (≥64 caratteri) × 25k → nessun errore di lunghezza.
- **T1a** diventa: per ogni chiamata non vuota il contatore `DbOp::DeleteResolvedEdgesForRefs` aumenta di **esattamente 1**; per input vuoto di 0. Oggi il test verifica `>= 1`.
- Il problema del piano è **amplificato**: un solo statement da 25k chiavi con il piano "nome-prima" impiega 12,8 s contro 1,5 s con `CROSS JOIN` (SQLite 3.47, skewed).

---

## 1. L'incongruenza sugli indici: cosa succede davvero

### 1.1 Le due affermazioni in conflitto
| Fonte | Cosa dice |
|---|---|
| Commento della costante `DELETE_RESOLVED_EDGES_FOR_KEYS_SQL` nella PR | la ricerca passa da `idx_edges_source_kind` |
| `EXPLAIN QUERY PLAN` nella descrizione della PR | `idx_nodes_name (name=?)` → `idx_edges_unique (source=? AND target=? AND kind=?)` |

### 1.2 Verifica sperimentale (SQLite 3.47.0 compilato dal bundle di libsql)
Il piano **non è fisso**: lo sceglie l'ottimizzatore in base alle statistiche dei dati (`ANALYZE` / `sqlite_stat1`).

| Dataset (120k archi, 120k chiavi, chunk da 1.000) | Piano scelto per la query della PR |
|---|---|
| "pairs": ogni nome condiviso da 2 nodi (come il benchmark dell'autore) | nome → `idx_edges_unique` |
| "skewed": 30% dei nodi condivide 20 nomi popolari (`new`, `run`, `open`…, realistico) | nome → `idx_edges_unique` |
| dati uniformi con pochi nomi ripetuti, varie combinazioni di indici | `idx_edges_source_kind` → PK di `nodes` |

**Hanno ragione tutti e due a seconda dei dati.** Ed è un problema di prestazioni, non solo di documentazione.

### 1.3 Impatto misurato (SQLite 3.47.0, i tempi coprono solo lo step di invalidazione, mediana di 3, BEGIN…ROLLBACK)

| Variante | skewed (realistico) | pairs (come la PR) |
|---|---|---|
| Vecchia `DELETE` per riferimento (in 1 transazione)¹ | 7.450 ms | 967 ms |
| **Query PR così com'è** | **9.331 ms** ❌ | 830 ms |
| Forzata nome → `idx_edges_unique` | 9.862 ms | 841 ms |
| Forzata `idx_edges_source_kind` (`INDEXED BY`) | 1.266 ms | 1.296 ms |
| **`CROSS JOIN` (ordine fisso, nessun `INDEXED BY`)** | **1.244 ms** ✅ | **1.230 ms** ✅ |
| Query PR + nuovo indice `(source, kind, line)` | **810 ms** ✅ | **759 ms** ✅ |
| `CROSS JOIN` senza `idx_edges_source_kind` | 1.790 ms | 1.792 ms |
| `CROSS JOIN` senza `idx_edges_unique` | 1.225 ms | 1.196 ms |

¹ Nel codice reale ogni `DELETE` gira in autocommit e attraversa il layer async di libsql: il costo reale è più alto. Il guadagno ~10× della PR viene soprattutto da qui.

**Conclusione:** con nomi popolari la query della PR sceglie un piano che scorre tutti i nodi con quel nome e la rende **più lenta della vecchia `DELETE` per riferimento**, a parità di transazione. Il benchmark della PR non lo mostra perché usa nomi condivisi da 2 soli nodi.

### 1.4 Fatti di contesto sugli indici (dal codice)
- DB creato da zero: `idx_edges_source_kind`, `idx_edges_target_kind`, `idx_edges_kind`, `idx_edges_unique`.
- DB migrato da versioni vecchie: in più `idx_edges_source`, `idx_edges_target`.
- `begin_bulk_load` cancella tutti gli indici; `end_bulk_load` **non ricrea** `idx_edges_source`/`idx_edges_target`.
- `delete_resolved_edges_for_refs` gira **solo** nel percorso `sync` (`resolve_all_streamed`), mai dentro la finestra di bulk load: `index_all` risolve in memoria.
- Un bulk load interrotto può lasciare il DB senza indici finché la migrazione di riparazione (#358) non li ricrea. Per questo `INDEXED BY` è pericoloso: **se l'indice manca, la query va in errore**.

---

## 2. Ipotesi di soluzione per l'indice

| # | Ipotesi | Pro | Contro | Verdetto |
|---|---|---|---|---|
| A | Correggere solo il commento | banale | il piano patologico resta | ❌ insufficiente |
| B | `INDEXED BY idx_edges_source_kind` | piano fisso | **errore** se l'indice manca (bulk load interrotto, DB vecchi) | ❌ fragile |
| C | **`CROSS JOIN`** per fissare l'ordine `k → e → n` | piano stabile, ~1,2 s su ogni distribuzione; nessun cambio di schema; se un indice manca rallenta ma non si rompe | ~50% più lento di D | ✅ **fix minimo dentro la PR #89** |
| D | C + indice `(source, kind, line)` | il più veloce (~0,8 s) e il piano più selettivo | cambio di schema: migrazione, aggiornare `begin/end_bulk_load` e la lista di riparazione in `migrations.rs`; costo di scrittura su ogni insert | ✅ **PR separata**, da misurare su insert/full index |
| D' | Sostituire `idx_edges_source_kind` con `(source, kind, line)` invece di aggiungerne uno | stesso guadagno di D senza un indice in più: il prefisso `(source, kind)` serve ancora a tutte le query esistenti | migrazione con nome nuovo (con `IF NOT EXISTS` un DB vecchio terrebbe la definizione vecchia) e verifica dei piani delle altre query | ✅ variante preferibile di D |

**Raccomandazione:**
1. In PR #89: query con `CROSS JOIN` e commento riscritto in modo veritiero, per esempio: *"Il join è fissato a json_each → edges(source, kind[, line]) → nodes(PK). Senza CROSS JOIN, con statistiche in cui un nome è condiviso da molti nodi, il planner sceglie nodes(name) → edges_unique e degrada di circa 7×."*
2. Un test che verifica il piano (§4 L2), così l'incongruenza non può ripresentarsi.
3. D' in una PR successiva, collegata a #78/#81.

Bozza della query (fix C):
```sql
DELETE FROM edges WHERE id IN (
  SELECT e.id
  FROM json_each(?1) AS k
  CROSS JOIN edges AS e
    ON e.source = json_extract(k.value, '$[0]')
   AND e.kind   = json_extract(k.value, '$[2]')
   AND e.line   = json_extract(k.value, '$[1]')
  CROSS JOIN nodes AS n
    ON n.id   = e.target
   AND n.name = json_extract(k.value, '$[3]')
  WHERE e.resolved_by IS NOT NULL)
```

---

## 3. Matrice di copertura: ogni richiesta di #78 → test

Legenda livelli: **L1** unit (`edges.rs`), **L2** piano SQL, **L3** integrazione (end-to-end su un corpus), **L4** confronto main ↔ PR, **L5** benchmark. ✅ già nella PR · ➕ da aggiungere.

### 3.1 Task dell'issue
| Requisito #78 | Test | Livello | Stato |
|---|---|---|---|
| T1a Usare timing/contatori #77 per isolare il costo della delete | conteggio **esatto** degli statement `DbOp::DeleteResolvedEdgesForRefs` == ⌈chiavi distinte/1000⌉, con recorder isolato (lock + drain prima e dopo; niente più `>=`) | L1 | ➕ (oggi `>=`, debole) |
| T1b Ispezionare `EXPLAIN QUERY PLAN` | test Rust che esegue `EXPLAIN QUERY PLAN` **tramite libsql** (SQLite 3.47 reale) e verifica: `SCAN k` come loop esterno, `e` cercata con `source=? AND kind=?`, `n` via PK, nessun `SCAN edges`/`SCAN nodes`. Fixture con nome popolare (≥200 nodi) + `ANALYZE`, ripetuta senza `ANALYZE` | L2 | ➕ |
| T1c Piano robusto rispetto allo stato degli indici | stesso test su 3 stati: DB nuovo, DB migrato (con `idx_edges_source/target`), DB senza `idx_edges_unique` (bulk load interrotto). Nessun errore e nessuna `SCAN edges` | L2 | ➕ |
| T2 Deduplica delle chiavi `(source, line, kind, leaf)` | ✅ `keys_are_deduplicated…` + ➕ casi `simple_ref_name` per linguaggio: `a::b::run`, `self.run`, `x&.run` (Ruby), `Foo::new` (costruttore Java), selettore Swift `run(with:)`, nome senza qualificatore | L1 | ✅ / ➕ |
| T2b Proprietà: insieme delle chiavi nuove == insieme delle chiavi della vecchia DELETE | test a proprietà con riferimenti casuali, seme fisso | L1 | ➕ |
| T3a Set-based con chiavi limitate | (rev. 2) dimensione del batch: 0, 1, 25.000, 25.000 + fratelli → statement = 0, 1, 1, 1 e risultato == oracolo | L1 | ➕ (oggi solo 1.250 righe) |
| T3b Limiti dei parametri SQL | 1 parametro per statement (asserito) + 25k chiavi con id e nomi lunghi (statement di più MB) | L1 | ➕ |
| T3c Escape JSON | nomi con `"`, `\`, `'`, Unicode (`è`, emoji), `$`, `[` → match corretto | L1 | ➕ |
| T3d Atomicità | ✅ (rev. 2) `a_failure_part_way_rolls_back_the_whole_call`: errore su una chiave successiva → l'istruzione unica non cambia nulla | L1 | ✅ |
| T3e Transazione esterna già aperta (#563) | ✅ `runs_inside_an_open_transaction_without_beginning_one` (esito ROLLBACK) + ➕ esito COMMIT | L1 | ✅ / ➕ |
| T3f Errori di COMMIT/ROLLBACK | **non più applicabile** in rev. 2: la funzione non apre transazioni | — | ➖ |
| T4a Preservare archi estrattore/manuali (`resolved_by` NULL) | ✅ `null_provenance…` + ➕ in end-to-end con un linguaggio a estrattore diretto (markdown/dockerfile) | L1/L3 | ✅ / ➕ |
| T4b Target qualificati | ✅ `Foo::run` / `self.run` | L1 | ✅ |
| T4c Target in overload | ✅ `run1`/`run2` stesso nome | L1 | ✅ |
| T4d Fratelli sulla stessa riga | ✅ nome diverso (`stop`) + ➕ stesso nome, **kind diverso** sulla stessa riga + ➕ maiuscole/minuscole (`Run`) | L1 | ✅ / ➕ |
| T4e Comportamento di cancellazione invariato | flag di cancellazione attivo prima di `resolve_all_streamed` → errore "interrupted", **nessun arco cancellato** (check prima della chiamata) | L3 | ➕ |
| T5a Chiavi duplicate | ✅ | L1 | ✅ |
| T5b Più chiamate per riga | ✅ | L1 | ✅ |
| T5c Nomi di target condivisi | ✅ + ➕ nome popolare (≥200 nodi), lo stesso del bug di piano | L1/L2 | ✅ / ➕ |
| T5d Riferimenti qualificati | ✅ | L1 | ✅ |
| T5e Fallimenti | ✅ trigger | L1 | ✅ |
| T5f Rollback | ✅ | L1 | ✅ |
| T1d Profilo #77 coerente con #78 | `unique_invalidation_keys` == `invalidation_keys().len()`; `Invalidate.rows_affected` == archi cancellati dall'oracolo; doc di `Invalidate` aggiornata (§0.2) | L1/L3 | ➕ |
| T6a Confronto del grafo con un'indicizzazione pulita | **incrementale == init da zero** (sostituisce il `tests/incremental_resolution_test.rs` citato ma assente in core, §0.2) dopo ogni turno di modifica (ombra tra file, target rimosso, fratelli sulla stessa riga, spostamento di righe, solo commenti, annullamento) | L3 | ➕ |
| T6b Lo stesso con risoluzione completa forzata | come T6a con `TOKENSAVE_FULL_RESOLVE=1` (percorso da 121k esecuzioni) | L3 | ➕ |
| T6c Benchmark full + incrementale a 10k / 100k / 1M | fixture generate con `INSERT … SELECT` da CTE ricorsiva in 1 transazione (il motivo per cui l'autore ha abbandonato 1M), **due distribuzioni**: pairs e skewed | L5 | ➕ |

### 3.2 Criteri di accettazione
| Criterio | Come si dimostra | Livello |
|---|---|---|
| Meno esecuzioni SQL | contatore #77 in sync full e incrementale, main vs PR: N → ⌈distinte/1000⌉ | L4/L5 |
| Latenza misurata prima/dopo | stesso corpus bloccato, release, mediana di 3, **entrambe** le distribuzioni di nomi | L5 |
| Nessun cambiamento di correttezza del grafo | snapshot canonici (SHA-256) uguali main ↔ PR per ogni turno e modalità + T6a/T6b | L3/L4 |
| "No speedup is assumed" | il caso skewed **deve** essere misurato: oggi senza fix C regredisce | L5 |

---

## 4. Piano di test per livelli (locale → GitHub)

### L1 — Unit (`src/db/queries/edges.rs`, sempre in CI, < 5 s)
- Mantenere i 6 test della PR.
- Aggiungere: dimensione del batch (T3a/T3b/T3i), escape JSON, nomi per linguaggio, proprietà sulle chiavi, fratelli con kind diverso, transazione esterna con COMMIT (T3h), contatore esatto (1 per chiamata).
- **Oracolo:** una funzione solo di test `delete_per_reference_oracle` che esegue la vecchia `DELETE` riga per riga. Ogni test confronta su due copie dello stesso DB. Così il confronto "con e senza fix" avviene **dentro una sola build**.

### L2 — Piano SQL (`#[test]`, sempre in CI, < 2 s)
- Usare libsql, quindi la versione reale di SQLite, mai il `sqlite3` di sistema.
- Fixture: 1 nome popolare con 300 nodi + molti nomi unici, `ANALYZE`.
- Ripetere sui 3 stati degli indici (§1.4).
- Verificare il testo del piano (vedi T1b/T1c). È la **guardia permanente** contro l'incongruenza.

### L3 — Integrazione (`tests/incremental_equivalence_test.rs`)
- Variante piccola (25 file) sempre attiva; variante completa `#[ignore]`.
- Corpus bloccato: `git archive v0.1.8 src/` (stesso per main e PR).
- Modificatore deterministico (seme fisso) con 6 turni: ombra tra file (cli#630), rimozione di un target, fratelli sulla stessa riga, spostamento di righe, solo commenti, annullamento.
- Dopo ogni turno: `sync()` vs `init` pulito su una copia → snapshot uguali.
- Due processi: default e `TOKENSAVE_FULL_RESOLVE=1`.
- Un file markdown/dockerfile nel corpus per T4a end-to-end.
- Prerequisito: **due `init` sullo stesso albero devono dare lo stesso hash** (test di determinismo, da fare per primo).

### L4 — Confronto main ↔ PR (`scripts/diff-base-head.sh`)
- `git worktree` per base e head, `CARGO_TARGET_DIR` condiviso.
- Esegue L3 completo in entrambi con `SNAPSHOT_DIR` diversi, poi `diff` degli hash.
- Output: tabella dei tempi e dei contatori in JSON + riepilogo.

### L5 — Benchmark
- Test `#[ignore]` `bench_invalidation` a 10k/100k/1M × {pairs, skewed}.
- Confronta oracolo per riferimento, PR attuale, fix C (ed eventualmente D').
- Le fixture si generano in SQL, non riga per riga.
- Tempi: L5 a 1M stimato in pochi minuti in release.

### GitHub Actions
- `ci.yml` esistente: L1 + L2 + L3 piccolo, gratis, in `cargo test --workspace --locked`.
- Nuovo `perf-diff.yml` (`workflow_dispatch` o etichetta `perf-diff`): `fetch-depth: 0`, `rust-cache`, L4 + L5, artifact (snapshot + JSON), tabella nel riepilogo del job. Decide l'uguaglianza degli snapshot; i tempi sono indicativi (runner condivisi).

---

## 5. Altre correzioni da chiedere sulla PR (collegate ai test)
1. Query con `CROSS JOIN` e commento corretto (§2).
2. ~~`ROLLBACK` fallito ignorato~~ → **risolto in `473b4e3`** (nessuna transazione esplicita).
3. Contatore nei test: **esattamente 1 statement per chiamata** (oggi `>= 1`).
3b. Documentare che, dentro una transazione esterna aperta da un altro scrittore, l'invalidazione segue l'esito di quella (comportamento fissato dal nuovo test).
3c. Precisare nel commento che il batch può superare `RESOLVE_BATCH` per i riferimenti fratelli aggiunti nell'incrementale.
4. Descrizione della PR: aggiornare il piano e aggiungere il caso skewed ai benchmark.
5. Valutare D' in una PR separata, misurando anche il costo sugli insert di `index_all`.
6. Aggiornare i due commenti obsoleti arrivati con il merge (§0.2.1) e unificare la funzione della chiave (§0.2.2).
7. Aggiungere in core il test di equivalenza incrementale citato ma assente (§0.2.3).

---

## 6. Riproducibilità delle prove di questo documento
Script in `planlab/` (consegnati a parte):
- `c/eqp.c`: stampa `EXPLAIN QUERY PLAN` con SQLite 3.47.0 di libsql.
- `c/bench.c`: tempi delle varianti set-based.
- `c/old.c`: tempi della vecchia DELETE per riferimento.
- `gen.py`: genera i dataset pairs/skewed.
- `run.py`: confronta le varianti.

Compilazione: `gcc -O1 -I<libsql-ffi>/bundled/src -DSQLITE_THREADSAFE=0 x.c <…>/sqlite3.c -lm -ldl -lpthread`.
Limiti: schema ridotto alle colonne rilevanti, dati sintetici, solo SQLite senza il layer async di libsql. I valori assoluti vanno confermati con L5 dentro il crate.
