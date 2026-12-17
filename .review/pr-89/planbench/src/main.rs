//! planbench — query-plan benchmark for set-based resolved-edge invalidation
//! (tokensave-core #78 / PR #89).
//!
//! One process, product SQLite build (libsql-ffi 0.10.0). For every graph shape it
//! builds the data once inside SQLite, copies it per (ANALYZE, index) cell with the
//! backup API, and times each DELETE variant under a per-run time cap. Every
//! completed variant must leave exactly the same edges as the per-reference oracle.
//!
//! Usage: planbench [--cap-ms N] [--threads N] [--scale F] [--quick]

use libsql_ffi as ffi;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::fmt::Write as _;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------- SQLite wrapper

struct Db {
    p: *mut ffi::sqlite3,
}

// Each connection is created, used and dropped on one thread.
unsafe impl Send for Db {}

impl Db {
    fn memory() -> Db {
        let mut p = null_mut();
        let name = CString::new(":memory:").unwrap();
        let rc = unsafe {
            ffi::sqlite3_open_v2(
                name.as_ptr(),
                &mut p,
                ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_CREATE,
                std::ptr::null(),
            )
        };
        assert_eq!(rc, ffi::SQLITE_OK, "open :memory:");
        Db { p }
    }

    fn errmsg(&self) -> String {
        unsafe { CStr::from_ptr(ffi::sqlite3_errmsg(self.p)) }
            .to_string_lossy()
            .into_owned()
    }

    fn try_exec(&self, sql: &str) -> Result<(), String> {
        let c = CString::new(sql).unwrap();
        let mut err: *mut c_char = null_mut();
        let rc = unsafe { ffi::sqlite3_exec(self.p, c.as_ptr(), None, null_mut(), &mut err) };
        if rc == ffi::SQLITE_OK {
            return Ok(());
        }
        let msg = if err.is_null() {
            self.errmsg()
        } else {
            let m = unsafe { CStr::from_ptr(err) }
                .to_string_lossy()
                .into_owned();
            unsafe { ffi::sqlite3_free(err as *mut c_void) };
            m
        };
        Err(msg)
    }

    fn exec(&self, sql: &str) {
        if let Err(e) = self.try_exec(sql) {
            panic!("exec failed: {e}\n{sql}");
        }
    }

    fn prepare(&self, sql: &str) -> Stmt {
        let c = CString::new(sql).unwrap();
        let mut s = null_mut();
        let rc = unsafe { ffi::sqlite3_prepare_v2(self.p, c.as_ptr(), -1, &mut s, null_mut()) };
        if rc != ffi::SQLITE_OK {
            panic!("prepare failed: {}\n{sql}", self.errmsg());
        }
        Stmt { s }
    }

    fn one_i64(&self, sql: &str) -> i64 {
        let mut st = self.prepare(sql);
        assert_eq!(st.step(), ffi::SQLITE_ROW, "{sql}");
        st.i64(0)
    }

    /// Copies `src` into this (empty) database.
    fn copy_from(&self, src: &Db) {
        let main = CString::new("main").unwrap();
        unsafe {
            let b = ffi::sqlite3_backup_init(self.p, main.as_ptr(), src.p, main.as_ptr());
            assert!(!b.is_null(), "backup_init: {}", self.errmsg());
            ffi::sqlite3_backup_step(b, -1);
            assert_eq!(ffi::sqlite3_backup_finish(b), ffi::SQLITE_OK, "backup");
        }
    }

    /// Interrupts the running statement once `deadline` has passed.
    fn set_deadline(&self, deadline: Option<&Instant>) {
        unsafe {
            match deadline {
                Some(d) => ffi::sqlite3_progress_handler(
                    self.p,
                    2_000,
                    Some(on_progress),
                    d as *const Instant as *mut c_void,
                ),
                None => ffi::sqlite3_progress_handler(self.p, 0, None, null_mut()),
            }
        }
    }
}

unsafe extern "C" fn on_progress(arg: *mut c_void) -> c_int {
    let deadline = &*(arg as *const Instant);
    (Instant::now() >= *deadline) as c_int
}

