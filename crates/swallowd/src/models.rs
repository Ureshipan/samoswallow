use rand::Rng;
use serde::Serialize;
use sqlx::SqlitePool;

/// Generate a random alphanumeric token of the given length.
pub fn random_token(len: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| rng.sample(rand::distributions::Alphanumeric) as char)
        .collect()
}

/// An App: a git repo plus its manifest. A template instances are created from.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct App {
    pub id: i64,
    pub owner_id: i64,
    pub name: String,
    pub repo_url: String,
    pub default_branch: String,
    pub domain: String,
    pub manifest: Option<String>,
    /// Secret used to verify incoming push webhooks (HMAC-SHA256).
    pub webhook_secret: Option<String>,
    /// Legacy app-level fixed external port. Superseded by the per-port
    /// `app_ports.external_port`; kept only to seed the primary port's row the
    /// first time it is created (apps that predate per-port settings).
    pub external_port: Option<i64>,
    /// Absolute host directory bind-mounted into every instance for persistent
    /// data (databases, uploads…). `None` => no mount.
    pub data_dir: Option<String>,
    /// Path the data directory appears at inside the container. Defaults to
    /// `/data` when empty; only meaningful when `data_dir` is set.
    pub mount_path: Option<String>,
    /// Max wait for a candidate container; applies to deploy and rollback.
    pub readiness_timeout_secs: i64,
    /// Optional HTTP path in place of the repository manifest's healthcheck.
    pub readiness_path_override: Option<String>,
    pub created_at: String,
}

impl App {
    pub async fn list(db: &SqlitePool, owner_id: i64) -> sqlx::Result<Vec<App>> {
        sqlx::query_as::<_, App>(
            "SELECT id, owner_id, name, repo_url, default_branch, domain, manifest, \
             webhook_secret, external_port, data_dir, mount_path, readiness_timeout_secs, readiness_path_override, created_at \
             FROM apps WHERE owner_id = ? ORDER BY created_at DESC, id DESC",
        )
        .bind(owner_id)
        .fetch_all(db)
        .await
    }

    /// Every app across all owners. Used by startup reconciliation, which runs
    /// before any per-request owner context exists.
    pub async fn list_all(db: &SqlitePool) -> sqlx::Result<Vec<App>> {
        sqlx::query_as::<_, App>(
            "SELECT id, owner_id, name, repo_url, default_branch, domain, manifest, \
             webhook_secret, external_port, data_dir, mount_path, readiness_timeout_secs, readiness_path_override, created_at \
             FROM apps ORDER BY id",
        )
        .fetch_all(db)
        .await
    }

    pub async fn get(db: &SqlitePool, id: i64) -> sqlx::Result<App> {
        sqlx::query_as::<_, App>(
            "SELECT id, owner_id, name, repo_url, default_branch, domain, manifest, \
             webhook_secret, external_port, data_dir, mount_path, readiness_timeout_secs, readiness_path_override, created_at \
             FROM apps WHERE id = ?",
        )
        .bind(id)
        .fetch_one(db)
        .await
    }

