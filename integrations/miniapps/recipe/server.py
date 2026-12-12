"""Static mini-app origin. Generated documents are only ever sent to browsers."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import re

CSP = ("sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; "
       "style-src 'unsafe-inline'; img-src data:; connect-src 'none'; "
       "form-action 'none'; base-uri 'none'; frame-ancestors 'none'")
class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        path=self.path.partition('?')[0]
        if path=='/healthz':
            body,mime=b'ok','text/plain'
        else:
            match=re.fullmatch(r'/a/([0-9a-f]{32})/',path)
            if not match:return self.send_error(404)
            try:body=(Path('/srv/site')/(match[1]+'.html')).read_bytes()
            except FileNotFoundError:return self.send_error(404)
            mime='text/html; charset=utf-8'
        self.send_response(200)
        for key,value in {'Content-Type':mime,'Content-Length':str(len(body)),
                          'Content-Security-Policy':CSP,'X-Content-Type-Options':'nosniff',
                          'Cache-Control':'no-store','Referrer-Policy':'no-referrer',
                          'Permissions-Policy':'camera=(), microphone=(), geolocation=()'}.items():
            self.send_header(key,value)
        self.end_headers()
        if self.command!='HEAD':self.wfile.write(body)
    do_HEAD=do_GET

if __name__=='__main__':ThreadingHTTPServer(('0.0.0.0',8080),Handler).serve_forever()
