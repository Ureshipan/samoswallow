-- Per-port protocol and fixed external port.
--
-- `protocol` ('tcp' | 'udp') comes from the manifest. UDP ports cannot be
-- proxied by Caddy, so they are only reachable via their external port.
-- `external_port`, previously a single app-level setting that applied to the
-- primary port only, now lives on the port row so ANY port can be published
-- directly on 0.0.0.0. The old `apps.external_port` column is kept as a seed
-- for apps whose port rows haven't been created yet (never deployed since the
-- multi-port migration); it is no longer user-editable.
ALTER TABLE app_ports ADD COLUMN protocol TEXT NOT NULL DEFAULT 'tcp';
ALTER TABLE app_ports ADD COLUMN external_port INTEGER;

UPDATE app_ports SET external_port =
    (SELECT external_port FROM apps WHERE apps.id = app_ports.app_id)
WHERE idx = 0;
