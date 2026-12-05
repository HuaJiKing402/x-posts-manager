"""端到端冒烟测试：对着一个运行中的、指向空夹具目录的实例走一遍全部主要路径。

用法：python scripts/e2e.py <界面地址> <夹具目录> <xpm-config.json 路径>
前提：先用 make_fixtures.py 生成夹具、起假媒体服务器、用 XPM_ROOT=<夹具>/root1 启动程序。
会改动夹具目录里的文件，不要对着真实存档目录跑。
"""
import json, os, sys, time, urllib.request, urllib.error
BASE=sys.argv[1].rstrip('/')
E=os.path.normpath(sys.argv[2])
def P(*a): return os.path.join(E,*a)
R1=P('root1'); R2=P('root2')
CFG=sys.argv[3]
if os.path.exists(P('root1','_data','posts.json')):
    print('root1 里已经有库索引，请换一个干净的夹具目录'); sys.exit(2)
opener=urllib.request.build_opener(urllib.request.ProxyHandler({}))
fails=[]
def call(method,path,body=None,headers=None,raw=False):
    data=None if body is None else json.dumps(body).encode()
    req=urllib.request.Request(BASE+path,data=data,method=method)
    req.add_header('content-type','application/json')
    for k,v in (headers or {}).items(): req.add_header(k,v)
    try:
        r=opener.open(req,timeout=30); code=r.status; hdrs=dict(r.headers); payload=r.read()
    except urllib.error.HTTPError as e:
        code=e.code; hdrs=dict(e.headers); payload=e.read()
    if raw: return code,hdrs,payload
    try: return code,json.loads(payload or b'null')
    except Exception: return code,payload[:80]
def check(name,cond,detail=''):
    print(('PASS ' if cond else 'FAIL ')+name+((' :: '+str(detail)) if (detail and not cond) else ''))
    if not cond: fails.append(name)
ID={'p1':'2111000000000000001','p2':'2111000000000000002','p3':'2111000000000000003','p4':'2111000000000000004'}
COVER=os.path.getsize(P('mock','cover.png'))

c,r=call('POST','/api/import',{'path':P('likes.json')}); check('import parsed 4 / added 4',c==200 and r['parsed']==4 and r['added']==4,r)
check('index backup written once', len([f for f in os.listdir(P('root1','_data')) if f.startswith('import-')])==1, os.listdir(P('root1','_data')))
c,r=call('POST','/api/import',{'path':P('likes.json')}); check('re-import adds 0 and no extra backup',r['added']==0 and len([f for f in os.listdir(P('root1','_data')) if f.startswith('import-')])==1,r)
t=time.time(); c,r=call('GET','/api/state'); dt=time.time()-t
check('state 4 posts',c==200 and len(r['posts'])==4,r if c!=200 else '')
check('state dl all 0, no dir leak', all(p['dl']==0 for p in r['posts']) and 'dir' not in r['posts'][0])
print('   state latency %.1f ms'%(dt*1000))
c,r=call('POST','/api/download',{'ids':list(ID.values())}); check('download queued 4 (text-only included), skipped 0',r.get('queued')==4 and r.get('skipped')==0,r)
for _ in range(300):
    c,p=call('GET','/api/progress')
    if not p['busy']: break
    time.sleep(0.2)
jobs={j['post_id']:j for j in p['jobs']}
check('p2 job = error with reason', jobs.get(ID['p2'],{}).get('status')=='error' and 'HTTP 404' in jobs[ID['p2']]['error'],jobs)
check('done jobs are not sent anymore', ID['p1'] not in jobs and ID['p4'] not in jobs and ID['p3'] not in jobs,jobs)
c,posts=call('GET','/api/posts?ids='+ID['p1']+','+ID['p2']+','+ID['p3']+','+ID['p4'])
Q={x['id']:x for x in posts}
check('p1 dl 3/3 with md', Q[ID['p1']]['dl']==3 and Q[ID['p1']]['md'], Q[ID['p1']])
check('p1 cover registered as local thumb', Q[ID['p1']]['thumbs'][2].endswith('_03_thumb.jpg'), Q[ID['p1']]['thumbs'])
check('p2 dl 0, md still written (marks missing media)', Q[ID['p2']]['dl']==0 and Q[ID['p2']]['md'])
check('p3 text-only got a note', Q[ID['p3']]['md'] and Q[ID['p3']]['dl']==0, Q[ID['p3']])
check('p4 big file 40MB + cover', Q[ID['p4']]['bytes']==40*1024*1024+COVER, Q[ID['p4']]['bytes'])
d=P('root1','alice','status')
names=sorted(os.listdir(d))
print('   alice/status:',names)
check('no .part / .tmp leftovers', not any('.part' in n or '.tmp' in n for n in names), names)
md=open(os.path.join(d,ID['p1']+'.md'),encoding='utf-8').read()
check('md has real sizes (computed AFTER download)', '![图片 1（0.0 MB）]' in md and '- [▶ 视频 3（0.3 MB）]' in md, md)
check('md text kept verbatim incl. [[wiki|link]]', '[[wiki|link]]' in md and '<tags>' in md)
idx=open(P('root1','index.md'),encoding='utf-8').read()
check('index.md wikilink sanitized', '[[alice/status/'+ID['p1']+'|first post with two **photos** & <tags>' in idx, idx)
check('index.md one pipe per entry', idx.count('[[')==idx.count('|') and idx.count('|')==4, idx)
for path,exp,name in [('/api/thumb/'+ID['p1']+'/0',200,'thumb photo 0 (official small)'),('/api/thumb/'+ID['p1']+'/2',200,'thumb video cover'),('/api/thumb/'+ID['p2']+'/0',404,'thumb dead link -> 404'),('/api/thumb/'+ID['p1']+'/9',404,'thumb out of range')]:
    c,h,b=call('GET',path,raw=True); check(name,c==exp and (exp!=200 or h.get('content-type','').startswith('image')),(c,h.get('content-type')))