impl Drop for Db {
    fn drop(&mut self) {
        unsafe { ffi::sqlite3_close(self.p) };
    }
}

struct Stmt {
    s: *mut ffi::sqlite3_stmt,
}

impl Stmt {
    /// Binds without copying: the caller keeps `v` alive until `reset`.
    fn bind_text(&mut self, i: c_int, v: &CStr) {
        unsafe { ffi::sqlite3_bind_text(self.s, i, v.as_ptr(), -1, None) };
    }
    fn bind_i64(&mut self, i: c_int, v: i64) {
        unsafe { ffi::sqlite3_bind_int64(self.s, i, v) };
    }
    fn step(&mut self) -> c_int {
        unsafe { ffi::sqlite3_step(self.s) }
    }
    fn reset(&mut self) {
        unsafe {
            ffi::sqlite3_reset(self.s);
            ffi::sqlite3_clear_bindings(self.s);
        }
    }
    fn i64(&self, col: c_int) -> i64 {
        unsafe { ffi::sqlite3_column_int64(self.s, col) }
    }
    fn text(&self, col: c_int) -> String {
        let p = unsafe { ffi::sqlite3_column_text(self.s, col) };
        if p.is_null() {
            return String::new();
        }
        unsafe { CStr::from_ptr(p as *const c_char) }
            .to_string_lossy()
            .into_owned()
    }
}

impl Drop for Stmt {
    fn drop(&mut self) {
        unsafe { ffi::sqlite3_finalize(self.s) };
    }
}

// ---------------------------------------------------------------- data generation

const SCHEMA: &str = "
CREATE TABLE nodes(id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, qualified_name TEXT NOT NULL);
CREATE TABLE edges(id INTEGER PRIMARY KEY AUTOINCREMENT, source TEXT NOT NULL, target TEXT NOT NULL,
                   kind TEXT NOT NULL, line INTEGER, resolved_by INTEGER);
CREATE UNIQUE INDEX idx_edges_unique ON edges(source, target, kind, COALESCE(line, -1));";

/// Indexes a freshly created tokensave index has besides `idx_edges_unique`.
const FRESH_INDEXES: &str = "
CREATE INDEX idx_nodes_name ON nodes(name);
CREATE INDEX idx_edges_source_kind ON edges(source, kind);
CREATE INDEX idx_edges_target_kind ON edges(target, kind);
CREATE INDEX idx_edges_kind ON edges(kind);";

/// Deterministic 32-bit hash of an SQL integer expression.
fn h(x: &str, mul: u64, add: u64) -> String {
    format!("((({x})*{mul}+{add})%4294967296)")
}

fn seq(var: &str, n: usize) -> String {
    format!(
        "WITH RECURSIVE s({var}) AS (SELECT 0 UNION ALL SELECT {var}+1 FROM s WHERE {var}<{})",
        n.saturating_sub(1)
    )
}

#[derive(Clone, Copy, PartialEq)]
enum Names {
    /// 30% of nodes share 20 popular names (`new`, `run`, `open`… in real code).
    Skewed,
    /// Every name is shared by exactly two nodes (the PR's own benchmark).
    Pairs,
    Unique,
    /// 10 names, each shared by a tenth of the targets.
    Popular,
}

#[derive(Clone, Copy)]
enum Kind {
    /// Many callers with ~8 outgoing edges each; every edge is a key.
    Broad,
    /// One caller with many outgoing edges on distinct lines, plus a background graph.
    FanOut,
}

#[derive(Clone, Copy)]
struct Shape {
    name: &'static str,
    kind: Kind,
    names: Names,
}

const SHAPES: [Shape; 4] = [
    Shape {
        name: "broad / skewed names",
        kind: Kind::Broad,
        names: Names::Skewed,
    },
    Shape {
        name: "broad / names shared by 2 nodes",
        kind: Kind::Broad,
        names: Names::Pairs,
    },
    Shape {
        name: "fan-out caller / unique names",
        kind: Kind::FanOut,
        names: Names::Unique,
    },
    Shape {
        name: "fan-out caller / popular names",
        kind: Kind::FanOut,
        names: Names::Popular,
    },
];

