import sqlite3, json, random, os, sys
DDL="""CREATE TABLE nodes(id TEXT PRIMARY KEY, kind TEXT NOT NULL, name TEXT NOT NULL, qualified_name TEXT NOT NULL);
CREATE TABLE edges(id INTEGER PRIMARY KEY AUTOINCREMENT, source TEXT NOT NULL, target TEXT NOT NULL, kind TEXT NOT NULL, line INTEGER, resolved_by INTEGER);
CREATE INDEX idx_nodes_name ON nodes(name);
CREATE INDEX idx_edges_source_kind ON edges(source, kind);
CREATE INDEX idx_edges_target_kind ON edges(target, kind);
CREATE INDEX idx_edges_kind ON edges(kind);
CREATE UNIQUE INDEX idx_edges_unique ON edges(source, target, kind, COALESCE(line, -1));"""
def make(path, dist, NN=20000, NE=120000, seed=1):
    random.seed(seed)
    if os.path.exists(path): os.remove(path)
    c=sqlite3.connect(path); c.executescript(DDL)
    if dist=="skewed":   # realistic: 30% of nodes share 20 popular names (new, run, open...)
        pop=[f"p{i}" for i in range(20)]
        names=[random.choice(pop) if random.random()<0.3 else f"f{i}" for i in range(NN)]
    else:                # PR-like: every name shared by exactly two nodes
        names=[f"f{i//2}" for i in range(NN)]
    c.executemany("INSERT INTO nodes VALUES(?,?,?,?)",[(f"n{i}","function",names[i],f"q{i}") for i in range(NN)])
    # callers have ~20-200 outgoing edges, lines 1..2000
    E=set()
    callers=[f"n{i}" for i in range(0,NN,4)]
    while len(E)<NE:
        s=random.choice(callers); t=random.randrange(NN)
        E.add((s,f"n{t}",random.choice(["calls"]*4+["uses"]),random.randrange(1,2000),None if random.random()<0.05 else 1))
    c.executemany("INSERT INTO edges(source,target,kind,line,resolved_by) VALUES(?,?,?,?,?)",sorted(E))
    c.commit(); c.execute("ANALYZE"); c.commit()
    keys=sorted({(s,l,k,names[int(t[1:])]) for (s,t,k,l,_) in E})
    with open(path+".keys","w") as f:
        for i in range(0,len(keys),1000): f.write(json.dumps([list(x) for x in keys[i:i+1000]])+"\n")
    print(path,len(keys),"keys")
make("/home/claude/planlab/skewed.db","skewed")
make("/home/claude/planlab/pairs.db","pairs")
