# Own rules, written from the PR text, not from its code.
import json, re, sys
eps=[json.loads(l) for l in open(sys.argv[1])]
par=open(sys.argv[2]).read().split("\n")[:-1]; head=open(sys.argv[3]).read().split("\n")[:-1]
assert len(eps)==len(par)==len(head),(len(eps),len(par),len(head))
pat=re.compile(r"[^:/]*:([0-9]+)/([1-9][0-9]*)",re.A)
st=dict(no_path=0,no_path_same=0,ids_ok=0,ids_match=0,bad_path=0,bad_refused=0,parent_path_accept=0,not_wss=0); bad=[]
legacy={e:p for e,p in zip(eps,par)}
for e,p,h in zip(eps,par,head):
    if h.startswith("Err")==False and not re.fullmatch(r"wss://[A-Za-z0-9-]{1,63}\.discord\.media(:\d+)?(/[1-9]\d*)?/\?v=8",h,re.A): st["not_wss"]+=1; bad.append((e,h))
    if "/" not in e:
        st["no_path"]+=1
        if p==h: st["no_path_same"]+=1
        else: bad.append((e,p,h))
        continue
    if not p.startswith("Err"): st["parent_path_accept"]+=1
    m=pat.fullmatch(e); base=e.split("/")[0]
    b=legacy.get(base)
    if m and int(m[2])<2**64 and b and not b.startswith("Err"):
        st["ids_ok"]+=1; want=b.replace("/?v=8","/%s/?v=8"%m[2])
        if h==want: st["ids_match"]+=1
        else: bad.append((e,want,h))
    elif b is None and m: st["bad_path"]+=1; bad.append((e,"no base in corpus",h)) if not h.startswith("Err") else st.__setitem__("bad_refused",st["bad_refused"]+1)
    else:
        st["bad_path"]+=1
        if h.startswith("Err"): st["bad_refused"]+=1
        else: bad.append((e,"want Err",h))
print("endpoints",len(eps),json.dumps(st)); print("mismatches",len(bad)); [print(repr(b)) for b in bad[:20]]