fn build(shape: Shape, scale: f64) -> (Db, String) {
    let db = Db::memory();
    db.exec(SCHEMA);
    let sz = |n: f64| ((n * scale).round() as usize).max(10);
    let desc = match shape.kind {
        Kind::Broad => {
            let nn = sz(20_000.0);
            // Plan pathologies scale with nodes per name and edges per caller, not with
            // the number of keys, so 40k edges keep the ratios at a third of the cost.
            let ne = sz(40_000.0);
            let name = match shape.names {
                Names::Skewed => format!(
                    "CASE WHEN {}%10<3 THEN 'p'||({}%20) ELSE 'f'||i END",
                    h("i", 2654435761, 7),
                    h("i", 2246822519, 11)
                ),
                _ => "'f'||(i/2)".to_string(),
            };
            db.exec(&format!(
                "{} INSERT INTO nodes SELECT 'n'||i,'function',{name},'q'||i FROM s;",
                seq("i", nn)
            ));
            let callers = (nn / 4).max(1);
            db.exec(&format!(
                "{} INSERT OR IGNORE INTO edges(source,target,kind,line,resolved_by)
                 SELECT 'n'||(({}%{callers})*4), 'n'||({}%{nn}),
                        CASE WHEN {}%5=4 THEN 'uses' ELSE 'calls' END,
                        1+{}%2000,
                        CASE WHEN {}%20=0 THEN NULL ELSE 1 END
                 FROM s;",
                seq("j", ne + ne / 20),
                h("j", 3266489917, 3),
                h("j", 668265263, 5),
                h("j", 374761393, 13),
                h("j", 1103515245, 12345),
                h("j", 1664525, 1013904223),
            ));
            format!(
                "{nn} nodes, {} edges",
                db.one_i64("SELECT count(*) FROM edges")
            )
        }
        Kind::FanOut => {
            let f = sz(5_000.0);
            let bg = sz(5_000.0);
            let name = if shape.names == Names::Unique {
                "'u'||i".to_string()
            } else {
                "'p'||(i%10)".to_string()
            };
            db.exec("INSERT INTO nodes VALUES('c','function','caller','c');");
            db.exec(&format!(
                "{} INSERT INTO nodes SELECT 't'||i,'function',{name},'qt'||i FROM s;",
                seq("i", f)
            ));
            db.exec(&format!(
                "{} INSERT INTO nodes SELECT 'b'||i,'function','b'||i,'b'||i FROM s;",
                seq("i", bg)
            ));
            db.exec(&format!(
                "{} INSERT INTO edges(source,target,kind,line,resolved_by) SELECT 'c','t'||i,'calls',i+1,1 FROM s;",
                seq("i", f)
            ));
            db.exec(&format!(
                "{} INSERT OR IGNORE INTO edges(source,target,kind,line,resolved_by)
                 SELECT 'b'||({}%{bg}),'b'||({}%{bg}),'calls',j,1 FROM s;",
                seq("j", bg * 4),
                h("j", 3266489917, 3),
                h("j", 668265263, 5),
            ));
            format!(
                "caller with {f} edges, {} edges in total",
                db.one_i64("SELECT count(*) FROM edges")
            )
        }
    };
    db.exec(FRESH_INDEXES);
    (db, desc)
}

/// Invalidation keys `(source, line, kind, simple target name)`, deduplicated and
/// sorted like `invalidation_keys`.
fn keys(db: &Db, shape: Shape) -> Vec<(String, i64, String, String)> {
    let filter = match shape.kind {
        Kind::Broad => "",
        Kind::FanOut => "WHERE e.source='c'",
    };
    let mut st = db.prepare(&format!(
        "SELECT DISTINCT e.source, e.line, e.kind, n.name FROM edges e JOIN nodes n ON n.id=e.target {filter} ORDER BY 1,2,3,4"
    ));
    let mut out = Vec::new();
    while st.step() == ffi::SQLITE_ROW {
        out.push((st.text(0), st.i64(1), st.text(2), st.text(3)));
    }
    out
}

