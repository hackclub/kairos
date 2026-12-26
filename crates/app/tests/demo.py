# demo.py DIR: a made-up week of logs that ends now, for looking at the screens
import json,sys,random,datetime as D,os
out=sys.argv[1]; os.makedirs(out,exist_ok=True); now=D.datetime.now().replace(microsecond=0)
ev=[]
def add(t,kind,project=None,harness=None,**k):
    e=dict(v=1,ts=t.timestamp(),kind=kind,**k)
    if project: e['project']=project
    if harness: e['harness']=harness
    ev.append(e)
def session(day,start,mins,project,harness,seed,style='agent',editor='vscode'):
    r=random.Random(seed); t=D.datetime.combine(day,D.time(0))+D.timedelta(minutes=start); end=t+D.timedelta(minutes=mins); sid=f's{seed}'; nf=0
    t0=t; m=lambda n:D.timedelta(minutes=n); files=[f'src/{x}.ts' for x in ['player','level','enemy','input','save','audio','menu','hud','tiles','camera','main','net']]
    while t<end:
        if style=='agent':
            add(t,'focus',project,**{'class':'agent_terminal'})
            w=r.randint(20,70); t+=m(r.uniform(1,2.5)); add(t,'prompt',project,harness,words=w,pasted=False,session=sid)
            run=r.uniform(1.5,5); add(t,'agent_start',project,harness,session=sid); add(t+m(run*.6),'agent_edit',project,harness,session=sid,path=files[nf%r.randint(5,12)],added=9,removed=2); nf+=1
            t+=m(run); add(t,'reply_done',project,harness,session=sid,reply_words=r.randint(150,420),tools=4,files_changed=1)
            t+=m(r.uniform(1,2.5))
        if style=='editor' or r.random()<.6:
            add(t,'focus',project,**{'class':'editor'}); n=r.randint(1,4) if style=='agent' else r.randint(4,9)
            for i in range(n): add(t+m(i+.5),'heartbeat',project,at=(t+m(i+.5)).timestamp(),editor=editor,path=files[(nf+i)%4],write=True)
            t+=m(n)
        if r.random()<.7: add(t,'focus',project,**{'class':'testing'}); t+=m(r.randint(1,3))
        if r.random()<.12: add(t,'commit',project,sha=f'{seed:x}{len(ev):x}',files=2,added=20,removed=3,via='commit')
    stop=min(t,end) if t>end else t
    add(stop,'focus',None,**{'class':'other'})
    x=t0+m(1)
    while x<=stop: add(x,'present',input='fffffffffffffff'); x+=m(1)
T=now.date(); d=lambda n:T-D.timedelta(days=n); nowm=now.hour*60+now.minute
P,B,W='ada/platformer','ada/discord-bot','ada/portfolio'
plan=[(605,75,P,'claude-code','agent'),(705,45,P,None,'editor'),(850,110,B,'codex','agent'),(1035,125,P,'opencode','agent')]
last=plan[-1][0]+plan[-1][1]; shift=nowm-last+3
for i,(s,n,p,h,st) in enumerate(plan):
    if s+shift>=0: session(T,s+shift,n,p,h,11+i,st)
for i,(dd,s,n,p,h,st) in enumerate([(6,840,95,W,None,'editor'),(5,600,140,P,'claude-code','agent'),(5,900,45,B,'codex','agent'),(4,700,125,P,'opencode','agent'),(3,660,150,B,'codex','agent'),(3,1000,50,W,None,'editor'),(1,630,190,P,'claude-code','agent')]): session(d(dd),s,n,p,h,50+i,st)
ev.sort(key=lambda e:e['ts']); by={}
for e in ev:
    if e['ts']<=now.timestamp()+90: by.setdefault(D.date.fromtimestamp(e['ts']),[]).append(e)
for k,v in by.items(): open(f'{out}/events-{k}.jsonl','w').write(''.join(json.dumps(e)+'\n' for e in v))
print({str(k):len(v) for k,v in by.items()})
