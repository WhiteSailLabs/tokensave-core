import subprocess, glob
STAGED="""DELETE FROM edges WHERE id IN (
 WITH k(s,l,kd,nm) AS MATERIALIZED (SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]'),json_extract(value,'$[2]'),json_extract(value,'$[3]') FROM json_each(?1)),
      src(s) AS MATERIALIZED (SELECT DISTINCT s FROM k)
 SELECT e.id FROM src CROSS JOIN edges AS e ON e.source=src.s
   CROSS JOIN k ON k.s=e.source AND k.kd=e.kind AND k.l=e.line
   CROSS JOIN nodes AS n ON n.id=e.target AND n.name=k.nm
 WHERE e.resolved_by IS NOT NULL)"""
for p in sorted(glob.glob("fo_*_0.db"))+["skewed.db"]:
    keys = p+".keys" if p!="skewed.db" else "skewed.25k"
    out=subprocess.run(["c/bench",p,keys,STAGED],capture_output=True,text=True,timeout=900).stdout.strip()
    print(f"{p:16s} staged: {out}")
k=open("fo_1_0_0.db.keys").readline().strip()
print(subprocess.run(["c/eqp","fo_1_0_0.db",STAGED,k],capture_output=True,text=True).stdout)
