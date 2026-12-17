import sqlite3, json, os, subprocess, random
random.seed(3)
DDL=open('gen.py').read().split('DDL="""')[1].split('"""')[0]
J0="json_extract(k.value,'$[0]')";J1="json_extract(k.value,'$[1]')";J2="json_extract(k.value,'$[2]')";J3="json_extract(k.value,'$[3]')"
Q={
"PR (as is)":f"DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k JOIN edges AS e ON e.source={J0} AND e.kind={J2} AND e.line={J1} JOIN nodes AS n ON n.id=e.target AND n.name={J3} WHERE e.resolved_by IS NOT NULL)",
"CROSS source-first":f"DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k CROSS JOIN edges AS e ON e.source={J0} AND e.kind={J2} AND e.line={J1} CROSS JOIN nodes AS n ON n.id=e.target AND n.name={J3} WHERE e.resolved_by IS NOT NULL)",
"CROSS name-first":f"DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k CROSS JOIN nodes AS n ON n.name={J3} CROSS JOIN edges AS e ON e.source={J0} AND e.target=n.id AND e.kind={J2} AND e.line={J1} WHERE e.resolved_by IS NOT NULL)",
}
IDX="CREATE INDEX idx_edges_source_kind_line ON edges(source, kind, line);"
def make(path, popular, analyze, extra=""):
    if os.path.exists(path): os.remove(path)
    c=sqlite3.connect(path); c.executescript(DDL)
    # one high fan-out caller "c" with 5000 call edges on distinct lines
    if popular:   # targets share 10 popular names (500 nodes each)
        names=[f"p{i%10}" for i in range(5000)]
    else:
        names=[f"u{i}" for i in range(5000)]
    nodes=[("c","function","caller","c")]+[(f"t{i}","function",names[i],f"q{i}") for i in range(5000)]
    c.executemany("INSERT INTO nodes VALUES(?,?,?,?)",nodes)
    c.executemany("INSERT INTO edges(source,target,kind,line,resolved_by) VALUES(?,?,?,?,1)",[("c",f"t{i}","calls",i+1) for i in range(5000)])
    # background graph: 20k other edges so stats are not trivial
    c.executemany("INSERT OR IGNORE INTO nodes VALUES(?,?,?,?)",[(f"b{i}","function",f"b{i}",f"b{i}") for i in range(5000)])
    c.executemany("INSERT INTO edges(source,target,kind,line,resolved_by) VALUES(?,?,?,?,1)",[(f"b{random.randrange(5000)}",f"b{random.randrange(5000)}","calls",j) for j in range(20000)])
    c.executescript(extra)
    if analyze: c.execute("ANALYZE")
    c.commit()
    keys=[["c",i+1,"calls",names[i]] for i in range(5000)]
    open(path+".keys","w").write(json.dumps(keys)+"\n")
for popular in (False,True):
  for analyze in (False,True):
    for idx in ("",IDX):
      p=f"/home/claude/planlab/fo_{int(popular)}_{int(analyze)}_{int(bool(idx))}.db"
      make(p,popular,analyze,idx)
      print(f"\n# fan-out caller 5000 edges | names={'popular(10x500)' if popular else 'unique'} | ANALYZE={analyze} | idx(source,kind,line)={bool(idx)}")
      for n,q in Q.items():
        out=subprocess.run(["c/bench",p,p+".keys",q],capture_output=True,text=True,timeout=900).stdout.strip()
        print(f"   {n:20s} {out}")
