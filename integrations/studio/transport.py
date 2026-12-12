"""Private loopback app ingress, and a per-project sidecar with bounded persistence."""
import contextlib
import hashlib
import json
import os
from pathlib import Path
import re
import select
import socket
import socketserver
import sqlite3
import sys
import threading
from http.server import BaseHTTPRequestHandler,ThreadingHTTPServer

ID = r"[0-9a-f]{32}"
def pump(left,right):
    while True:
        ready,_,_=select.select([left,right],[],[],90)
        if not ready:return
        for src in ready:
            data=src.recv(65536)
            if not data:return
            (right if src is left else left).sendall(data)

class Proxy(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            self.request.settimeout(8)
            header=b''
            if self.server.public:
                while b'\r\n\r\n' not in header and len(header)<32768:
                    block=self.request.recv(4096)
                    if not block:return
                    header+=block
                head,sep,_=header.partition(b'\r\n\r\n')
                hosts=re.findall(rb'(?im)^host:\s*([^\s]+)\s*$',head)
                if not sep or len(hosts)!=1:return
                host=re.fullmatch(rb'samos-([0-9a-f]{32})\.gauter\.ru(?::443)?',hosts[0].lower())
                if not host:return
                folder=self.server.root/host[1].decode()/'live'
                rev=(folder/'current').read_text().strip()
                if not re.fullmatch(ID,rev):raise OSError()
                upstream=socket.socket(socket.AF_UNIX)
                address=str(self.server.root.parent/'ch'/(rev+'live')/'http.sock')
            else:
                upstream=socket.socket()
                address=('127.0.0.1',8080)
            with upstream:
                upstream.settimeout(8);upstream.connect(address)
                if header:upstream.sendall(header)
                pump(self.request,upstream)
        except (OSError,ValueError):
            with contextlib.suppress(OSError):self.request.sendall(b'HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n')

class LimitedThreads(socketserver.ThreadingMixIn):
    daemon_threads=True
    slots=threading.BoundedSemaphore(64)
    def process_request(self,request,address):
        if not self.slots.acquire(False):self.shutdown_request(request);return
        super().process_request(request,address)
    def process_request_thread(self,*args):
        try:super().process_request_thread(*args)
        finally:self.slots.release()

class Front(LimitedThreads,socketserver.TCPServer):
    allow_reuse_address=True
    public=True

class Bridge(LimitedThreads,socketserver.UnixStreamServer):
    public=False

class Data(BaseHTTPRequestHandler):
    def log_message(self,*args):pass
    def handle_one_request(self):
        self.connection.settimeout(5)
        return super().handle_one_request()
    def work(self):
        key=self.path.removeprefix('/kv/')
        if not self.path.startswith('/kv/') or not re.fullmatch(r'[a-zA-Z0-9_.-]{1,128}',key):return self.send_error(404)
        with contextlib.closing(sqlite3.connect('/store/data.sqlite',timeout=3)) as c,c:
            c.execute('PRAGMA max_page_count=4096')
            if self.command=='PUT':
                size=int(self.headers.get('Content-Length','-1'))
                if not 0<=size<=1048576:return self.send_error(413)
                body=self.rfile.read(size)
                if len(body)!=size:return self.send_error(400)
            c.execute('BEGIN IMMEDIATE' if self.command!='GET' else 'BEGIN')
            row=c.execute('SELECT value FROM kv WHERE name=?',(key,)).fetchone()
            version='"'+hashlib.sha256(row[0]).hexdigest()+'"' if row else None
            if (self.headers.get('If-Match') and self.headers['If-Match']!=version) or (self.headers.get('If-None-Match')=='*' and row):return self.send_error(412)
            if self.command=='GET':
                if not row:return self.send_error(404)
                body=row[0]
            elif self.command=='PUT':
                c.execute('INSERT OR REPLACE INTO kv VALUES(?,?)',(key,body))
                version='"'+hashlib.sha256(body).hexdigest()+'"';body=b''
            else:
                c.execute('DELETE FROM kv WHERE name=?',(key,));body=b''
            c.commit();self.send_response(200)
            if version:self.send_header('ETag',version)
            self.send_header('Content-Length',str(len(body)));self.end_headers();self.wfile.write(body)
    def run(self):
        try:self.work()
        except (ValueError,OSError,sqlite3.Error):self.send_error(507)
    do_GET=do_PUT=do_DELETE=run

if __name__=='__main__':
    if sys.argv[1]=='front':
        with Front(('127.0.0.1',18693),Proxy) as server:
            server.root=Path(sys.argv[2]);server.serve_forever()
    else:
        with contextlib.closing(sqlite3.connect('/store/data.sqlite')) as c:
            c.execute('CREATE TABLE IF NOT EXISTS kv(name TEXT PRIMARY KEY,value BLOB NOT NULL)')
        class Storage(LimitedThreads,ThreadingHTTPServer):pass
        service=Storage(('127.0.0.1',8081),Data)
        threading.Thread(target=service.serve_forever,daemon=True).start()
        path=Path('/channel/http.sock');path.unlink(missing_ok=True)
        with Bridge(str(path),Proxy) as server:server.serve_forever()
