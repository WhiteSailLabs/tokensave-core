import sys, json, os
sys.argv=['x']; exec(open('/home/claude/planlab/plan.py').read().split('print("sqlite"')[0])
import sqlite3
out={}
for label,idx in [("fresh",FRESH),("migrated",MIGRATED),("nounique",NO_UNIQUE)]:
  for an in (1,0):
    c,keys=build(idx,analyze=bool(an))
    p=f"/home/claude/planlab/db_{label}_{an}.sqlite"
    if os.path.exists(p): os.remove(p)
    c.execute(f"VACUUM INTO '{p}'")
    out[p]=keys[:1000]
json.dump({k:[list(x) for x in v] for k,v in out.items()},open('/home/claude/planlab/keys.json','w'))
open('/home/claude/planlab/sql.json','w').write(json.dumps({"NEW":NEW_SQL,"OLD":OLD_SQL}))
