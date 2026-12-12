"""Publish an approved immutable HTML document via a single samoswallow project."""
import argparse
import fcntl
import hashlib
import hmac
import http.client
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time
from urllib.error import URLError
from urllib.parse import urlsplit
from urllib.request import build_opener, HTTPRedirectHandler, ProxyHandler, Request

class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self,*args):return None

HTTP=build_opener(ProxyHandler({}),NoRedirect())
def git(repo,*args):
    subprocess.run(['git','-c','core.hooksPath=/dev/null','-c','user.name=Samos publisher',
                    '-c','user.email=samos@localhost','-C',str(repo),*args],check=True,
                   stdin=subprocess.DEVNULL,stdout=subprocess.DEVNULL,timeout=20)

def initialize(repo):
    repo.mkdir(parents=True,exist_ok=True)
    if not (repo/'.git').is_dir():git(repo,'init','-b','main')
    for filename in ('Dockerfile','server.py','swallow.yaml'):
        shutil.copyfile(Path(__file__).with_name('recipe')/filename,repo/filename)
    (repo/'site').mkdir(exist_ok=True)
    (repo/'site/.gitkeep').touch()
    git(repo,'add','--','Dockerfile','server.py','swallow.yaml','site/.gitkeep')
    commit(repo)

def commit(repo):
    rc=subprocess.run(['git','-C',str(repo),'diff','--cached','--quiet'],timeout=10).returncode
    if rc==1:git(repo,'commit','-m','Publish mini-app revision')
    elif rc:raise RuntimeError('Cannot inspect publication repository')

def is_live(url,digest):
    try:
        with HTTP.open(url,timeout=5) as response:
            if response.headers.get_content_type()!='text/html':return False
            return hashlib.sha256(response.read(65537)).hexdigest()==digest
    except (OSError,URLError,http.client.HTTPException):return False

def publish(repo,config,doc):
    ident,html,digest=doc['id'],doc['html'].encode('utf-8'),doc['sha']
    if not re.fullmatch('[a-f0-9]{32}',ident) or not 1<=len(html)<=65536 or hashlib.sha256(html).hexdigest()!=digest:
        raise ValueError('Invalid document or digest')
    host=urlsplit(config['origin'])
    if host.scheme!='https' or host.netloc!=host.hostname or host.path or host.query or host.fragment:
        raise ValueError('Expected a dedicated HTTPS origin')
    url=config['origin']+'/a/'+ident+'/'
    with (repo/'.git/publish.lock').open('a') as lock:
        fcntl.flock(lock,fcntl.LOCK_EX)
        target=repo/'site'/(ident+'.html')
        if target.exists() and target.read_bytes()!=html:raise ValueError('Revision already exists with different content')
        if is_live(url,digest):return url
        if not target.exists():
            if sum(p.stat().st_size for p in (repo/'site').glob('*.html'))+len(html)>16*1024*1024:
                raise ValueError('Published site quota exceeded')
            temp=target.with_suffix('.tmp')
            temp.write_bytes(html);temp.replace(target)
        git(repo,'add','--','site/'+target.name);commit(repo)
        data=b'{"ref":"refs/heads/main"}'
        mac=hmac.new(config['secret'].encode(),data,hashlib.sha256).hexdigest()
        hook=urlsplit(config['hook'])
        if hook.scheme!='http' or hook.hostname!='127.0.0.1' or not re.fullmatch(r'/hooks/[1-9][0-9]*',hook.path):
            raise ValueError('Expected local samoswallow project hook')
        req=Request(config['hook'],data=data,headers={'Content-Type':'application/json','X-GitHub-Event':'push','X-Hub-Signature-256':'sha256='+mac})
        with HTTP.open(req,timeout=10) as response:
            if response.status!=202:raise ValueError('Deployment not accepted')
        deadline=time.monotonic()+120
        while time.monotonic()<deadline:
            if is_live(url,digest):return url
            time.sleep(2)
        raise TimeoutError('Build or HTTPS verification timed out')

def main():
    parser=argparse.ArgumentParser()
    parser.add_argument('action',choices=['init','publish'])
    parser.add_argument('repo',type=Path)
    parser.add_argument('--config',type=Path)
    args=parser.parse_args()
    if args.action=='init':initialize(args.repo);return
    if not args.config:parser.error('publish requires --config')
    doc=json.loads(sys.stdin.buffer.read(500000))
    print(publish(args.repo,json.loads(args.config.read_text()),doc),flush=True)

if __name__=='__main__':main()
