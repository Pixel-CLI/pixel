# SPDX-FileCopyrightText: The Pixel contributors
# SPDX-License-Identifier: MIT

# Per-arm token breakdown of one `arena.sh run-set --agent claude` set. The token table reads each arm's
# main transcript only, the receipt's total_tokens scope, and asserts the two agree. The billed $ line adds
# the arm's subagents (eval/lib/usage.py), as the account pays for them, and names their tokens beside it.
import json, sys, glob, os, collections
d=sys.argv[1]; K=('input_tokens','cache_creation_input_tokens','cache_read_input_tokens','output_tokens')
tot={a:collections.Counter() for a in ('pixel','no-pixel')}; seen_roll=collections.Counter(); rows=[]
for f in sorted(glob.glob(d+'/*.receipt.json')):
    r=json.load(open(f)); row=[r['case'] if isinstance(r.get('case'),str) else os.path.basename(f).split('.')[0]]
    for a in ('no-pixel','pixel'):
        arm=r['arms'][a]; p=arm.get('rollout'); seen_roll[p]+=1
        last={}
        for line in open(p):
            try: e=json.loads(line)
            except: continue
            m=e.get('message') or {}
            if e.get('type')=='assistant' and m.get('usage'): last[m.get('id')]=m['usage']
        c=collections.Counter({k:sum(u.get(k,0) or 0 for u in last.values()) for k in K})
        c['calls']=len(arm.get('tool_calls') or []); c['total']=sum(c[k] for k in K); c['turns']=len(last)
        assert c['total']==(arm.get('tokens') or {}).get('total_tokens'), (f,a,c['total'],arm.get('tokens'))
        tot[a]+=c; row.append(c)
    rows.append(row)
assert max(seen_roll.values())==1, 'shared transcript across cases'
print('tokens: main transcript of each arm, subagents excluded')
print(f"{'case':16}{'no-pixel total':>15}{'pixel total':>13}{'delta':>8}   fresh(in+write+out) np→px")
for name,np,px in rows:
    fr=lambda c:c['input_tokens']+c['cache_creation_input_tokens']+c['output_tokens']
    print(f"{name:16}{np['total']:15,}{px['total']:13,}{100*(px['total']/np['total']-1):+7.0f}%   {fr(np):,}→{fr(px):,}")
for a in ('no-pixel','pixel'): print(a, dict(tot[a]))
np,px=tot['no-pixel'],tot['pixel']
pct=lambda b,a:f"{100*(a/b-1):+7.1f}%" if b else ('   +0.0%' if not a else '     n/a')
for k in K+('total','calls','turns'): print(f"{k:30}{np[k]:12,}{px[k]:12,}{pct(np[k],px[k])}")
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '..', '..', 'eval', 'lib'))
import usage
ses={a:[usage.session(json.load(open(f))['arms'][a]['rollout']) for f in sorted(glob.glob(d+'/*.receipt.json'))] for a in tot}
usd={a:[s['usd'] for s in ses[a]] for a in ses}
sub={a:sum(sum(s['tokens'].values()) for s in ses[a])-tot[a]['total'] for a in ses}
print(f"subagent tokens (billed, not in the table): {sub['no-pixel']:,} -> {sub['pixel']:,}")
if all(v is not None for a in usd for v in usd[a]):
    b,p=sum(usd['no-pixel']),sum(usd['pixel'])
    print(f"billed $ (main + subagents, prices {usage.PRICES_AS_OF}): {b:.4f} -> {p:.4f} ({100*(p/b-1):+.1f}%)")
else: print('billed $ (main + subagents): unavailable, a model has no listed price')
