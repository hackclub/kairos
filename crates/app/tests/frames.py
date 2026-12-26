# frames.py DIR [COUNT]: made-up frames for today and two days before, COUNT of them today
import hashlib,io,json,math,os,sys,datetime as D
from PIL import Image,ImageDraw
out,n=sys.argv[1],int(sys.argv[2]) if len(sys.argv)>2 else 58
now=D.datetime.now().replace(microsecond=0)
SHIP=['....2....','...222...','...212...','..22122..','..21112..','.2221222.','222333222','2.23332.2','...4.4...']
INK={'1':'#8fd3ff','2':'#e6e4f0','3':'#a297f5','4':'#ff8fab'}
def paint(i,of):
    p=Image.new('RGB',(960,600),'#3b3b42'); d=ImageDraw.Draw(p)
    d.rectangle((0,0,960,26),fill='#2c2c33'); d.rectangle((0,26,44,600),fill='#33333a'); d.rectangle((760,26,960,600),fill='#33333a')
    for k in range(9): d.rectangle((12,44+k*38,32,64+k*38),fill='#5a5a66' if k!=2 else '#a297f5')
    for k in range(24): d.rectangle((776+k%6*28,44+k//6*28,798+k%6*28,66+k//6*28),fill=f'hsl({k*15},70%,65%)')
    for k in range(4): d.rectangle((776,380+k*44,944,416+k*44),fill='#44444d')
    d.rectangle((168,62,636,530),fill='#1d1633')
    px=[(x,y,c) for y,r in enumerate(SHIP) for x,c in enumerate(r) if c!='.']
    for x,y,c in px[:max(1,round(len(px)*i/of))]: d.rectangle((168+x*52,62+y*52,219+x*52,113+y*52),fill=INK[c])
    for x in range(10): d.line((168+x*52,62,168+x*52,530),fill='#2e2758'); d.line((168,62+x*52,636,62+x*52),fill='#2e2758')
    d.rectangle((170+i*37%460,560,178+i*37%460,568),fill='#ffffff'); return p
def model(i):
    p=Image.new('RGB',(960,620),'#393939'); d=ImageDraw.Draw(p); d.rectangle((0,0,960,24),fill='#232323'); d.rectangle((730,24,960,620),fill='#2b2b2b')
    for k in range(12): d.rectangle((746,44+k*30,944,64+k*30),fill='#3d3d3d')
    for k in range(-9,24): d.line((k*60,620,365+(k*60-365)*.3,300),fill='#474747')
    pts=[(365+math.cos(i/14+a)*170*s,330+math.sin(i/14+a)*62*s+y) for s,y in ((1,110),(.62,-110)) for a in (0,1.571,3.142,4.712)]
    for f,c in (((0,1,5,4),'#7d74d8'),((1,2,6,5),'#8f87e4'),((2,3,7,6),'#6a61c4'),((3,0,4,7),'#a297f5')):
        if sum(pts[j][1] for j in f[:2])>690: d.polygon([pts[j] for j in f],fill=c,outline='#1d1633')
    d.polygon([pts[j] for j in (4,5,6,7)],fill='#c9c4ea',outline='#1d1633'); return p
def day(back,count,parts):
    t=now-D.timedelta(days=back,seconds=30*count); folder=f'{out}/frames/{(now-D.timedelta(days=back)).date()}'; os.makedirs(folder,exist_ok=True); i=0
    with open(folder+'/frames.jsonl','w') as f:
        for app,project,share in parts:
            m=round(count*share)
            for k in range(m):
                b=io.BytesIO(); (paint(k%200,min(m,200)) if app=='krita' else model(k)).save(b,'JPEG',quality=70); h=hashlib.sha256(b.getvalue()+str((i,back)).encode()).hexdigest()
                e=dict(ts=(t+D.timedelta(seconds=30*i)).timestamp(),kind='frame',app=app,change=0.0 if k%9==5 else round(.02+k%7*.013,3),front=30.0)
                if project: e['project']=project
                if k%9!=5: e['picture']=h; open(f'{folder}/{h}.jpg','wb').write(b.getvalue())
                f.write(json.dumps(e)+'\n'); i+=1
day(0,n,[('krita',None,.4),('blender','ada/platformer',.6)]); day(1,31,[('krita','ada/portfolio',1)]); day(4,12,[('blender','ada/platformer',1)])
json.dump(dict(apps=[],share=['ada/platformer']),open(out+'/frames.json','w'))
