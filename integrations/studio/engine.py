"""Fixed Docker operations for immutable studio revisions. No shell or Docker socket in workloads."""
import contextlib
import http.client
import io
import json
import os
from pathlib import Path
import re
import socket
import shutil
import subprocess
import tarfile
import time
from urllib import request,parse
from http.cookiejar import CookieJar

ROOT=Path(os.environ['STUDIO_ROOT'])
BASE=json.loads((ROOT/'images.json').read_text())
SAFE=['--read-only','--cap-drop=ALL','--security-opt=no-new-privileges','--pids-limit=64',
      '--memory=160m','--memory-swap=160m','--cpus=0.5','--tmpfs','/tmp:rw,nosuid,nodev,size=24m,mode=1777',
      '--log-opt','max-size=256k','--log-opt','max-file=1','--ulimit','nofile=256:256']
ID=re.compile('[a-f0-9]{32}')
PATH=re.compile(r'(?:[a-zA-Z0-9_-][a-zA-Z0-9_.-]{0,63}/){0,5}[a-zA-Z0-9_-][a-zA-Z0-9_.-]{0,80}')
LANG={'python':('python','main.py','test.py'),'node':('node','main.js','test.js')}

def docker(*args,data=None,check=True,timeout=40):
    proc=subprocess.run(['/usr/bin/docker',*map(str,args)],input=data,env={**os.environ,"DOCKER_BUILDKIT":"0"},stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=timeout)
    out=proc.stdout[-6500:].decode(errors='replace')
    if check and proc.returncode:raise ValueError(out[-3000:])
    return out.strip()

def image(project,rev,lang,files):
    tag='samos-studio/'+project+':'+rev
    if docker('image','ls','--quiet',tag):return tag
    if not isinstance(files,dict) or not 1<=len(files)<=64 or sum(len(s.encode()) for s in files.values())>512000:raise ValueError('Invalid source bundle')
    archive=io.BytesIO()
    with tarfile.open(fileobj=archive,mode='w') as bundle:
        def add(path,data):
            entry=tarfile.TarInfo(path);entry.size=len(data);entry.mode=0o444
            bundle.addfile(entry,io.BytesIO(data))
        profile=lang
        if 'studio.json' in files:
            settings=json.loads(files['studio.json'])
            if not isinstance(settings,dict):raise ValueError('studio.json must be an object')
            profile=settings.get('profile',lang)
            if profile not in (lang,{'python':'flask','node':'express'}[lang]) or profile not in BASE:
                raise ValueError('Unknown or unavailable runtime profile')
        base='samos-studio-base:'+profile
        if docker('image','inspect','--format','{{.Id}}',base)!=BASE[profile]:raise ValueError('Pinned runtime image changed')
        recipe=f'FROM {base}\nWORKDIR /app\nCOPY src/ /app/\nUSER 65534:65534\n'
        add('Dockerfile',recipe.encode())
        for path,body in files.items():
            if not PATH.fullmatch(path):raise ValueError('Invalid source path')
            add('src/'+path,body.encode())
    docker('build','--network=none','--pull=false','--label','samos.studio='+project,'-t',tag,'-',data=archive.getvalue(),timeout=90)
    return tag

def names(project,lane,rev):
    app='samos-studio-'+project+'-'+lane+'-'+rev
    return app,app+'-io'

def remove(project,lane,rev):
    if ID.fullmatch(rev):
        for name in reversed(names(project,lane,rev)):docker('rm','-f',name,check=False)

def probe(channel,path):
    if not isinstance(path,str) or not path.startswith('/') or path.startswith('//') or len(path)>512 or any(ord(x)<32 for x in path):raise ValueError('Invalid app path')
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(4);sock.connect(str(channel/'http.sock'))
        conn=http.client.HTTPConnection('localhost',timeout=4);conn.sock=sock
        conn.request('GET',path,headers={'Host':'localhost','Connection':'close'})
        response=conn.getresponse()
        return {'status':response.status,'body':response.read(3000).decode(errors='replace')}

def ensure_route(project):
    host='samos-'+project+'.gauter.ru'
    base='http://127.0.0.1:5066';target='127.0.0.1:18693'
    http=request.build_opener(request.ProxyHandler({}),request.HTTPCookieProcessor(CookieJar()))
    password=(ROOT/'ingress.password').read_text().strip()
    http.open(base+'/login',parse.urlencode({'password':password}).encode(),timeout=8).close()
    with http.open(base+'/api/caddy/routes',timeout=8) as r:routes=json.load(r)
    for route in routes:
        if route['host']==host:
            if route['upstream']!=target:raise ValueError('Ingress route belongs to another service')
            return
    req=request.Request(base+'/api/caddy/routes',data=json.dumps({'host':host,'upstream':target}).encode(),headers={'Content-Type':'application/json'})
    http.open(req,timeout=20).close()

def live_check(project):
    host='samos-'+project+'.gauter.ru'
    deadline=time.monotonic()+35
    while time.monotonic()<deadline:
        conn=http.client.HTTPSConnection(host,timeout=4)
        try:
            conn.request('GET','/',headers={'Connection':'close'})
            if 200<=conn.getresponse().status<400:return
        except (OSError,http.client.HTTPException):pass
        finally:conn.close()
        time.sleep(1)
    raise ValueError('Public HTTPS readiness failed')

def resources(project,lane,old):
    if shutil.disk_usage(ROOT).free<2*1024**3:raise ValueError('Insufficient free disk space')
    if not old and len(docker('ps','-q','--filter','label=samos.studio.lane='+lane).splitlines())>=4:
        raise ValueError('Four deployments are already active in this lane')

