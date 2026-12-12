# Deployment configuration for unmodified upstream ntfy behind HAProxy.
import json


def files(ver="one"):
    return {
        "compose.yaml": """services:
  web:
    build: .
    ports: ["8097"]
    depends_on:
      - notifications
  notifications:
    image: binwiederhier/ntfy:v2.38.4
    command: ["serve", "--listen-http=:8080", "--cache-file=/data/messages.db", "--attachment-cache-dir=/data/uploads", "--base-url=http://localhost:8097"]
    volumes: ["messages:/data"]
volumes:
  messages: {}
""",
        "Dockerfile": "FROM haproxy:3.2-alpine\nCOPY proxy.cfg /usr/local/etc/haproxy/haproxy.cfg\n",
        "proxy.cfg": f"""global
    maxconn 64
defaults
    mode http
    timeout connect 3s
    timeout client 15s
    timeout server 15s
frontend public
    bind :8097
    http-response set-header X-Studio-Version {ver}
    default_backend application
backend application
    server app notifications:8080
""",
        "studio.json": json.dumps(
            {
                "service": "web",
                "port": 8097,
                "health": "/v1/health",
                "test": ["haproxy", "-c", "-f", "/usr/local/etc/haproxy/haproxy.cfg"],
            }
        ),
    }
