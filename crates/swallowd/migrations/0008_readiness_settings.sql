-- Operator-controlled readiness policy, applied to future deploys/rollbacks.
ALTER TABLE apps ADD COLUMN readiness_timeout_secs INTEGER NOT NULL DEFAULT 180;
ALTER TABLE apps ADD COLUMN readiness_path_override TEXT;
