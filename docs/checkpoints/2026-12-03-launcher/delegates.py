import json,subprocess
from pathlib import Path
ops=Path(__file__).resolve().parents[3]/"target/orchestrator"
roles=[p.parent.name for p in ops.glob("*/run.json")]
leads={str(json.loads(p.read_text()).get("pid")) for p in ops.glob("*/run.json")}
out=subprocess.check_output(["ps","-ww","-Ao","pid=,args="],text=True)
found=[]
for line in out.splitlines():
    a=line.split()
    if len(a)<4 or not any(arg.endswith("/bin/agent") or arg=="agent" for arg in a[1:3]) or "--model" not in a: continue
    if a[0] in leads: continue
    w=a[a.index("--workspace")+1] if "--workspace" in a else "?"
    s=Path(w).name
    role=next((r for r in sorted(roles,key=len,reverse=True) if s==r or s.startswith(r+"-")),None)
    if not role: continue
    found.append((role,s,a[a.index("--model")+1],a[0]))
seen=ops/"delegate-evidence.json"
record=json.loads(seen.read_text()) if seen.exists() else {}
for r,s,m,pid in found:
    record.setdefault(r,{})[s]=[m,pid]
tmp=seen.with_suffix(".tmp")
tmp.write_text(json.dumps(record));tmp.replace(seen)
print("Observed swaths:", ", ".join(sorted(record)),"| Live CLI subagents:",len(found))
for r,s,m,pid in sorted(found): print(r,s,m,pid)