fn json_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// JSON arrays of at most `RESOLVE_BATCH` keys, one per DELETE, as the PR binds them.
fn batches(keys: &[(String, i64, String, String)]) -> Vec<CString> {
    const RESOLVE_BATCH: usize = 25_000;
    keys.chunks(RESOLVE_BATCH)
        .map(|chunk| {
            let mut s = String::with_capacity(chunk.len() * 40);
            s.push('[');
            for (i, (src, line, kind, name)) in chunk.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                s.push('[');
                json_str(&mut s, src);
                let _ = write!(s, ",{line},");
                json_str(&mut s, kind);
                s.push(',');
                json_str(&mut s, name);
                s.push(']');
            }
            s.push(']');
            CString::new(s).unwrap()
        })
        .collect()
}

// ---------------------------------------------------------------- variants

const J: [&str; 4] = [
    "json_extract(k.value,'$[0]')",
    "json_extract(k.value,'$[1]')",
    "json_extract(k.value,'$[2]')",
    "json_extract(k.value,'$[3]')",
];

#[derive(Clone, Copy, PartialEq)]
enum Variant {
    Pr,
    CrossSource,
    CrossName,
    OldPerRef,
    Staged,
}

const VARIANTS: [Variant; 5] = [
    Variant::Pr,
    Variant::CrossSource,
    Variant::CrossName,
    Variant::OldPerRef,
    Variant::Staged,
];

impl Variant {
    fn label(self) -> &'static str {
        match self {
            Variant::Pr => "PR 473b4e3",
            Variant::CrossSource => "CROSS caller first",
            Variant::CrossName => "CROSS name first",
            Variant::OldPerRef => "old per-reference",
            Variant::Staged => "staged CTE",
        }
    }

    fn sql(self) -> String {
        let [s, l, kd, n] = J;
        match self {
            Variant::Pr => format!(
                "DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k
                 JOIN edges AS e ON e.source={s} AND e.kind={kd} AND e.line={l}
                 JOIN nodes AS n ON n.id=e.target AND n.name={n}
                 WHERE e.resolved_by IS NOT NULL)"
            ),
            Variant::CrossSource => format!(
                "DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k
                 CROSS JOIN edges AS e ON e.source={s} AND e.kind={kd} AND e.line={l}
                 CROSS JOIN nodes AS n ON n.id=e.target AND n.name={n}
                 WHERE e.resolved_by IS NOT NULL)"
            ),
            Variant::CrossName => format!(
                "DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k
                 CROSS JOIN nodes AS n ON n.name={n}
                 CROSS JOIN edges AS e ON e.source={s} AND e.target=n.id AND e.kind={kd} AND e.line={l}
                 WHERE e.resolved_by IS NOT NULL)"
            ),
            Variant::OldPerRef => "DELETE FROM edges WHERE source=?1 AND line=?2 AND kind=?3
                 AND resolved_by IS NOT NULL AND target IN (SELECT id FROM nodes WHERE name=?4)"
                .to_string(),
            Variant::Staged => "DELETE FROM edges WHERE id IN (
                 WITH k(s,l,kd,nm) AS MATERIALIZED (SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]'),
                        json_extract(value,'$[2]'),json_extract(value,'$[3]') FROM json_each(?1)),
                      src(s) AS MATERIALIZED (SELECT DISTINCT s FROM k)
                 SELECT e.id FROM src CROSS JOIN edges AS e ON e.source=src.s
                   CROSS JOIN k ON k.s=e.source AND k.kd=e.kind AND k.l=e.line
                   CROSS JOIN nodes AS n ON n.id=e.target AND n.name=k.nm
                 WHERE e.resolved_by IS NOT NULL)"
                .to_string(),
        }
    }
}

// ---------------------------------------------------------------- measurement

#[derive(Clone, Copy, PartialEq)]
enum IndexState {
    Fresh,
    /// Adds the index the resolution plan proposes.
    SourceKindLine,
    /// Databases migrated from old schemas keep these two extra indexes.
    Migrated,
    /// `idx_edges_unique` missing, as after an interrupted bulk load.
    NoUnique,
}

