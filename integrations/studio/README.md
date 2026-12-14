# Container studio

A local companion for Samos Assistant. The agent starts from an empty project and authors the source and tests. The assistant snapshots the workspace and invokes the trusted runner with one of a fixed set of actions. No application templates are bundled.

| Action | Result |
| --- | --- |
| diagnose | Inspect the revision without building it. Return errors, warnings, locations and the selected HTTP endpoint. |
| check | Build the immutable revision with a platform Dockerfile and start a private container and sidecar. Verify GET / on port 8080. |
| test | Run the project's test.py or test.js in a disposable container. If the matching preview is up, tests share its private loopback network. |
| probe / logs | Fetch a local app path or read bounded container output. |
| stop-preview | Stop the private revision while preserving its project data. |
| deploy | After owner approval, stage a candidate, register its fixed origin via samoswallow's Caddy routes API, switch traffic and check public HTTPS. Restore the previous pointer if verification fails. |
| live-logs / stop | Inspect production output or stop the approved production revision. |

Each project has its own samos-<id>.gauter.ru host. The router listens on 127.0.0.1:18693 and reaches only the selected container through its dedicated Unix socket. The app has its own network namespace without external networking, a read-only image, bounded scratch space, cgroup limits and no Docker socket. Its sidecar forwards HTTP and provides per-environment persistent storage on loopback port 8081. GET/PUT/DELETE /kv/KEY support binary values, ETags, If-Match, and create-only If-None-Match: *. Store up to 1 MiB per value in a SQLite store limited to 16 MiB. Persist product-level data formats and implement end-user authentication in the app.

Python 3.12 and Node 22 are supported. The optional profiles installer adds locked Flask and Express/ws libraries to separate runtime images. An app opts in with studio.json containing a profile of flask or express, respectively. Platform installation resolves the libraries. Project builds perform a local COPY into the specified base image. The application's own Dockerfile is ordinary project data.

Install from the Samos Assistant checkout with deploy/install-studio.py pointing to this directory. The trusted runner is the only studio service that controls Docker and registers ingress. Dashboard access, project scope, approval, snapshots and operation history belong to the portal. The companion does not modify samoswallow's Rust daemon.

## Dockerfile and multi-service Compose projects

Set the studio runtime to `compose`. Supply a Dockerfile or compose.yaml and optionally a studio.json such as `{"service":"web","port":3000,"health":"/health","test":["npm","test"]}`. The guest builds each local service and records the image IDs of built and pulled services. Preview and production reuse those IDs. A bare Dockerfile receives a persistent volume at /data. Compose named volumes are mapped to subdirectories of one bounded filesystem per project and environment. Compose supports up to eight services and one public HTTP entry point. User-specified networks are private. Raw host mounts, host networking, devices, external volumes and privileged mode are rejected.

The normal samoswallow API creates a native app, builds its trusted HTTP relay from a local read-only Git service and manages its route and instances. The native app has one configured data directory mounted at /project. Its relay leases the matching revision from a Unix socket in that directory. Workload code executes inside a separate QEMU VM. Stopping the last ingress instance releases the guest stack. An owner-approved rollback starts the older image set with current data. A failed upgrade restores the snapshot taken while the previous stack was stopped.

Install with `python deploy/install-studio.py --compose /path/to/integrations/studio` from the Assistant checkout. The guest installer uses the current readable Debian kernel and initrd, an Alpine filesystem, QEMU, socat, OpenSSH and git. KVM is optional. The SSH, registry proxy and read-only Git transports bind host loopback only. The VM uses restricted user networking and a project-data file share. Its 14 GiB system disk and the 1 GiB per project/environment data disks are sparse. Stop workloads and the VM before cold-copying these disks.

The acceptance fixture at `tests/verify_ntfy.py` deploys unmodified ntfy behind HAProxy. Run it against a disposable loopback-only samoswallow instance using base domain studio.test and a separate Caddy instance: `python3 tests/verify_ntfy.py --panel-port 18715 --http-port 18717`. The test panel needs the locally configured studio login, an independent database, and a disjoint range of app/build/instance IDs when sharing host Docker. It checks private readiness, native deploy/update/stop/rollback, message persistence, binary attachments and isolation between preview and production. It stops both environments on success. Its data is kept under the printed fixture ID.

### Guest startup

After mounting the application disks, the guest starts Docker and waits for
its API before resuming the saved releases. If Docker exits with an error
during startup, the guest retries after ten seconds. The shutdown script
disables retries before stopping Docker and unmounting the disks.

When an existing release is still warming up, Studio waits for Compose and
the HTTP health check with `--no-recreate`. The current release, previous
release and rollback snapshot stay in place. Check `/var/log/docker.log`
and `/var/log/studio-resume.log` inside the guest for startup failures.

For managed Studio hosts named `samos-<32 hex digits>`, Caddy opens a
fresh HTTP connection to the relay per request. This prevents a request
after an idle period from using a connection already closed by the guest.
Browser connections to Caddy can still use keep-alive.

### Deployment diagnostics

Compose runs the same diagnostic pass for `diagnose`, `check` and `deploy`. Configuration errors stop the operation. Advisory findings accompany the build and readiness result, including the diagnostic log on failure. Each finding includes a severity and a stable code. A service, source file and line are included when known.

For any language, the optional `studio.json` field `"storagePaths":{"web":["/data/uploads","/data/application.db"]}` declares paths that must persist. The closest enclosing mount must be writable. For conventional final-stage `WORKDIR` and `COPY . .`, the checker also recognizes literal SQLite opens in Python and JavaScript. Dynamic paths and production persistence need application-level tests.
