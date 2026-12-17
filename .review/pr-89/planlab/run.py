import subprocess, shutil, json
J0="json_extract(k.value,'$[0]')";J1="json_extract(k.value,'$[1]')";J2="json_extract(k.value,'$[2]')";J3="json_extract(k.value,'$[3]')"
V={
"PR (as is)": f"DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k JOIN edges AS e ON e.source={J0} AND e.kind={J2} AND e.line={J1} JOIN nodes AS n ON n.id=e.target AND n.name={J3} WHERE e.resolved_by IS NOT NULL)",
"force source_kind": f"DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k CROSS JOIN edges AS e INDEXED BY idx_edges_source_kind ON e.source={J0} AND e.kind={J2} AND e.line={J1} CROSS JOIN nodes AS n ON n.id=e.target AND n.name={J3} WHERE e.resolved_by IS NOT NULL)",
"force name->unique": f"DELETE FROM edges WHERE id IN (SELECT e.id FROM json_each(?1) AS k CROSS JOIN nodes AS n INDEXED BY idx_nodes_name ON n.name={J3} CROSS JOIN edges AS e INDEXED BY idx_edges_unique ON e.source={J0} AND e.target=n.id AND e.kind={J2} AND e.line={J1} WHERE e.resolved_by IS NOT NULL)",
}
NEWIDX="CREATE INDEX IF NOT EXISTS idx_edges_source_kind_line ON edges(source, kind, line); ANALYZE;"
for db in ["skewed","pairs"]:
    print(f"\n### {db}")
    for name,sql in V.items():
        out=subprocess.run(["c/bench",f"{db}.db",f"{db}.db.keys",sql],capture_output=True,text=True).stdout.strip()
        print(f"  {name:22s} {out}")
    shutil.copy(f"{db}.db",f"{db}_idx.db")
    out=subprocess.run(["c/bench",f"{db}_idx.db",f"{db}.db.keys",V["PR (as is)"],NEWIDX],capture_output=True,text=True).stdout.strip()
    print(f"  {'PR + idx(src,kind,line)':22s} {out}")
    keys=open(f"{db}.db.keys").readline().strip()
    for f,label in [(f"{db}.db","plan"),(f"{db}_idx.db","plan+idx")]:
        p=subprocess.run(["c/eqp",f,V["PR (as is)"],keys],capture_output=True,text=True).stdout.strip()
        print(f"  {label}: {p}")
