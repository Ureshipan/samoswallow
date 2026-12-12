"""Offline publication acceptance with real Git and a local samoswallow hook fixture."""
import hashlib
import hmac
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import patch

import publish


class PublishTest(unittest.TestCase):
    def test_signed_release_and_retry(self):
        with tempfile.TemporaryDirectory() as work:
            repo = Path(work)/"source"
            publish.initialize(repo)
            html = '<html><button>+1</button></html>'
            ident = '1'*32
            sha = hashlib.sha256(html.encode()).hexdigest()
            document = {"id":ident, "html":html, "sha":sha}
            deliveries = []

            class Hook(BaseHTTPRequestHandler):
                def do_POST(self):
                    body = self.rfile.read(int(self.headers['Content-Length']))
                    mac = hmac.new(b'fixture',body,hashlib.sha256).hexdigest()
                    self.server.test.assertEqual(self.headers["X-Hub-Signature-256"],'sha256='+mac)
                    self.server.test.assertEqual(self.path,'/hooks/7')
                    deliveries.append(subprocess.check_output(
                        ['git','-C',repo,'show',f'HEAD:site/{ident}.html']))
                    self.send_response(202)
                    self.end_headers()

                def log_message(self, *_):
                    pass

            with HTTPServer(('127.0.0.1',0),Hook) as server:
                server.test = self
                threading.Thread(target=server.serve_forever,daemon=True).start()
                config = {'origin':'https://example.test','hook':f'http://127.0.0.1:{server.server_port}/hooks/7','secret':'fixture'}
                try:
                    def check_live(url, digest):
                        self.assertEqual(url,f'https://example.test/a/{ident}/')
                        return bool(deliveries) and hashlib.sha256(deliveries[-1]).hexdigest()==digest
                    with patch.object(publish,'is_live',check_live):
                        url = publish.publish(repo,config,document)
                        self.assertEqual(publish.publish(repo,config,document),url)
                        self.assertEqual(deliveries,[html.encode()])
                        other = '<html>different</html>'
                        with self.assertRaises(ValueError):
                            publish.publish(repo,config,{**document,'html':other,'sha':hashlib.sha256(other.encode()).hexdigest()})
                        with self.assertRaises(ValueError):
                            publish.publish(repo,config,{**document,'id':'../recipe'})
                finally:
                    server.shutdown()


if __name__ == '__main__':
    unittest.main()