impl IndexState {
    fn label(self) -> &'static str {
        match self {
            IndexState::Fresh => "fresh",
            IndexState::SourceKindLine => "+ (source, kind, line)",
            IndexState::Migrated => "migrated",
            IndexState::NoUnique => "no idx_edges_unique",
        }
    }
    fn sql(self) -> &'static str {
        match self {
            IndexState::Fresh => "",
            IndexState::SourceKindLine => {
                "CREATE INDEX idx_edges_source_kind_line ON edges(source, kind, line);"
            }
            IndexState::Migrated => {
                "CREATE INDEX idx_edges_source ON edges(source); CREATE INDEX idx_edges_target ON edges(target);"
            }
            IndexState::NoUnique => "DROP INDEX idx_edges_unique;",
        }
    }
    /// Timed states; the others are only checked for their plan.
    fn timed(self) -> bool {
        matches!(self, IndexState::Fresh | IndexState::SourceKindLine)
    }
}

const INDEX_STATES: [IndexState; 4] = [
    IndexState::Fresh,
    IndexState::SourceKindLine,
    IndexState::Migrated,
    IndexState::NoUnique,
];

#[derive(Clone, Copy)]
struct Run {
    ms: f64,
    capped: bool,
    /// (count, sum of ids, sum of id²) of the remaining edges: equal sets give equal values.
    signature: Option<(i64, i64, i64)>,
}

fn signature(db: &Db) -> (i64, i64, i64) {
    let mut st = db.prepare("SELECT count(*), total(id), total(id*id) FROM edges");
    assert_eq!(st.step(), ffi::SQLITE_ROW);
    unsafe {
        (
            ffi::sqlite3_column_int64(st.s, 0),
            ffi::sqlite3_column_double(st.s, 1) as i64,
            ffi::sqlite3_column_double(st.s, 2) as i64,
        )
    }
}

struct Inputs {
    batches: Vec<CString>,
    per_ref: Vec<(CString, i64, CString, CString)>,
}

/// One run inside a transaction that is always rolled back.
fn run_once(db: &Db, v: Variant, input: &Inputs, cap: Duration) -> Run {
    db.exec("BEGIN");
    let mut st = db.prepare(&v.sql());
    let deadline = Instant::now() + cap;
    db.set_deadline(Some(&deadline));
    let start = Instant::now();
    let mut capped = false;
    let step = |st: &mut Stmt| -> bool {
        match st.step() {
            ffi::SQLITE_DONE => true,
            ffi::SQLITE_INTERRUPT => false,
            rc => panic!("{}: step rc={rc}: {}", v.label(), db.errmsg()),
        }
    };
    if v == Variant::OldPerRef {
        for (s, l, k, n) in &input.per_ref {
            st.bind_text(1, s);
            st.bind_i64(2, *l);
            st.bind_text(3, k);
            st.bind_text(4, n);
            let ok = step(&mut st);
            st.reset();
            if !ok {
                capped = true;
                break;
            }
        }
    } else {
        for b in &input.batches {
            st.bind_text(1, b);
            let ok = step(&mut st);
            st.reset();
            if !ok {
                capped = true;
                break;
            }
        }
    }
    let ms = start.elapsed().as_secs_f64() * 1e3;
    db.set_deadline(None);
    let sig = (!capped).then(|| signature(db));
    drop(st);
    // An interrupted DELETE inside a transaction may already have rolled it back.
    let _ = db.try_exec("ROLLBACK");
    Run {
        ms,
        capped,
        signature: sig,
    }
}

/// Fast runs are repeated (median of 3); slow ones are measured once.
fn measure(db: &Db, v: Variant, input: &Inputs, cap: Duration) -> Run {
    let first = run_once(db, v, input, cap);
    if first.capped || first.ms > 250.0 {
        return first;
    }
    let mut runs = [
        first,
        run_once(db, v, input, cap),
        run_once(db, v, input, cap),
    ];
    runs.sort_by(|a, b| a.ms.total_cmp(&b.ms));
    runs[1]
}

