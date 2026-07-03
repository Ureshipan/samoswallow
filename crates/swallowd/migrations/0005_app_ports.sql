-- Per-port subdomains. Each container port an app declares in swallow.yaml
-- gets its own third-level domain. Rows are synced from the manifest on every
-- deploy: the first port defaults to the app's own domain, extra ports default
-- to `<domain><port>` (e.g. `my-app9090`). The domain is user-editable and
-- edits survive redeploys.
CREATE TABLE IF NOT EXISTS app_ports (
    app_id         INTEGER NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    container_port INTEGER NOT NULL,
    domain         TEXT NOT NULL,
    -- position in the manifest's `ports` list (0 = primary port)
    idx            INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (app_id, container_port)
);

-- JSON object mapping container port -> published host port for every port of
-- the instance, e.g. '{"3000":49152,"9090":49153}'. The old single `host_port`
-- column keeps the primary port's host port for older rows and direct links.
ALTER TABLE instances ADD COLUMN host_ports TEXT;