check('miss marker written for dead thumb', os.path.exists(P('root1','_data','thumbs',ID['p2']+'_01.miss')))
c,h,b=call('GET','/files/alice/status/'+ID['p1']+'_01.png',raw=True); check('/files serves image',c==200 and b[:4]==b'\x89PNG',(c,len(b)))
c,h,b=call('GET','/files/dave/status/'+ID['p4']+'_01.mp4',headers={'Range':'bytes=100-199'},raw=True); check('/files supports Range (206)',c==206 and len(b)==100,(c,len(b)))
c,h,b=call('GET','/files/../xpm-instance.json',raw=True); check('path traversal blocked',c in (403,404),c)
c,h,b=call('GET','/app.js',raw=True); check('/app.js served with CSP + nosniff',c==200 and "script-src 'self' 'unsafe-eval'" in h.get('content-security-policy','') and 'nosniff' in h.get('x-content-type-options',''), (c,h.get('content-security-policy')))
c,h,b=call('GET','/vendor/vue.js',raw=True); check('/vendor/vue.js served',c==200 and len(b)==157924,(c,len(b)))
c,r=call('POST','/api/download',{'ids':[ID['p1']]},headers={'Origin':'https://evil.example'}); check('cross-origin write rejected (403)',c==403,(c,r))
c,r=call('POST','/api/cancel',{},headers={'Origin':BASE}); check('same-origin write allowed',c==200 and r['ok'],(c,r))
c,h,b=call('GET','/api/state',headers={'Host':'evil.example:80'},raw=True); check('non-loopback Host rejected',c==403,c)
c,r=call('POST','/api/sync',{'text':"curl 'https://x.com/i/api/graphql/Q/Bookmarks?variables=%7B%7D&features=%7B%7D' -H 'cookie: auth_token=a; ct0=b'"}); check('sync rejects non-Likes cURL',c==400 and '不是点赞列表' in r['error'],r)
c,r=call('GET','/api/health'); check('health endpoint',c==200 and r.get('ok'),(c,r))
c,r=call('POST','/api/delete',{'ids':[ID['p3']]}); check('delete text-only post ok',c==200 and r['ok'],r)
c,r=call('POST','/api/delete',{'ids':[ID['p1']]}); check('delete p1 files',c==200 and r['removed']>=4,r)
c,posts=call('GET','/api/posts?ids='+ID['p1']); check('p1 dl 0 after delete',posts[0]['dl']==0 and not posts[0]['md'],posts[0]['dl'])
os.makedirs(P('root2','eve','status'),exist_ok=True); open(P('root2','eve','status','x.txt'),'w').write('hi')
c,r=call('POST','/api/root',{'path':E.replace('\\','//')+'//root2'}); check('root switch ok + normalized',c==200 and r['root']==R2,r)
c,h,b=call('GET','/files/eve/status/x.txt',raw=True); check('/files follows NEW root without restart (old bug)',c==200 and b==b'hi',(c,b))
c,r=call('GET','/api/state'); check('state root updated, posts empty for new root',r['root']==R2 and r['posts']==[],r['root'])
c,r=call('POST','/api/root',{'path':R1}); check('switch back to root1',c==200 and r['root']==R1 and len(call('GET','/api/state')[1]['posts'])==4,r)
cfg=json.load(open(CFG,encoding='utf-8'))
check('config root saved normalized', cfg['root']==R1,cfg)
print('RESULT:', 'ALL PASS' if not fails else 'FAILED %d: %s'%(len(fails),fails))