    pub async fn create(
        db: &SqlitePool,
        owner_id: i64,
        name: &str,
        repo_url: &str,
        default_branch: &str,
        domain: &str,
        data_dir: Option<&str>,
        mount_path: Option<&str>,
    ) -> sqlx::Result<App> {
        let secret = random_token(40);
        let id = sqlx::query(
            "INSERT INTO apps \
             (owner_id, name, repo_url, default_branch, domain, webhook_secret, data_dir, mount_path) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(owner_id)
        .bind(name)
        .bind(repo_url)
        .bind(default_branch)
        .bind(domain)
        .bind(&secret)
        .bind(data_dir)
        .bind(mount_path)
        .execute(db)
        .await?
        .last_insert_rowid();

        App::get(db, id).await
    }

    pub async fn delete(db: &SqlitePool, id: i64) -> sqlx::Result<bool> {
        sqlx::query("DELETE FROM app_ports WHERE app_id = ?")
            .bind(id)
            .execute(db)
            .await?;
        let affected = sqlx::query("DELETE FROM apps WHERE id = ?")
            .bind(id)
            .execute(db)
            .await?
            .rows_affected();
        Ok(affected > 0)
    }

    /// Change the app's primary domain label (kept in sync with the primary
    /// port's row in `app_ports`).

    /// Set (or clear, with `None`) the persistent data mount for an app. An
    /// empty `mount_path` falls back to `/data` at run time.
    pub async fn set_data_mount(
        db: &SqlitePool,
        id: i64,
        data_dir: Option<&str>,
        mount_path: Option<&str>,
    ) -> sqlx::Result<()> {
        sqlx::query("UPDATE apps SET data_dir = ?, mount_path = ? WHERE id = ?")
            .bind(data_dir)
            .bind(mount_path)
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    pub async fn set_readiness(
        db: &SqlitePool,
        id: i64,
        timeout_secs: i64,
        path_override: Option<&str>,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE apps SET readiness_timeout_secs=?, readiness_path_override=? WHERE id=?",
        )
        .bind(timeout_secs)
        .bind(path_override)
        .bind(id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Resolved (host, container) bind mount for this app, if configured.
    pub fn data_mount(&self) -> Option<(String, String)> {
        let host = self
            .data_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let target = self
            .mount_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("/data");
        Some((host.to_string(), target.to_string()))
    }
}

/// A routable container port of an app with its own third-level domain.
///
/// The set of rows mirrors the `ports` list of the app's manifest and is
/// synced on every deploy; the `domain` label is user-editable and edits
/// survive redeploys.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct AppPort {
    pub app_id: i64,
    pub container_port: i64,
    pub domain: String,
    /// Position in the manifest's `ports` list (0 = primary port).
    pub idx: i64,
    /// "tcp" or "udp", synced from the manifest. UDP ports get no Caddy route.
    pub protocol: String,
    /// Fixed host port to publish this port on (bound to 0.0.0.0). `None` =>
    /// random localhost port, reachable through Caddy only. User-editable;
    /// survives redeploys. Applied on the next deploy.
    pub external_port: Option<i64>,
}

impl AppPort {
    /// All routable ports of an app in manifest order (primary first).
    pub async fn list_for_app(db: &SqlitePool, app_id: i64) -> sqlx::Result<Vec<AppPort>> {
        sqlx::query_as::<_, AppPort>(
            "SELECT app_id, container_port, domain, idx, protocol, external_port \
             FROM app_ports WHERE app_id = ? ORDER BY idx, container_port",
        )
        .bind(app_id)
        .fetch_all(db)
        .await
    }

    pub async fn get(
        db: &SqlitePool,
        app_id: i64,
        container_port: i64,
    ) -> sqlx::Result<Option<AppPort>> {
        sqlx::query_as::<_, AppPort>(
            "SELECT app_id, container_port, domain, idx, protocol, external_port \
             FROM app_ports WHERE app_id = ? AND container_port = ?",
        )
        .bind(app_id)
        .bind(container_port)
        .fetch_optional(db)
        .await
    }

    /// Bring the `app_ports` rows in line with the manifest's port list.
    ///
    /// New ports get a default domain (the app's own domain for the first
    /// port, `<domain><port>` for the rest); existing rows keep their —
    /// possibly user-edited — domain. Returns the resulting rows in manifest
    /// order plus the container ports that were dropped from the manifest (so
    /// the caller can retire their Caddy routes).
    pub async fn plan(
        db: &SqlitePool,
        app: &App,
        ports: &[crate::manifest::PortSpec],
    ) -> anyhow::Result<Vec<AppPort>> {
        let existing = Self::list_for_app(db, app.id).await?;
        let mut planned: Vec<AppPort> = Vec::new();
        for (idx, spec) in ports.iter().enumerate() {
            let port = i64::from(spec.container);
            let previous = existing.iter().find(|p| p.container_port == port);
            let domain = previous.map(|p| p.domain.clone()).unwrap_or_else(|| {
                if idx == 0 {
                    app.domain.clone()
                } else {
                    format!("{}{}", app.domain, port)
                }
            });
            crate::api::validate_subdomain(&domain).map_err(|e| anyhow::anyhow!("{e}"))?;
            let taken: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM app_ports WHERE domain=? AND app_id!=? \
                 UNION ALL SELECT 1 FROM apps WHERE domain=? AND id!=?)",
            )
            .bind(&domain)
            .bind(app.id)
            .bind(&domain)
            .bind(app.id)
            .fetch_one(db)
            .await?;
            anyhow::ensure!(
                !taken && !planned.iter().any(|p| p.domain == domain),
                "domain '{domain}' is already in use; change the app/port domain before deploying"
            );
            planned.push(AppPort {
                app_id: app.id,
                container_port: port,
                domain,
                idx: idx as i64,
                protocol: spec.protocol.clone(),
                external_port: previous.map(|p| p.external_port).unwrap_or_else(|| {
                    if idx == 0 {
                        app.external_port
                    } else {
                        None
                    }
                }),
            });
        }
        Ok(planned)
    }