/// Compact plan of the PR statement: the access path of each table, and any full scan.
fn plan(db: &Db, input: &Inputs) -> String {
    let mut st = db.prepare(&format!("EXPLAIN QUERY PLAN {}", Variant::Pr.sql()));
    st.bind_text(1, &input.batches[0]);
    let mut parts = Vec::new();
    while st.step() == ffi::SQLITE_ROW {
        let d = st.text(3);
        if let Some(rest) = d.strip_prefix("SEARCH ") {
            if rest.starts_with("edges USING INTEGER PRIMARY KEY") {
                continue;
            }
            let table = rest.split_whitespace().next().unwrap_or("?");
            let how = if rest.contains("sqlite_autoindex_nodes") {
                "pk".to_string()
            } else if let Some(i) = rest.find("USING INDEX ") {
                rest[i + 12..].to_string()
            } else if let Some(i) = rest.find("USING ") {
                rest[i + 6..].to_string()
            } else {
                rest.to_string()
            };
            parts.push(format!("{table}: {how}"));
        } else if d.starts_with("SCAN k") {
            parts.push("keys".to_string());
        } else if d.starts_with("SCAN ") {
            parts.push(format!("**FULL {d}**"));
        }
    }
    parts.join(" → ")
}

struct Cell {
    analyze: bool,
    index: IndexState,
    plan: String,
    runs: Vec<(Variant, Run)>,
    deleted: Option<i64>,
    mismatch: bool,
}

struct ShapeReport {
    shape: Shape,
    desc: String,
    keys: usize,
    batches: usize,
    build_ms: f64,
    cells: Vec<Cell>,
}

fn run_shape(shape: Shape, scale: f64, cap: Duration) -> ShapeReport {
    let t0 = Instant::now();
    let (template, desc) = build(shape, scale);
    let k = keys(&template, shape);
    let input = Inputs {
        batches: batches(&k),
        per_ref: k
            .iter()
            .map(|(s, l, kd, n)| {
                (
                    CString::new(s.as_str()).unwrap(),
                    *l,
                    CString::new(kd.as_str()).unwrap(),
                    CString::new(n.as_str()).unwrap(),
                )
            })
            .collect(),
    };
    let build_ms = t0.elapsed().as_secs_f64() * 1e3;
    let before = signature(&template).0;

    let mut cells = Vec::new();
    for analyze in [false, true] {
        for index in INDEX_STATES {
            let db = Db::memory();
            db.copy_from(&template);
            db.exec(index.sql());
            if analyze {
                db.exec("ANALYZE;");
            }
            let plan = plan(&db, &input);
            let mut runs = Vec::new();
            if index.timed() {
                for v in VARIANTS {
                    runs.push((v, measure(&db, v, &input, cap)));
                }
            }
            let sigs: Vec<_> = runs.iter().filter_map(|(_, r)| r.signature).collect();
            let mismatch = sigs.windows(2).any(|w| w[0] != w[1]);
            let deleted = sigs.first().map(|s| before - s.0);
            cells.push(Cell {
                analyze,
                index,
                plan,
                runs,
                deleted,
                mismatch,
            });
        }
    }
    ShapeReport {
        shape,
        desc,
        keys: k.len(),
        batches: input.batches.len(),
        build_ms,
        cells,
    }
}

// ---------------------------------------------------------------- report

fn fmt_run(r: &Run, cap: Duration) -> String {
    if r.capped {
        format!("> {} ms ⏱", cap.as_millis())
    } else if r.ms < 10.0 {
        format!("{:.1} ms", r.ms)
    } else {
        format!("{:.0} ms", r.ms)
    }
}