def retire_images(project,keep):
    repo='samos-studio/'+project
    tags=docker('image','ls',repo,'--format','{{.Tag}}').splitlines()
    for tag in tags[4:]:
        if tag!=keep and ID.fullmatch(tag):
            docker('image','rm',repo+':'+tag,check=False)

def operate(op,project,rev,lang,files,path='/'):
    if lang=='compose':
        import importlib.util
        spec=importlib.util.spec_from_file_location('studio_compose',Path(__file__).with_name('compose_engine.py'))
        module=importlib.util.module_from_spec(spec);spec.loader.exec_module(module)
        return module.operate(op,project,rev,files,path)
    if not ID.fullmatch(project) or not ID.fullmatch(rev) or lang not in LANG:raise ValueError('Invalid project')
    lane='live' if op in ('deploy','stop','live-logs') else 'dev'
    folder=ROOT/'apps'/project/lane
    folder.mkdir(parents=True,exist_ok=True)
    pointer=folder/'current'
    old=pointer.read_text().strip() if pointer.exists() else ''
    exe,main,test=LANG[lang]
    if op=='diagnose':
        findings=[]
        if main not in files:findings.append({'severity':'error','code':'entrypoint.missing','file':main,'message':'Missing runtime entry point.'})
        if test not in files:findings.append({'severity':'warning','code':'test.missing','file':test,'message':'No application test for this revision.'})
        return {'passed':main in files,'diagnostics':findings}
    if op=='status':
        result={}
        for env in ('dev','live'):
            active=ROOT/'apps'/project/env/'current'
            revision=active.read_text().strip() if active.is_file() else ''
            state='stopped'
            if ID.fullmatch(revision):
                app,side=names(project,env,revision)
                states=[docker('inspect','--format','{{.State.Status}}',name,check=False) for name in (app,side)]
                state='running' if states==['running','running'] else 'unavailable'
            result[env]={'state':state,'revision':revision or None}
        return result
    if op in ('stop','stop-preview'):
        if old:
            if op=='stop' and rev!=old:raise ValueError('Live revision changed; confirm the current version')
            pointer.unlink(missing_ok=True);remove(project,lane,old)
        return {'state':'stopped'}
    if op in ('logs','live-logs'):
        target=old if op=='live-logs' else rev
        if not target:raise ValueError('No deployment')
        return {'logs':docker('logs','--tail','50',names(project,lane,target)[0],check=False)}
    channel=ROOT/'ch'/(rev+lane)
    if op=='probe':
        if old!=rev:raise ValueError('Start this revision in preview first')
        return probe(channel,path)
    if op not in ('test','check','deploy'):raise ValueError('Unknown operation')
    resources(project,lane,old)
    tag=image(project,rev,lang,files)
    retire_images(project,rev)
    if op=='test':
        if test not in files:raise ValueError('Write '+test+' first')
        cname='samos-studio-test-'+project
        docker('rm','-f',cname,check=False)
        try:
            network='container:'+names(project,lane,rev)[0] if old==rev else 'none'
            docker('run','-d','--network='+network,*SAFE,'--name',cname,tag,exe,test)
            code=docker('wait',cname,timeout=30)
            return {'passed':code=='0','exit':code,'logs':docker('logs','--tail','50',cname)}
        finally:docker('rm','-f',cname,check=False)
    if main not in files:raise ValueError('Missing '+main)
    channel.mkdir(parents=True,exist_ok=True)
    data=folder/'store';data.mkdir(exist_ok=True)
    app,side=names(project,lane,rev)
    if old==rev:
        try:
            if probe(channel,'/')['status']<400:
                if lane=='live':ensure_route(project);live_check(project)
                return {'state':'ready','revision':rev}
        except OSError:pass
    remove(project,lane,rev)
    try:
        restart=['--restart=unless-stopped'] if lane=='live' else []
        docker('run','-d','--network=none',*SAFE,*restart,'--label','samos.studio.lane='+lane,'--name',app,'-e','PORT=8080','-e','PYTHONUNBUFFERED=1',tag,exe,main)
        docker('run','-d','--network=container:'+app,*SAFE,*restart,'--name',side,'--user',f'{os.getuid()}:{os.getgid()}',
               '-v',str(channel)+':/channel','-v',str(data)+':/store','-v',str(Path(__file__).with_name('transport.py'))+':/transport.py:ro',
               BASE['python'],'python','-IB','/transport.py','side')
        deadline=time.monotonic()+15
        ready=False
        while time.monotonic()<deadline:
            try:ready=200<=probe(channel,'/')['status']<400
            except (OSError,http.client.HTTPException):pass
            if ready or docker('inspect','--format','{{.State.Running}}',app)!='true':break
            time.sleep(.25)
        if not ready:raise ValueError('GET / did not pass readiness before the deadline')
        if lane=='live':ensure_route(project)
        tmp=pointer.with_suffix('.next');tmp.write_text(rev);tmp.replace(pointer)
        if lane=='live':live_check(project)
    except Exception as exc:
        if pointer.exists() and pointer.read_text().strip()==rev:
            if old and old!=rev:
                tmp=pointer.with_suffix('.next');tmp.write_text(old);tmp.replace(pointer)
            else:pointer.unlink(missing_ok=True)
        logs=docker('logs','--tail','35',app,check=False)
        remove(project,lane,rev)
        raise ValueError(f'{exc}\n{logs}'[-4500:]) from exc
    if old and old!=rev:remove(project,lane,old)
    return {'state':'ready','revision':rev,'url':('https://samos-'+project+'.gauter.ru/' if lane=='live' else None)}
