-- Old builds deliberately keep NULL snapshots: their original configuration
-- cannot be reconstructed safely from the app's latest manifest.
ALTER TABLE builds ADD COLUMN manifest TEXT;
ALTER TABLE builds ADD COLUMN image_id TEXT;

CREATE TABLE proxy_routes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    host TEXT NOT NULL UNIQUE COLLATE NOCASE,
    upstream TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