    pub async fn replace(
        conn: &mut sqlx::SqliteConnection,
        app_id: i64,
        ports: &[AppPort],
    ) -> sqlx::Result<()> {
        sqlx::query("DELETE FROM app_ports WHERE app_id=?")
            .bind(app_id)
            .execute(&mut *conn)
            .await?;
        for p in ports {
            sqlx::query("INSERT INTO app_ports(app_id,container_port,domain,idx,protocol,external_port) VALUES (?,?,?,?,?,?)")
                .bind(app_id).bind(p.container_port).bind(&p.domain).bind(p.idx).bind(&p.protocol).bind(p.external_port)
                .execute(&mut *conn).await?;
        }
        Ok(())
    }

    pub async fn sync_with_manifest(
        db: &SqlitePool,
        app: &App,
        ports: &[crate::manifest::PortSpec],
    ) -> anyhow::Result<(Vec<AppPort>, Vec<i64>)> {
        let old = Self::list_for_app(db, app.id).await?;
        let planned = Self::plan(db, app, ports).await?;
        let removed = old
            .iter()
            .filter(|p| !planned.iter().any(|n| n.container_port == p.container_port))
            .map(|p| p.container_port)
            .collect();
        let mut tx = db.begin().await?;
        Self::replace(&mut tx, app.id, &planned).await?;
        tx.commit().await?;
        Ok((planned, removed))
    }

    /// Set (or clear, with `None`) the fixed external port of one container
    /// port. Takes effect on the next deploy.
    pub async fn set_external_port(
        db: &SqlitePool,
        app_id: i64,
        container_port: i64,
        port: Option<i64>,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE app_ports SET external_port = ? WHERE app_id = ? AND container_port = ?",
        )
        .bind(port)
        .bind(app_id)
        .bind(container_port)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Whether `port` is already used as an external port by a different
    /// app/port row (two containers can't bind the same host port).
    pub async fn external_port_taken(
        db: &SqlitePool,
        port: i64,
        app_id: i64,
        container_port: i64,
    ) -> sqlx::Result<bool> {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM app_ports \
             WHERE external_port = ? AND NOT (app_id = ? AND container_port = ?)",
        )
        .bind(port)
        .bind(app_id)
        .bind(container_port)
        .fetch_one(db)
        .await?;
        Ok(n > 0)
    }

    /// Whether `domain` is already taken by another app or another port
    /// (checks both `app_ports` and the apps' primary domains).
    pub async fn domain_taken(
        db: &SqlitePool,
        domain: &str,
        app_id: i64,
        container_port: i64,
    ) -> sqlx::Result<bool> {
        let in_ports: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM app_ports \
             WHERE domain = ? AND NOT (app_id = ? AND container_port = ?)",
        )
        .bind(domain)
        .bind(app_id)
        .bind(container_port)
        .fetch_one(db)
        .await?;
        let in_apps: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM apps WHERE domain = ? AND id != ?")
                .bind(domain)
                .bind(app_id)
                .fetch_one(db)
                .await?;
        Ok(in_ports > 0 || in_apps > 0)
    }
}

/// A Build: an immutable image produced from a specific commit.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Build {
    pub id: i64,
    pub app_id: i64,
    pub commit_sha: String,
    pub image_tag: Option<String>,
    pub image_id: Option<String>,
    pub manifest: Option<String>,
    pub status: String,
    pub logs: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

