# Spiegazione — Issue #78 / PR #89 di tokensave-core (rev. 2, head `473b4e3`)

> Revisione 2 (17/12/2026). Sostituisce la versione basata sul commit `ca08d76`. Nel frattempo la PR ha ricevuto altri due commit.

**In una frase:** la PR sostituisce le 121.648 `DELETE` per riferimento con **una sola `DELETE` per batch**, atomica e senza transazione esplicita. È più robusta di prima, ma con nomi di funzione molto diffusi la query può risultare **più lenta** del vecchio metodo: serve un `CROSS JOIN`.

---

## 1. Riferimenti

| Cosa | Dettaglio |
|---|---|
| Issue | [#78](https://github.com/tokensave-dev/tokensave-core/issues/78), aperta, `P1-high` |
| PR | [#89](https://github.com/tokensave-dev/tokensave-core/pull/89), aperta, `Refs #78` |
| Base | `main` = `494db58` (contiene la #88, cioè la strumentazione della #77) |
| Head PR | `473b4e3` |
| SQLite del prodotto | 3.47.0 (inclusa in libsql 0.10) |

**Storia dei commit della PR**

| Commit | Cosa fa |
|---|---|
| `ca08d76` | prima versione: chiavi deduplicate, JSON, gruppi da 1.000, `BEGIN/COMMIT/ROLLBACK` |
| `437d6c8` | merge di `main`: arriva la strumentazione #77; la funzione restituisce quanti archi ha cancellato |
| `473b4e3` | **una sola `DELETE` per chiamata, senza transazione**; tolti i gruppi da 1.000 |

---

## 2. Concetti base (invariati)

- **`edges`** → archi `source → target`, con `kind`, `line`, `resolved_by`.
- **`resolved_by` non nullo** → arco del resolver → si può cancellare.
- **`resolved_by` nullo** → arco dell'estrattore o legacy → **mai** cancellare.
- **Origine (cli#630):** il sync incrementale lasciava archi vecchi; la soluzione cancella per "sito" `(chiamante, riga, kind, nome semplice)` prima di ri-risolvere.

---

## 3. Il problema (issue #78)

- 1 `DELETE` per riferimento:
  - full sync forzato → **121.648**;
  - incrementale → **557**;
  - fino a **25.000** per batch.
- Niente deduplica, niente atomicità, niente profiling.
- **Accettazione:** meno esecuzioni SQL + latenza misurata + **zero** cambiamenti nel grafo. Nessun guadagno dato per scontato.

---

## 4. La soluzione attuale (`473b4e3`)

1. **Deduplica** delle chiavi `(chiamante, riga, kind, nome semplice)`.
2. **Tutto il batch in un solo parametro JSON** → **1 `DELETE` per chiamata** (sul corpus dell'audit 121.648 → circa 5).
3. **Nessuna transazione esplicita.** Una singola istruzione SQLite è già atomica: se fallisce a metà, non cambia nulla.
4. **Perché togliere `BEGIN`:** sulla connessione condivisa altri scrittori aprono transazioni senza il lock (#563). Un `BEGIN` poteva:
   - scontrarsi con una loro transazione;
   - restare aperto se il future veniva interrotto;
   - sopravvivere a un `COMMIT` fallito.
5. **Profiling:** ogni istruzione è contata sotto `DbOp::DeleteResolvedEdgesForRefs`, e lo span `resolve.invalidate` riceve il numero di archi cancellati (#77).

**Test (7):**
- deduplica;
- precisione (overload sì, altri archi no);
- archi con provenienza nulla salvi;
- input vuoto o senza corrispondenze;
- risultato uguale al vecchio metodo su 1.250 righe;
- errore a metà → nulla cambia;
- **nuovo:** dentro una transazione già aperta segue il rollback di quella.

---

## 5. Cosa ha risolto il nuovo commit

| Problema segnalato ieri | Stato |
|---|---|
| Errori di `ROLLBACK` ignorati | ✅ risolto, non c'è più rollback esplicito |
| `BEGIN` dentro una transazione già aperta (#563) | ✅ risolto e testato |
| Transazione lasciata aperta | ✅ risolto |
| Test sui confini dei gruppi da 1.000 | ➖ non servono più |

---

## 6. Cosa resta aperto

### 6.1 Piano di esecuzione — **bloccante**
La query è la stessa, quindi il problema c'è ancora. Misura con SQLite 3.47 su dati sintetici (120k chiavi, solo lo step di invalidazione):

| Dati | Query della PR (1 `DELETE` da 25k) | Con `CROSS JOIN` | Vecchio metodo (1 transazione) |
|---|---|---|---|
| Nomi realistici (molti `new`, `run`, `open`) | **12,8 s** ❌ | **1,5 s** ✅ | 7,5 s |
| Ogni nome condiviso da 2 nodi (benchmark della PR) | ~0,8 s | ~1,2 s | ~1,0 s |

- Con nomi molto diffusi SQLite parte dal nome e scorre tutti i nodi omonimi per ogni chiave.
- **Rimedio:** `CROSS JOIN`, che fissa l'ordine chiavi → `edges(source, kind)` → `nodes` per id. Nessun cambio di schema; se manca un indice la query rallenta ma non va in errore.
- **In seguito (facoltativo):** indice `(source, kind, line)` al posto di `idx_edges_source_kind` → circa 0,8 s.

### 6.2 Incongruenza sugli indici — invariata
Il commento cita `idx_edges_source_kind`, la descrizione della PR mostra `idx_nodes_name` + `idx_edges_unique`. Si risolve con 6.1, un commento corretto e un test che verifica il piano.

### 6.3 Commenti obsoleti arrivati con #77
- `ops.rs:260` → "una `DELETE` per riferimento": falso.
- `unique_invalidation_keys` in `indexing.rs` → "una `DELETE` per riferimento comunque": falso.

### 6.4 Chiave calcolata in due posti
`invalidation_keys` (edges.rs) e `unique_invalidation_keys` (indexing.rs): stessa chiave, due implementazioni → vanno unificate.

### 6.5 Asserzione più debole di prima
Ora il test verifica solo `count >= 1`. Con una `DELETE` per chiamata si può verificare **esattamente 1**, e questo dimostra il criterio "meno esecuzioni SQL".

### 6.6 Effetti del nuovo commit da conoscere
1. **Entra nella transazione di un altro.** Se un altro scrittore ha una transazione aperta e poi la annulla, anche l'invalidazione viene annullata. Il test lo verifica; va documentato come comportamento voluto.
2. **Istruzione lunga.** 25k chiavi ≈ 1 MB di JSON (alcuni MB con id reali), una sola istruzione non interrompibile: ~1,5 s con il rimedio, ~13 s senza.
3. **Limite del batch non rigido.** Nell'incrementale si aggiungono i riferimenti "fratelli" dello stesso sito, quindi un batch può superare 25.000. Innocuo, ma il commento è impreciso.
4. **Cancellazione invariata:** controllo solo prima della chiamata.

### 6.7 Fuori scope ma rilevante
- `tests/incremental_resolution_test.rs` citato 6 volte ma **assente** in core → manca il test incrementale == indice da zero.
- Percorso GDScript ancora riga per riga.
- Cancellazione e reinserimento non atomici insieme (#81).

---

## 7. Stato rispetto all'issue

| Richiesta #78 | Stato |
|---|---|
| Meno esecuzioni SQL | ✅ (asserzione da rendere esatta) |
| Deduplica | ✅ |
| Set-based + limite parametri + atomicità | ✅ |
| `EXPLAIN QUERY PLAN` | ⚠️ guardato solo su dati favorevoli |
| Semantica preservata | ✅ |
| Cancellazione | ✅ per lettura del codice, ➕ manca un test |
| Test richiesti | ✅ |
| Latenza misurata | ⚠️ solo sintetica e favorevole |
| 1M, corpus reale, confronto con indice pulito | ❌ (ora misurabile con gli span #77) |

---

## 8. Conclusione

- `473b4e3` è **più semplice e più robusto**: spariscono tutti i rischi legati alla transazione.
- **Non risolve** il problema del piano: con nomi realistici la nuova strada è più lenta della vecchia → il criterio "guadagno misurato" della #78 non è ancora soddisfatto.
- Prima del merge:
  1. `CROSS JOIN` + commento corretto + test sul piano;
  2. asserzione esatta sul numero di istruzioni;
  3. correggere i due commenti obsoleti della #77;
  4. unificare la funzione della chiave;
  5. misurare su un corpus reale con `TOKENSAVE_PROFILE` contro `494db58`.