fn main() {
    let mut cap_ms: u64 = 2_000;
    let mut scale: f64 = 1.0;
    let mut threads = std::thread::available_parallelism().map_or(2, |n| n.get());
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let mut val = || args.next().expect("missing value");
        match a.as_str() {
            "--cap-ms" => cap_ms = val().parse().expect("--cap-ms N"),
            "--scale" => scale = val().parse().expect("--scale F"),
            "--threads" => threads = val().parse().expect("--threads N"),
            "--quick" => {
                scale = 0.25;
                cap_ms = 500;
            }
            "-h" | "--help" => {
                println!("planbench [--cap-ms N (2000)] [--scale F (1.0)] [--threads N (cores)] [--quick]");
                return;
            }
            other => panic!("unknown argument {other}"),
        }
    }
    let threads = threads.clamp(1, SHAPES.len());
    let cap = Duration::from_millis(cap_ms);
    let started = Instant::now();

    // Shapes are independent: distribute them over the worker threads.
    let mut reports: Vec<Option<ShapeReport>> = (0..SHAPES.len()).map(|_| None).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new(&mut reports);
    std::thread::scope(|scope| {
        let (next, results) = (&next, &results);
        for _ in 0..threads {
            scope.spawn(move || loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= SHAPES.len() {
                    break;
                }
                let r = run_shape(SHAPES[i], scale, cap);
                results.lock().unwrap()[i] = Some(r);
            });
        }
    });

    let version = unsafe { CStr::from_ptr(ffi::sqlite3_libversion()) }.to_string_lossy();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "# planbench — SQLite {version} (libsql-ffi 0.10.0)\n\ncap {cap_ms} ms per run · scale {scale} · {threads} thread(s)\n"
    );
    let mut mismatches = 0;
    // Worst slowdown of each variant against the fastest variant of the same cell.
    // (factor, is_lower_bound)
    let mut worst: Vec<(Variant, IndexState, f64, bool)> = Vec::new();
    for r in reports.into_iter().flatten() {
        let _ = writeln!(
            out,
            "## {}\n\n{} · {} keys in {} statement(s) · built in {:.0} ms\n",
            r.shape.name, r.desc, r.keys, r.batches, r.build_ms
        );
        let _ = write!(out, "| ANALYZE | index |");
        for v in VARIANTS {
            let _ = write!(out, " {} |", v.label());
        }
        let _ = writeln!(out, " deleted | same edges |");
        let _ = writeln!(out, "|---|---|{}---|---|", "---|".repeat(VARIANTS.len()));
        for c in r.cells.iter().filter(|c| c.index.timed()) {
            let _ = write!(
                out,
                "| {} | {} |",
                if c.analyze { "yes" } else { "no" },
                c.index.label()
            );
            let best = c
                .runs
                .iter()
                .filter(|(_, r)| !r.capped)
                .map(|(_, r)| r.ms)
                .fold(f64::INFINITY, f64::min);
            for (v, run) in &c.runs {
                let _ = write!(out, " {} |", fmt_run(run, cap));
                if !best.is_finite() {
                    continue; // every variant hit the cap: no reference in this cell
                }
                let factor = run.ms / best.max(0.1);
                match worst
                    .iter_mut()
                    .find(|(wv, wi, _, _)| wv == v && *wi == c.index)
                {
                    Some(w) => {
                        if factor > w.2 {
                            w.2 = factor;
                            w.3 = run.capped;
                        }
                    }
                    None => worst.push((*v, c.index, factor, run.capped)),
                }
            }
            if c.mismatch {
                mismatches += 1;
            }
            let _ = writeln!(
                out,
                " {} | {} |",
                c.deleted.map_or("–".into(), |d| d.to_string()),
                if c.mismatch { "**NO**" } else { "yes" }
            );
        }
        let _ = writeln!(out, "\nPlan of the PR statement:\n");
        for c in &r.cells {
            let _ = writeln!(
                out,
                "- ANALYZE {}, {}: {}",
                if c.analyze { "yes" } else { "no" },
                c.index.label(),
                c.plan
            );
        }
        let _ = writeln!(out);
    }
    let _ = writeln!(
        out,
        "## Worst slowdown against the fastest variant of the same cell\n"
    );
    let _ = writeln!(
        out,
        "| variant | fresh indexes | + (source, kind, line) |\n|---|---|---|"
    );
    for v in VARIANTS {
        let get = |i: IndexState| {
            worst
                .iter()
                .find(|(wv, wi, _, _)| *wv == v && *wi == i)
                .map_or("–".into(), |w| {
                    format!("{}{:.1}×", if w.3 { "> " } else { "" }, w.2)
                })
        };
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            v.label(),
            get(IndexState::Fresh),
            get(IndexState::SourceKindLine)
        );
    }
    let _ = writeln!(
        out,
        "\n⏱ = interrupted at the cap. Total wall time: {:.1} s. Result mismatches: {mismatches}.",
        started.elapsed().as_secs_f64()
    );
    print!("{out}");
    if mismatches > 0 {
        std::process::exit(2);
    }
}
