# Container studio

A local companion for Samos Assistant. The agent starts from an empty project and authors the source and tests. The assistant snapshots the workspace and invokes the trusted runner with one of a fixed set of actions. No application templates are bundled.

| Action | Result |
| --- | --- |
| check | Build the immutable revision with a platform Dockerfile and start a private container and sidecar. Verify GET / on port 8080. |
| test | Run the project's test.py or test.js in a disposable container. If the matching preview is up, tests share its private loopback network. |
| probe / logs | Fetch a local app path or read bounded container output. |
| stop-preview | Stop the private revision while preserving its project data. |
| deploy | After owner approval, stage a candidate, register its fixed origin via samoswallow's Caddy routes API, switch traffic and check public HTTPS. Restore the previous pointer if verification fails. |
| live-logs / stop | Inspect production output or stop the approved production revision. |

Each project has its own samos-<id>.gauter.ru host. The router listens on 127.0.0.1:18693 and reaches only the selected container through its dedicated Unix socket. The app has its own network namespace without external networking, a read-only image, bounded scratch space, cgroup limits and no Docker socket. Its sidecar forwards HTTP and provides per-environment persistent storage on loopback port 8081. GET/PUT/DELETE /kv/KEY support binary values, ETags, If-Match, and create-only If-None-Match: *. Store up to 1 MiB per value in a SQLite store limited to 16 MiB. Persist product-level data formats and implement end-user authentication in the app.

Python 3.12 and Node 22 are supported. The optional profiles installer adds locked Flask and Express/ws libraries to separate runtime images. An app opts in with studio.json containing a profile of flask or express, respectively. Platform installation resolves the libraries. Project builds perform a local COPY into the specified base image. The application's own Dockerfile is ordinary project data.

Install from the Samos Assistant checkout with deploy/install-studio.py pointing to this directory. The trusted runner is the only studio service that controls Docker and registers ingress. Dashboard access, project scope, approval, snapshots and operation history belong to the portal. The companion does not modify samoswallow's Rust daemon.
