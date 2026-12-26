# kept.py DIR WHAT..: what kairosd has of today's frames, for the click tests
import datetime,json,pathlib,sys,urllib.request
folder,what,*args=pathlib.Path(sys.argv[1]),*sys.argv[2:]
today=str(datetime.date.today()); kept=folder/'frames'/today
def day(): return json.load(urllib.request.urlopen((folder/'frames-page').read_text().strip()+'day/'+today))
def frames(): return [l for l in map(json.loads,open(kept/'frames.jsonl')) if l['kind']=='frame' and 'picture' in l]
if what=='pictures': print(len(list(kept.glob('*.jpg'))))
if what=='nth': print(frames()[int(args[0])]['picture'])
if what=='time': print(next(datetime.datetime.fromtimestamp(f['ts']).strftime('%H:%M:%S') for f in frames() if f['picture']==args[0]))
# Where a project is in the list of them, "Other…" after the last.
if what=='row': p=day()['projects']; print(p.index(args[0]) if args[0] in p else len(p))
if what=='project': print(next((f['project'] or 'none' for f in day()['frames'] if f['picture']==args[0]),'gone'))
# The newest event of a kind.
if what=='wrote':
    all=[e for f in sorted(folder.glob('events-*.jsonl')) for e in map(json.loads,open(f)) if e['kind']==args[0]]
    print(*[v if isinstance(v,str) else ','.join(v) for v in (all[-1][k] for k in args[1:])] if all else [])