impl Build {
    pub async fn snapshot(
        db: &SqlitePool,
        id: i64,
        manifest: &str,
        image_id: &str,
    ) -> sqlx::Result<()> {
        sqlx::query("UPDATE builds SET manifest=?, image_id=? WHERE id=?")
            .bind(manifest)
            .bind(image_id)
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    pub async fn create(db: &SqlitePool, app_id: i64, commit_sha: &str) -> sqlx::Result<i64> {
        Ok(
            sqlx::query(
                "INSERT INTO builds (app_id, commit_sha, status) VALUES (?, ?, 'building')",
            )
            .bind(app_id)
            .bind(commit_sha)
            .execute(db)
            .await?
            .last_insert_rowid(),
        )
    }

    pub async fn mark_success(
        db: &SqlitePool,
        id: i64,
        image_tag: &str,
        logs: &str,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE builds SET status='success', image_tag=?, logs=?, finished_at=datetime('now') \
             WHERE id=?",
        )
        .bind(image_tag)
        .bind(logs)
        .bind(id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Mark the build failed, appending `error` to whatever log has been
    /// streamed so far (the partial log is worth keeping for diagnosis).
    pub async fn mark_failed(db: &SqlitePool, id: i64, error: &str) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE builds SET status='failed', logs=COALESCE(logs,'') || ?, \
             finished_at=datetime('now') WHERE id=?",
        )
        .bind(error)
        .bind(id)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Replace the build's log wholesale. Called periodically while the build
    /// streams so the UI can show progress before the build finishes.
    pub async fn set_logs(db: &SqlitePool, id: i64, logs: &str) -> sqlx::Result<()> {
        sqlx::query("UPDATE builds SET logs=? WHERE id=?")
            .bind(logs)
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    pub async fn append_log(db: &SqlitePool, id: i64, chunk: &str) -> sqlx::Result<()> {
        sqlx::query("UPDATE builds SET logs=COALESCE(logs,'') || ? WHERE id=?")
            .bind(chunk)
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    /// Fill in the commit sha once the clone has resolved it (the row is
    /// created before cloning so early failures are visible in the UI).
    pub async fn set_commit(db: &SqlitePool, id: i64, commit_sha: &str) -> sqlx::Result<()> {
        sqlx::query("UPDATE builds SET commit_sha=? WHERE id=?")
            .bind(commit_sha)
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }

    pub async fn list(db: &SqlitePool, app_id: i64) -> sqlx::Result<Vec<Build>> {
        sqlx::query_as::<_, Build>(
            "SELECT id, app_id, commit_sha, image_tag, image_id, manifest, status, logs, created_at, finished_at \
             FROM builds WHERE app_id=? ORDER BY created_at DESC, id DESC",
        )
        .bind(app_id)
        .fetch_all(db)
        .await
    }

    pub async fn get(db: &SqlitePool, id: i64) -> sqlx::Result<Build> {
        sqlx::query_as::<_, Build>(
            "SELECT id, app_id, commit_sha, image_tag, image_id, manifest, status, logs, created_at, finished_at \
             FROM builds WHERE id=?",
        )
        .bind(id)
        .fetch_one(db)
        .await
    }
}

/// An Instance: a running container started from a Build.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Instance {
    pub id: i64,
    pub app_id: i64,
    pub build_id: i64,
    pub container_id: Option<String>,
    /// Host port of the primary container port (kept for direct links and for
    /// rows created before multi-port support).
    pub host_port: Option<i64>,
    /// JSON object mapping container port -> published host port for every
    /// port, e.g. `{"3000":49152,"9090":49153}`. `None` on pre-multi-port rows.
    pub host_ports: Option<String>,
    pub status: String,
    pub created_at: String,
}

impl Instance {
    /// The container port -> host port map of this instance. Falls back to
    /// mapping `fallback_container_port` to the legacy single `host_port` for
    /// rows created before multi-port support.
    pub fn port_map(&self, fallback_container_port: i64) -> std::collections::BTreeMap<i64, i64> {
        if let Some(raw) = &self.host_ports {
            if let Ok(map) = serde_json::from_str::<std::collections::BTreeMap<i64, i64>>(raw) {
                return map;
            }
        }
        self.host_port
            .map(|hp| [(fallback_container_port, hp)].into())
            .unwrap_or_default()
    }

    pub async fn list_for_app(db: &SqlitePool, app_id: i64) -> sqlx::Result<Vec<Instance>> {
        sqlx::query_as::<_, Instance>(
            "SELECT id, app_id, build_id, container_id, host_port, host_ports, status, created_at \
             FROM instances WHERE app_id=? ORDER BY created_at DESC, id DESC",
        )
        .bind(app_id)
        .fetch_all(db)
        .await
    }

    pub async fn list_running_for_app(db: &SqlitePool, app_id: i64) -> sqlx::Result<Vec<Instance>> {
        sqlx::query_as::<_, Instance>(
            "SELECT id, app_id, build_id, container_id, host_port, host_ports, status, created_at \
             FROM instances WHERE app_id=? AND status='running' ORDER BY created_at DESC, id DESC",
        )
        .bind(app_id)
        .fetch_all(db)
        .await
    }

    /// All running instances across every app (used by the metrics sampler).
    pub async fn list_all_running(db: &SqlitePool) -> sqlx::Result<Vec<Instance>> {
        sqlx::query_as::<_, Instance>(
            "SELECT id, app_id, build_id, container_id, host_port, host_ports, status, created_at \
             FROM instances WHERE status='running'",
        )
        .fetch_all(db)
        .await
    }

    /// (running, total) instance counts for an app.
    pub async fn counts_for_app(db: &SqlitePool, app_id: i64) -> sqlx::Result<(i64, i64)> {
        let running: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM instances WHERE app_id=? AND status='running'",
        )
        .bind(app_id)
        .fetch_one(db)
        .await?;
        let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM instances WHERE app_id=?")
            .bind(app_id)
            .fetch_one(db)
            .await?;
        Ok((running, total))
    }

    pub async fn get(db: &SqlitePool, id: i64) -> sqlx::Result<Instance> {
        sqlx::query_as::<_, Instance>(
            "SELECT id, app_id, build_id, container_id, host_port, host_ports, status, created_at \
             FROM instances WHERE id=?",
        )
        .bind(id)
        .fetch_one(db)
        .await
    }

    pub async fn set_status(db: &SqlitePool, id: i64, status: &str) -> sqlx::Result<()> {
        sqlx::query("UPDATE instances SET status=? WHERE id=?")
            .bind(status)
            .bind(id)
            .execute(db)
            .await?;
        Ok(())
    }
}

/// A single time-series resource sample for an instance.
#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct Metric {
    pub ts: String,
    pub cpu_percent: f64,
    pub memory_bytes: i64,
    pub memory_limit_bytes: i64,
}

