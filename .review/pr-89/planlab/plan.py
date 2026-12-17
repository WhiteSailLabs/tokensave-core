import sqlite3, json, random, time, sys
random.seed(7)
NODES_DDL="""CREATE TABLE nodes(id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, qualified_name TEXT NOT NULL);
CREATE TABLE edges(id INTEGER PRIMARY KEY AUTOINCREMENT, source TEXT NOT NULL, target TEXT NOT NULL, kind TEXT NOT NULL, line INTEGER, resolved_by INTEGER);"""
FRESH="""CREATE INDEX idx_nodes_name ON nodes(name);
CREATE INDEX idx_nodes_lower_name ON nodes(lower(name));
CREATE INDEX idx_edges_source_kind ON edges(source, kind);
CREATE INDEX idx_edges_target_kind ON edges(target, kind);
CREATE INDEX idx_edges_kind ON edges(kind);
CREATE UNIQUE INDEX idx_edges_unique ON edges(source, target, kind, COALESCE(line, -1));"""
MIGRATED=FRESH+"\nCREATE INDEX idx_edges_source ON edges(source);\nCREATE INDEX idx_edges_target ON edges(target);"
NO_UNIQUE=FRESH.replace("CREATE UNIQUE INDEX idx_edges_unique ON edges(source, target, kind, COALESCE(line, -1));","")
NEW_SQL="""DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k
 JOIN edges AS e ON e.source = json_extract(k.value,'$[0]') AND e.kind = json_extract(k.value,'$[2]') AND e.line = json_extract(k.value,'$[1]')
 JOIN nodes AS n ON n.id = e.target AND n.name = json_extract(k.value,'$[3]')
 WHERE e.resolved_by IS NOT NULL)"""
OLD_SQL="""DELETE FROM edges WHERE source = ?1 AND line = ?2 AND kind = ?3 AND resolved_by IS NOT NULL AND target IN (SELECT id FROM nodes WHERE name = ?4)"""
# Variant B: force driving by (source, kind) using CROSS JOIN ordering, name checked via PK lookup
SK_SQL="""DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k
 CROSS JOIN edges AS e ON e.source = json_extract(k.value,'$[0]') AND e.kind = json_extract(k.value,'$[2]') AND e.line = json_extract(k.value,'$[1]')
 CROSS JOIN nodes AS n ON n.id = e.target AND n.name = json_extract(k.value,'$[3]')
 WHERE e.resolved_by IS NOT NULL)"""
def build(idx, nn=11000, ne=30000, analyze=True):
    c=sqlite3.connect(":memory:"); c.executescript(NODES_DDL)
    names=[f"f{i}" for i in range(3000)]+["new","run","open","execute"]*50
    nodes=[(f"n{i}","function",random.choice(names),f"q{i}") for i in range(nn)]
    c.executemany("INSERT INTO nodes VALUES(?,?,?,?)",nodes)
    E=set()
    while len(E)<ne:
        s=f"n{random.randrange(nn)}"; t=f"n{random.randrange(nn)}"; E.add((s,t,random.choice(["calls","calls","calls","uses"]),random.randrange(1,400),random.choice([1,2,None])))
    c.executemany("INSERT INTO edges(source,target,kind,line,resolved_by) VALUES(?,?,?,?,?)",list(E))
    c.executescript(idx)
    if analyze: c.execute("ANALYZE")
    name={r[0]:r[1] for r in c.execute("SELECT id,name FROM nodes")}
    return c,[ (s,l,k,name[t]) for (s,t,k,l,_) in E]
def plan(c,sql,p):
    return [r[3] for r in c.execute("EXPLAIN QUERY PLAN "+sql,p)]
print("sqlite",sqlite3.sqlite_version)
for label,idx in [("fresh",FRESH),("migrated",MIGRATED),("no_unique(bulk-load interrupted)",NO_UNIQUE)]:
  for an in (True,False):
    c,keys=build(idx,analyze=an)
    j=json.dumps([list(k) for k in keys[:1000]])
    print(f"\n== {label} ANALYZE={an}")
    print(" PR  :"," | ".join(plan(c,NEW_SQL,(j,))))
    print(" OLD :"," | ".join(plan(c,OLD_SQL,keys[0])))
    print(" SK  :"," | ".join(plan(c,SK_SQL,(j,))))