impl Metric {
    /// Maximum samples kept per instance (~30 min at one sample / 15s).
    pub const RETENTION: i64 = 120;

    /// Record a sample and prune old ones for that instance.
    pub async fn record(
        db: &SqlitePool,
        instance_id: i64,
        cpu_percent: f64,
        memory_bytes: i64,
        memory_limit_bytes: i64,
    ) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO metrics (instance_id, cpu_percent, memory_bytes, memory_limit_bytes) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(instance_id)
        .bind(cpu_percent)
        .bind(memory_bytes)
        .bind(memory_limit_bytes)
        .execute(db)
        .await?;

        // Keep only the most recent RETENTION rows for this instance.
        sqlx::query(
            "DELETE FROM metrics WHERE instance_id=? AND id NOT IN \
             (SELECT id FROM metrics WHERE instance_id=? ORDER BY id DESC LIMIT ?)",
        )
        .bind(instance_id)
        .bind(instance_id)
        .bind(Self::RETENTION)
        .execute(db)
        .await?;
        Ok(())
    }

    /// Recent samples for an instance, oldest first (ready for plotting).
    pub async fn recent(db: &SqlitePool, instance_id: i64) -> sqlx::Result<Vec<Metric>> {
        let mut rows = sqlx::query_as::<_, Metric>(
            "SELECT ts, cpu_percent, memory_bytes, memory_limit_bytes \
             FROM metrics WHERE instance_id=? ORDER BY id DESC LIMIT ?",
        )
        .bind(instance_id)
        .bind(Self::RETENTION)
        .fetch_all(db)
        .await?;
        rows.reverse();
        Ok(rows)
    }
}

/// Set the cached manifest YAML on an app.

/// Fetch a user's stored password hash by id.
pub async fn user_password_hash(db: &SqlitePool, user_id: i64) -> sqlx::Result<String> {
    sqlx::query_scalar::<_, String>("SELECT password_hash FROM users WHERE id = ?")
        .bind(user_id)
        .fetch_one(db)
        .await
}

/// Replace a user's password hash.
pub async fn set_user_password(db: &SqlitePool, user_id: i64, hash: &str) -> sqlx::Result<()> {
    sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
        .bind(hash)
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(())
}

/// Ensure a single default user exists (single-user mode) and return its id.
///
/// The password hash is a placeholder until auth lands; this just guarantees an
/// `owner_id` exists for apps to hang off of.
pub async fn ensure_default_user(db: &SqlitePool) -> sqlx::Result<i64> {
    if let Some(row) = sqlx::query_scalar::<_, i64>("SELECT id FROM users ORDER BY id LIMIT 1")
        .fetch_optional(db)
        .await?
    {
        return Ok(row);
    }

    let id = sqlx::query("INSERT INTO users (username, password_hash) VALUES (?, ?)")
        .bind("admin")
        .bind("!unset")
        .execute(db)
        .await?
        .last_insert_rowid();
    Ok(id)
}
