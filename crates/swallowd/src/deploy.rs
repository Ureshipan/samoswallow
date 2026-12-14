use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::SqlitePool;
use tracing::{info, warn};

use crate::caddy::CaddyClient;
use crate::config::Config;
use crate::docker::{ContainerStatus, DockerEngine, PortMap};
use crate::manifest::Manifest;
use crate::models::{App, AppPort, Build, Instance};

/// Everything the deploy pipeline needs to do its job.
#[derive(Clone)]
pub struct Deployer {
    pub operations: crate::operations::Operations,
    pub db: SqlitePool,
    pub docker: DockerEngine,
    pub caddy: CaddyClient,
    pub config: Config,
}

#[derive(Debug, Serialize)]
pub struct DeployResult {
    pub build_id: i64,
    pub instance_id: i64,
    pub image_tag: String,
    pub host: String,
    pub host_port: u16,
}

/// Hard cap on one docker build. Keeps a wedged build from staying
/// `building` forever now that deploys run in the background.
const BUILD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

impl Deployer {
    /// Full deploy: clone -> read manifest -> build image -> run instance ->
    /// route via Caddy -> retire old instances.
    ///
    /// The Build row is created before anything else and every step appends to
    /// its log, so the whole pipeline (clone, manifest, build, run) is visible
    /// in the UI while it happens — including failures.
    pub async fn deploy(&self, app_id: i64) -> Result<DeployResult> {
        let _app_guard = self.operations.app(app_id).await;
        let app = App::get(&self.db, app_id).await.context("loading app")?;
        let build_id = Build::create(&self.db, app_id, "").await?;
        let result = self.deploy_inner(&app, build_id).await;
        let work_dir = self
            .config
            .state_dir
            .join("repos")
            .join(format!("{}-{build_id}", app.id));
        if let Err(e) = tokio::fs::remove_dir_all(&work_dir).await {
            if e.kind() != std::io::ErrorKind::NotFound {
                warn!(error = %e, "could not remove build workspace");
            }
        }
        match result {
            Ok(r) => Ok(r),
            Err(e) => {
                let msg = format!("\n==> ОШИБКА: {e:#}\n");
                let _ = Build::mark_failed(&self.db, build_id, &msg).await;
                Err(e)
            }
        }
    }

    async fn deploy_inner(&self, app: &App, build_id: i64) -> Result<DeployResult> {
        let mut log = String::new();

        // 1. Clone the repo at the configured branch.
        let work_dir = self
            .config
            .state_dir
            .join("repos")
            .join(format!("{}-{build_id}", app.id));
        log.push_str(&format!(
            "==> git clone {} (ветка {})\n",
            app.repo_url, app.default_branch
        ));
        Build::set_logs(&self.db, build_id, &log).await?;
        let clone_out = tokio::time::timeout(
            std::time::Duration::from_secs(300),
            clone_repo(app, &work_dir),
        )
        .await
        .context("git clone timed out")??;
        if !clone_out.trim().is_empty() {
            log.push_str(clone_out.trim_end());
            log.push('\n');
        }
        let commit_sha = git_head_sha(&work_dir).await?;
        Build::set_commit(&self.db, build_id, &commit_sha).await?;
        log.push_str(&format!("==> commit {commit_sha}\n"));
        info!(app = %app.name, %commit_sha, "cloned repo");

        // 2. Read & validate the manifest.
        let manifest_raw = tokio::fs::read_to_string(work_dir.join("swallow.yaml"))
            .await
            .context("reading swallow.yaml from repo")?;
        let manifest = Manifest::parse(&manifest_raw).context("parsing swallow.yaml")?;
        // A build owns its workspace and tag. Live ports/manifest remain untouched
        // until readiness and the complete Caddy switch have succeeded.
        let image_tag = format!("samoswallow/app-{}:build-{build_id}", app.id);
        log.push_str(&format!("==> docker build → {image_tag}\n"));
        Build::set_logs(&self.db, build_id, &log).await?;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let db = self.db.clone();
        let mut buf = log;
        let writer = tokio::spawn(async move {
            let mut dirty = false;
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(750));
            loop {
                tokio::select! {
                    chunk = rx.recv() => match chunk {
                        Some(c) => { buf.push_str(&c); dirty = true; }
                        None => break,
                    },
                    _ = tick.tick() => if dirty {
                        let _ = Build::set_logs(&db, build_id, &buf).await;
                        dirty = false;
                    },
                }
            }
            if dirty {
                let _ = Build::set_logs(&db, build_id, &buf).await;
            }
            buf
        });

        let build_res = tokio::time::timeout(
            BUILD_TIMEOUT,
            self.docker
                .build_image(&work_dir, &manifest.dockerfile, &image_tag, tx),
        )
        .await;
        // The sender is gone by now (finished or dropped), so the writer has
        // flushed everything and hands the full log back.
        let build_log = writer.await.unwrap_or_default();
        match build_res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e).context("building image"),
            Err(_) => anyhow::bail!(
                "build timed out after {} minutes",
                BUILD_TIMEOUT.as_secs() / 60
            ),
        }
        info!(app = %app.name, %image_tag, "image built ({} bytes of log)", build_log.len());

        let image_id = self.docker.image_id(&image_tag).await?;
        Build::snapshot(&self.db, build_id, &manifest_raw, &image_id).await?;
        Build::append_log(
            &self.db,
            build_id,
            "\n==> Проверка готовности и переключение маршрутов…\n",
        )
        .await?;
        // 4-6. Run a new instance, route it, retire old ones.
        let (instance_id, host, host_port) = self
            .run_and_route(app, &manifest, build_id, &image_id)
            .await?;

        let final_log = Build::get(&self.db, build_id)
            .await?
            .logs
            .unwrap_or_default();
        Build::mark_success(
            &self.db,
            build_id,
            &image_tag,
            &format!("{final_log}\n==> Деплой завершён\n"),
        )
        .await?;
        Ok(DeployResult {
            build_id,
            instance_id,
            image_tag,
            host,
            host_port,
        })
    }

    /// Roll back to a previous successful build: start a fresh instance from its
    /// already-built image (no rebuild), re-route, and retire the current one.
    pub async fn rollback(&self, build_id: i64) -> Result<DeployResult> {
        let build = Build::get(&self.db, build_id)
            .await
            .context("loading build")?;
        let _app_guard = self.operations.app(build.app_id).await;
        let image_tag = build
            .image_tag
            .clone()
            .filter(|_| build.status == "success")
            .ok_or_else(|| anyhow::anyhow!("build #{build_id} has no successful image"))?;

        let app = App::get(&self.db, build.app_id)
            .await
            .context("loading app")?;
        let manifest_raw = build.manifest.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "This legacy build has no manifest snapshot; deploy again before using rollback"
            )
        })?;
        let image_id = build.image_id.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "This legacy build has no immutable image ID; deploy again before using rollback"
            )
        })?;
        let manifest = Manifest::parse(manifest_raw).context("parsing build manifest")?;

        info!(app = %app.name, build_id, %image_tag, "rolling back");
        let (instance_id, host, host_port) = self
            .run_and_route(&app, &manifest, build_id, image_id)
            .await?;

        Ok(DeployResult {
            build_id,
            instance_id,
            image_tag,
            host,
            host_port,
        })
    }

    /// Start a container from `image_tag`, record the instance, point Caddy at
    /// it, and retire previously-running instances. Shared by deploy + rollback.
    async fn run_and_route(
        &self,
        app: &App,
        manifest: &Manifest,
        build_id: i64,
        image_tag: &str,
    ) -> Result<(i64, String, u16)> {
        let _configuration_guard = self.operations.configuration.lock().await;
        // Refresh mutable settings after the build; edits made during compilation
        // are picked up here rather than overwritten with the old app snapshot.
        let app = App::get(&self.db, app.id).await?;
        self.config.require_volume(app.data_dir.as_deref())?;
        anyhow::ensure!(
            (10..=3600).contains(&app.readiness_timeout_secs),
            "invalid readiness timeout"
        );
        let mut readiness_manifest = manifest.clone();
        if let Some(path) = app.readiness_path_override.as_deref() {
            anyhow::ensure!(
                manifest
                    .ports
                    .first()
                    .is_some_and(|port| port.protocol == "tcp"),
                "HTTP readiness requires a primary TCP port"
            );
            readiness_manifest.healthcheck = Some(crate::manifest::Healthcheck {
                path: path.to_owned(),
            });
        }
        let port_rows = AppPort::plan(&self.db, &app, &manifest.unique_ports()).await?;
        for row in &port_rows {
            let host = format!("{}.{}", row.domain, self.config.base_domain);
            anyhow::ensure!(
                !crate::proxy::host_taken(&self.db, &host, -1).await?,
                "domain '{host}' is reserved by an external Caddy route"
            );
        }
        let old = Instance::list_running_for_app(&self.db, app.id).await?;
        let has_fixed = port_rows.iter().any(|r| r.external_port.is_some());
        let mappings: Vec<_> = port_rows
            .iter()
            .map(|row| PortMap {
                container: row.container_port as u16,
                host: row.external_port.unwrap_or(0) as u16,
                external: row.external_port.is_some(),
                protocol: row.protocol.clone(),
            })
            .collect();
        let mut paused = Vec::new();
        let mut new_container = None;
        let outcome = async {
            if has_fixed {
                for instance in &old {
                    if let Some(id) = &instance.container_id {
                        self.docker.stop(id).await?;
                        paused.push(id.clone());
                    }
                }
            }
            let container_name = format!("sw-{}-{}", app.id, uuid::Uuid::new_v4().simple());
            let running = self.docker.run_container(image_tag, &container_name, manifest, &mappings, app.data_mount()).await?;
            new_container = Some(running.container_id.clone());
            let ready_ports = self.docker.wait_ready(&running.container_id, &readiness_manifest, &running.ports, std::time::Duration::from_secs(app.readiness_timeout_secs as u64)).await?;
            let host_port = *ready_ports.get(&port_rows[0].container_port).context("primary port missing")?;
            let routes: Vec<_> = port_rows.iter().filter(|p| p.protocol == "tcp").map(|p| {
                CaddyClient::app_port_route(app.id, p.container_port,
                    &format!("{}.{}", p.domain, self.config.base_domain),
                    &[format!("127.0.0.1:{}", ready_ports[&p.container_port])])
            }).collect();
            let mut tx = self.db.begin().await?;
            AppPort::replace(&mut tx, app.id, &port_rows).await?;
            sqlx::query("UPDATE apps SET manifest=?, domain=? WHERE id=?")
                .bind(serde_yaml::to_string(manifest)?).bind(&port_rows[0].domain).bind(app.id).execute(&mut *tx).await?;
            let instance_id = sqlx::query("INSERT INTO instances(app_id,build_id,container_id,host_port,host_ports,status) VALUES (?,?,?,?,?,'running')")
                .bind(app.id).bind(build_id).bind(&running.container_id).bind(host_port)
                .bind(serde_json::to_string(&ready_ports)?).execute(&mut *tx).await?.last_insert_rowid();
            let previous_routes = self.caddy.replace_app_routes(app.id, &routes).await.context("switching Caddy routes")?;
            if let Err(error) = tx.commit().await {
                // Keep the candidate alive if compensation fails: Caddy may still
                // point to it. Report this explicitly for operator recovery.
                if let Err(restore) = self.caddy.replace_app_routes(app.id, &previous_routes).await {
                    new_container = None;
                    anyhow::bail!("database commit failed: {error}; could not restore routes: {restore}; candidate {} retained", running.container_id);
                }
                return Err(error.into());
            }
            anyhow::Ok((instance_id, format!("{}.{}", port_rows[0].domain, self.config.base_domain), host_port as u16))
        }.await;
        match outcome {
            Ok(result) => {
                self.retire_old_instances(app.id, result.0).await;
                Ok(result)
            }
            Err(error) => {
                let mut recovery_errors = Vec::new();
                if let Some(id) = new_container {
                    if let Err(e) = self.docker.stop_and_remove(&id).await {
                        recovery_errors.push(format!("remove candidate {id}: {e}"));
                    }
                }
                for id in paused {
                    if let Err(e) = self.docker.ensure_running(&id).await {
                        recovery_errors.push(format!("restart previous {id}: {e}"));
                    }
                }
                if recovery_errors.is_empty() {
                    Err(error)
                } else {
                    Err(error.context(format!("recovery errors: {}", recovery_errors.join("; "))))
                }
            }
        }
    }

    /// Reconcile persisted state with reality at startup.
    ///
    /// After a host reboot the Docker daemon comes back but our routing and DB
    /// can be out of sync: containers may need (re)starting, some may be gone
    /// entirely while the DB still marks them `running`, and Caddy can resume
    /// with stale upstreams from a previous boot. For each app we bring
    /// surviving containers back up, mark vanished ones `stopped`, then point
    /// Caddy at whatever ended up running. Best-effort: failures are logged, not
    /// fatal, so the daemon still serves its UI.
    pub async fn reconcile(&self) -> Result<()> {
        self.reconcile_volume(None, false).await
    }

    /// Only revisit apps on the affected disk. Keep the requested running
    /// state in SQLite so an unplug never becomes a permanent user stop.
    pub async fn reconcile_volume(
        &self,
        filter: Option<&crate::config::Volume>,
        suspend: bool,
    ) -> Result<()> {
        let _guard = self.operations.configuration.lock().await;
        let apps = App::list_all(&self.db).await.context("listing apps")?;
        let mut retry = false;
        for app in apps {
            if filter.is_some_and(|volume| !volume.contains(app.data_dir.as_deref())) {
                continue;
            }
            let instances = Instance::list_running_for_app(&self.db, app.id)
                .await
                .context("listing running instances")?;
            let available = self.config.require_volume(app.data_dir.as_deref()).is_ok();
            if !available || suspend {
                for inst in &instances {
                    if let Some(id) = &inst.container_id {
                        if let Err(error) = self.docker.stop_if_running(id).await {
                            warn!(app = %app.name, %error, "could not suspend instance");
                            retry = true;
                        }
                    }
                }
                if !available {
                    warn!(app = %app.name, "waiting for data volume");
                }
                if let Err(error) = self.caddy.remove_app_route(app.id).await {
                    warn!(app = %app.name, %error, "could not withdraw suspended route");
                    retry = true;
                }
                continue;
            }

            // Apps deployed before multi-port support have no `app_ports` rows
            // yet — seed them from the cached manifest so their domains can be
            // edited right away instead of only after the next deploy.
            let mut port_rows = AppPort::list_for_app(&self.db, app.id).await?;
            if port_rows.is_empty() {
                if let Some(m) = app
                    .manifest
                    .as_deref()
                    .and_then(|raw| Manifest::parse(raw).ok())
                {
                    port_rows = AppPort::sync_with_manifest(&self.db, &app, &m.unique_ports())
                        .await?
                        .0;
                }
            }
            let primary_port = port_rows.first().map(|r| r.container_port).unwrap_or(0);
            let expected: Vec<_> = port_rows
                .iter()
                .map(|p| (p.container_port, p.protocol.as_str()))
                .collect();

            let mut upstreams_by_port: std::collections::BTreeMap<i64, Vec<String>> =
                std::collections::BTreeMap::new();
            for inst in instances {
                let Some(cid) = inst.container_id.clone() else {
                    let _ = Instance::set_status(&self.db, inst.id, "stopped").await;
                    continue;
                };
                match self.docker.ensure_running(&cid).await {
                    Ok(ContainerStatus::Running) => {}
                    Ok(ContainerStatus::Started) => {
                        info!(app = %app.name, instance = inst.id, "restarted instance after reboot");
                    }
                    Ok(ContainerStatus::Missing) => {
                        warn!(app = %app.name, instance = inst.id, "container gone, marking instance stopped");
                        let _ = Instance::set_status(&self.db, inst.id, "stopped").await;
                        continue;
                    }
                    Err(e) => {
                        warn!(app = %app.name, instance = inst.id, error = %e, "could not reconcile instance");
                        retry = true;
                        continue;
                    }
                }
                let saved = inst.port_map(primary_port);
                let ports = if expected.is_empty() {
                    // Legacy instances with no manifest or port definitions.
                    saved
                } else {
                    let actual = match self.docker.published_ports(&cid, &expected).await {
                        Ok(ports) => ports,
                        Err(e) => {
                            warn!(app = %app.name, instance = inst.id, error = %e, "could not read published ports");
                            retry = true;
                            continue;
                        }
                    };
                    if actual != saved || inst.host_port != actual.get(&primary_port).copied() {
                        sqlx::query("UPDATE instances SET host_port=?, host_ports=? WHERE id=?")
                            .bind(actual[&primary_port])
                            .bind(serde_json::to_string(&actual)?)
                            .bind(inst.id)
                            .execute(&self.db)
                            .await?;
                        info!(app = %app.name, instance = inst.id, "refreshed published ports");
                    }
                    actual
                };
                for (cport, hport) in ports {
                    upstreams_by_port
                        .entry(cport)
                        .or_default()
                        .push(format!("127.0.0.1:{hport}"));
                }
            }

            if upstreams_by_port.is_empty() {
                // A stale upstream can now belong to an entirely different app.
                if let Err(e) = self.caddy.remove_app_route(app.id).await {
                    warn!(app = %app.name, error = %e, "could not clear stale app routes");
                    retry = true;
                }
                continue;
            }
            if port_rows.is_empty() {
                // No manifest cached — fall back to the legacy single route so
                // the app stays reachable at its primary domain.
                let host = format!("{}.{}", app.domain, self.config.base_domain);
                let upstreams: Vec<String> = upstreams_by_port.into_values().flatten().collect();
                if let Err(e) = self.caddy.sync_app_route(app.id, &host, &upstreams).await {
                    warn!(app = %app.name, error = %e, "could not re-apply Caddy route on startup");
                    retry = true;
                }
                continue;
            }
            let routes: Vec<_> = port_rows
                .iter()
                .filter(|p| p.protocol == "tcp")
                .filter_map(|row| {
                    let upstreams = upstreams_by_port.get(&row.container_port)?;
                    Some(CaddyClient::app_port_route(
                        app.id,
                        row.container_port,
                        &format!("{}.{}", row.domain, self.config.base_domain),
                        upstreams,
                    ))
                })
                .collect();
            if let Err(e) = self.caddy.replace_app_routes(app.id, &routes).await {
                warn!(app = %app.name, error = %e, "could not restore app routes");
                retry = true;
            }
        }
        anyhow::ensure!(!retry, "some instances or routes need another attempt");
        Ok(())
    }

    /// Stop and remove every running instance of the app except `keep`.
    async fn retire_old_instances(&self, app_id: i64, keep: i64) {
        let running = match Instance::list_running_for_app(&self.db, app_id).await {
            Ok(r) => r,
            Err(e) => {
                warn!(error = %e, "could not list running instances");
                return;
            }
        };
        for inst in running.into_iter().filter(|i| i.id != keep) {
            if let Some(cid) = &inst.container_id {
                if let Err(e) = self.docker.stop_and_remove(cid).await {
                    warn!(instance = inst.id, error = %e, "failed to stop old instance");
                    continue;
                }
            }
            let _ = Instance::set_status(&self.db, inst.id, "stopped").await;
        }
    }
}

/// Clone the app's repo, returning git's combined output for the build log.
async fn clone_repo(app: &App, work_dir: &Path) -> Result<String> {
    if let Some(parent) = work_dir.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }

    let out = tokio::process::Command::new("git")
        // A private/typo'd URL must fail immediately, not sit waiting for
        // credentials on the daemon's terminal (looked like an endless build).
        .kill_on_drop(true)
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "clone",
            "--depth",
            "1",
            "--branch",
            &app.default_branch,
            "--",
            &app.repo_url,
        ])
        .arg(work_dir)
        .output()
        .await
        .context("spawning git clone")?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    anyhow::ensure!(
        out.status.success(),
        "git clone failed for {}:\n{}",
        app.repo_url,
        text.trim()
    );
    Ok(text)
}

async fn git_head_sha(work_dir: &Path) -> Result<String> {
    let out = tokio::process::Command::new("git")
        .arg("-C")
        .arg(work_dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .await
        .context("git rev-parse")?;
    anyhow::ensure!(out.status.success(), "git rev-parse failed");
    Ok(String::from_utf8(out.stdout)?.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{self, CaddyMock, DockerMock, Server};
    use axum::{routing::get, Router};
    use std::sync::atomic::Ordering;

    const OLD: &str = "name: app\ndomain: app\nports:\n  - container: 3000\nenv:\n  VERSION: old\nhealthcheck:\n  path: /health\n";
    const NEW: &str = "name: app\ndomain: app\nports:\n  - container: 8080\nenv:\n  VERSION: new\nhealthcheck:\n  path: /health\n";

    struct Fixture {
        state: crate::api::AppState,
        app: App,
        build: i64,
        caddy: CaddyMock,
        docker: DockerMock,
        _servers: Vec<Server>,
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.state.config.state_dir);
        }
    }
    async fn fixture(fixed: bool) -> Fixture {
        let ready =
            test_support::serve(Router::new().route("/health", get(|| async { "ready" }))).await;
        let docker = DockerMock {
            port: reqwest::Url::parse(&ready.url).unwrap().port().unwrap(),
            ..Default::default()
        };
        docker.containers.lock().unwrap().insert("old".into(), true);
        let docker_server = docker.server().await;
        let caddy = CaddyMock::default();
        let caddy_server = caddy.server().await;
        let state = test_support::state(&caddy_server.url, &docker_server.url).await;
        let app = App::create(
            &state.db,
            state.owner_id,
            "app",
            "repo",
            "main",
            "app",
            None,
            None,
        )
        .await
        .unwrap();
        sqlx::query("UPDATE apps SET manifest=? WHERE id=?")
            .bind(OLD)
            .bind(app.id)
            .execute(&state.db)
            .await
            .unwrap();
        AppPort::sync_with_manifest(
            &state.db,
            &app,
            &Manifest::parse(OLD).unwrap().unique_ports(),
        )
        .await
        .unwrap();
        if fixed {
            AppPort::set_external_port(&state.db, app.id, 3000, Some(9000))
                .await
                .unwrap();
        }
        let build = Build::create(&state.db, app.id, "sha").await.unwrap();
        Build::snapshot(&state.db, build, OLD, "sha256:old")
            .await
            .unwrap();
        Build::mark_success(&state.db, build, "old-tag", "old build")
            .await
            .unwrap();
        sqlx::query("INSERT INTO instances(app_id,build_id,container_id,host_port,host_ports,status) VALUES (?,?,'old',9000,'{\"3000\":9000}','running')")
            .bind(app.id).bind(build).execute(&state.db).await.unwrap();
        state
            .caddy
            .sync_app_port_route(app.id, 3000, "app.example.test", &["127.0.0.1:9000".into()])
            .await
            .unwrap();
        Fixture {
            state,
            app,
            build,
            caddy,
            docker,
            _servers: vec![ready, docker_server, caddy_server],
        }
    }

    #[tokio::test]
    async fn missing_disk_suspends_only_its_instances_and_preserves_intent() {
        let f = fixture(false).await;
        let volume = crate::config::Volume {
            root: "/mnt/music".into(),
            device: "/nonexistent/test-disk".into(),
        };
        let mut manager = f.state.deployer();
        manager.config.volumes.push(volume.clone());
        assert!(manager
            .config
            .require_volume(Some("/mnt/music/lib"))
            .is_err());
        assert!(manager
            .config
            .require_volume(Some("/mnt/music-backup/lib"))
            .is_ok());
        manager
            .reconcile_volume(Some(&volume), false)
            .await
            .unwrap();
        assert!(f.docker.containers.lock().unwrap()["old"]);
        App::set_data_mount(&f.state.db, f.app.id, Some("/mnt/music/lib"), Some("/data"))
            .await
            .unwrap();
        manager.reconcile().await.unwrap();
        assert!(!f.docker.containers.lock().unwrap()["old"]);
        assert_eq!(
            Instance::list_running_for_app(&f.state.db, f.app.id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(!f
            .caddy
            .config
            .lock()
            .unwrap()
            .to_string()
            .contains("127.0.0.1:9000"));
        // Simulate the volume becoming available without touching any real mount.
        manager.config.volumes.clear();
        f.docker.creates.lock().unwrap().push(serde_json::json!({
            "HostConfig": {"PortBindings": {"3000/tcp": []}}
        }));
        manager
            .reconcile_volume(Some(&volume), false)
            .await
            .unwrap();
        assert!(f.docker.containers.lock().unwrap()["old"]);
        assert!(f
            .caddy
            .config
            .lock()
            .unwrap()
            .to_string()
            .contains(&format!("127.0.0.1:{}", f.docker.port)));
    }

    #[tokio::test]
    async fn recovery_after_delayed_caddy_and_rapid_volume_replacement() {
        let f = fixture(false).await;
        let manager = f.state.deployer();
        let volume = crate::config::Volume {
            root: "/mnt/music".into(),
            device: "/nonexistent/mock".into(),
        };
        App::set_data_mount(&f.state.db, f.app.id, Some("/mnt/music/lib"), Some("/data"))
            .await
            .unwrap();
        f.docker.creates.lock().unwrap().push(serde_json::json!({
            "HostConfig": {"PortBindings": {"3000/tcp": []}}
        }));
        f.caddy.reject.store(true, Ordering::SeqCst);
        assert!(manager.reconcile().await.is_err());
        f.caddy.reject.store(false, Ordering::SeqCst);
        manager.reconcile().await.unwrap();
        // Detach first, even when the new mount is already visible.
        manager.reconcile_volume(Some(&volume), true).await.unwrap();
        assert!(!f.docker.containers.lock().unwrap()["old"]);
        manager
            .reconcile_volume(Some(&volume), false)
            .await
            .unwrap();
        assert!(f.docker.containers.lock().unwrap()["old"]);
        let routes = f.caddy.config.lock().unwrap().to_string();
        assert_eq!(
            routes
                .matches(&format!("127.0.0.1:{}", f.docker.port))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn startup_reconciles_changed_ports_for_stopped_and_running_containers() {
        for running in [false, true] {
            let f = fixture(false).await;
            f.docker
                .containers
                .lock()
                .unwrap()
                .insert("old".into(), running);
            f.docker.creates.lock().unwrap().push(serde_json::json!({
                "HostConfig": {"PortBindings": {"3000/tcp": []}}
            }));
            let deployer = f.state.deployer();
            deployer.reconcile().await.unwrap();
            deployer.reconcile().await.unwrap();
            let live = Instance::list_running_for_app(&f.state.db, f.app.id)
                .await
                .unwrap();
            let port = i64::from(f.docker.port);
            assert_eq!(live.len(), 1);
            assert_eq!(live[0].host_port, Some(port));
            assert_eq!(live[0].port_map(3000)[&3000], port);
            let routes = f.caddy.config.lock().unwrap().to_string();
            assert_eq!(routes.matches(&format!("127.0.0.1:{port}")).count(), 1);
            assert!(!routes.contains("127.0.0.1:9000"));
            let events = f.docker.events.lock().unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|e| *e == "POST containers/old/start")
                    .count(),
                usize::from(!running)
            );
        }
    }

    #[tokio::test]
    async fn startup_does_not_route_to_a_missing_binding_or_revive_stopped_instances() {
        let f = fixture(false).await;
        // A missing binding needs a retry, but the stale route must go now.
        assert!(f.state.deployer().reconcile().await.is_err());
        assert!(!f
            .caddy
            .config
            .lock()
            .unwrap()
            .to_string()
            .contains("127.0.0.1:9000"));
        sqlx::query("UPDATE instances SET status='stopped'")
            .execute(&f.state.db)
            .await
            .unwrap();
        f.docker
            .containers
            .lock()
            .unwrap()
            .insert("old".into(), false);
        f.state.deployer().reconcile().await.unwrap();
        assert!(!f.docker.containers.lock().unwrap()["old"]);
    }

    #[tokio::test]
    async fn failed_start_readiness_or_routing_keeps_previous_deployment() {
        for fixed in [false, true] {
            for failure in ["start", "readiness", "caddy"] {
                let f = fixture(fixed).await;
                match failure {
                    "start" => f.docker.fail_start.store(true, Ordering::SeqCst),
                    "readiness" => f.docker.exit_candidate.store(true, Ordering::SeqCst),
                    _ => f.caddy.reject.store(true, Ordering::SeqCst),
                }
                let before = f.caddy.config.lock().unwrap().clone();
                // Keep the same primary port in fixed-port cases to exercise stop/restart.
                let manifest = Manifest::parse(if fixed { OLD } else { NEW }).unwrap();
                let error = f
                    .state
                    .deployer()
                    .run_and_route(&f.app, &manifest, f.build, "new-image")
                    .await
                    .unwrap_err();
                let detail = format!("{error:#}");
                let expected = match failure {
                    "start" => "injected start failure",
                    "readiness" => "exited before becoming ready",
                    _ => "injected invalid config",
                };
                assert!(detail.contains(expected), "{fixed} {failure}: {detail}");
                assert_eq!(
                    f.docker.containers.lock().unwrap().len(),
                    1,
                    "candidate leaked: {failure}"
                );
                assert_eq!(f.docker.containers.lock().unwrap().get("old"), Some(&true));
                assert_eq!(
                    App::get(&f.state.db, f.app.id)
                        .await
                        .unwrap()
                        .manifest
                        .as_deref(),
                    Some(OLD)
                );
                assert_eq!(
                    AppPort::list_for_app(&f.state.db, f.app.id).await.unwrap()[0].container_port,
                    3000
                );
                assert_eq!(
                    Instance::list_running_for_app(&f.state.db, f.app.id)
                        .await
                        .unwrap()
                        .len(),
                    1
                );
                assert_eq!(*f.caddy.config.lock().unwrap(), before);
            }
        }
    }

    #[tokio::test]
    async fn successful_switch_commits_ports_and_retires_old_container() {
        let f = fixture(false).await;
        let result = f
            .state
            .deployer()
            .run_and_route(
                &f.app,
                &Manifest::parse(NEW).unwrap(),
                f.build,
                "sha256:new",
            )
            .await
            .unwrap();
        assert!(!f.docker.containers.lock().unwrap().contains_key("old"));
        assert_eq!(
            AppPort::list_for_app(&f.state.db, f.app.id).await.unwrap()[0].container_port,
            8080
        );
        assert_eq!(
            Instance::list_running_for_app(&f.state.db, f.app.id)
                .await
                .unwrap()[0]
                .id,
            result.0
        );
        let config = f.caddy.config.lock().unwrap().to_string();
        assert!(config.contains(&format!("swallow-route-{}-8080", f.app.id)));
        assert!(!config.contains(&format!("swallow-route-{}-3000", f.app.id)));
    }

    #[tokio::test]
    async fn readiness_override_is_used_without_rewriting_build_manifest() {
        let f = fixture(false).await;
        App::set_readiness(&f.state.db, f.app.id, 20, Some("/health"))
            .await
            .unwrap();
        let manifest = Manifest::parse(
            "name: app\ndomain: app\nports:\n  - container: 8080\nhealthcheck:\n  path: /missing\n",
        )
        .unwrap();
        f.state
            .deployer()
            .run_and_route(&f.app, &manifest, f.build, "new-image")
            .await
            .unwrap();
        let saved = App::get(&f.state.db, f.app.id).await.unwrap();
        assert_eq!(saved.readiness_timeout_secs, 20);
        assert_eq!(saved.readiness_path_override.as_deref(), Some("/health"));
        let saved_manifest = Manifest::parse(saved.manifest.as_deref().unwrap()).unwrap();
        assert_eq!(saved_manifest.healthcheck.unwrap().path, "/missing");
    }

    #[tokio::test]
    async fn rollback_uses_build_manifest_and_image_id_and_rejects_legacy_build() {
        let f = fixture(false).await;
        sqlx::query("UPDATE apps SET manifest=? WHERE id=?")
            .bind(NEW)
            .bind(f.app.id)
            .execute(&f.state.db)
            .await
            .unwrap();
        f.state.deployer().rollback(f.build).await.unwrap();
        let created = f.docker.creates.lock().unwrap()[0].clone();
        assert_eq!(created["Image"], "sha256:old");
        assert_eq!(created["Env"], serde_json::json!(["VERSION=old"]));
        assert!(created["ExposedPorts"].get("3000/tcp").is_some());
        sqlx::query("UPDATE builds SET manifest=NULL WHERE id=?")
            .bind(f.build)
            .execute(&f.state.db)
            .await
            .unwrap();
        assert!(f
            .state
            .deployer()
            .rollback(f.build)
            .await
            .unwrap_err()
            .to_string()
            .contains("legacy build"));
    }

    #[tokio::test]
    async fn domain_collisions_fail_before_touching_containers_or_routes() {
        let f = fixture(false).await;
        App::create(
            &f.state.db,
            f.state.owner_id,
            "other",
            "repo",
            "main",
            "app8080",
            None,
            None,
        )
        .await
        .unwrap();
        let manifest = Manifest::parse(
            "name: app\ndomain: app\nports:\n - container: 3000\n - container: 8080\n",
        )
        .unwrap();
        assert!(f
            .state
            .deployer()
            .run_and_route(&f.app, &manifest, f.build, "image")
            .await
            .is_err());
        assert!(f.docker.events.lock().unwrap().is_empty());
        sqlx::query(
            "INSERT INTO proxy_routes(host, upstream) VALUES ('app.example.test','127.0.0.1:8888')",
        )
        .execute(&f.state.db)
        .await
        .unwrap();
        assert!(f
            .state
            .deployer()
            .run_and_route(&f.app, &Manifest::parse(OLD).unwrap(), f.build, "image")
            .await
            .is_err());
        assert!(f.docker.events.lock().unwrap().is_empty());
    }

    fn repo(f: &Fixture) -> std::path::PathBuf {
        let path = f.state.config.state_dir.join("source");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("swallow.yaml"), NEW).unwrap();
        std::fs::write(path.join("Dockerfile"), "FROM scratch\n").unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["add", "."],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.test",
                "commit",
                "-m",
                "fixture",
            ],
        ] {
            assert!(std::process::Command::new("git")
                .args(args)
                .current_dir(&path)
                .output()
                .unwrap()
                .status
                .success());
        }
        path
    }

    #[tokio::test]
    async fn failed_build_preserves_live_state_and_repeat_builds_have_distinct_tags() {
        let f = fixture(false).await;
        let path = repo(&f);
        sqlx::query("UPDATE apps SET repo_url=? WHERE id=?")
            .bind(path.to_str().unwrap())
            .bind(f.app.id)
            .execute(&f.state.db)
            .await
            .unwrap();
        let before = f.caddy.config.lock().unwrap().clone();
        f.docker.fail_build.store(true, Ordering::SeqCst);
        assert!(f.state.deployer().deploy(f.app.id).await.is_err());
        assert_eq!(
            App::get(&f.state.db, f.app.id)
                .await
                .unwrap()
                .manifest
                .as_deref(),
            Some(OLD)
        );
        assert_eq!(*f.caddy.config.lock().unwrap(), before);
        assert_eq!(
            AppPort::list_for_app(&f.state.db, f.app.id).await.unwrap()[0].container_port,
            3000
        );
        f.docker.fail_build.store(false, Ordering::SeqCst);
        let a = f.state.deployer().deploy(f.app.id).await.unwrap();
        let b = f.state.deployer().deploy(f.app.id).await.unwrap();
        assert_ne!(a.image_tag, b.image_tag);
        let saved = Build::get(&f.state.db, b.build_id).await.unwrap();
        assert_eq!(saved.manifest.as_deref(), Some(NEW));
        assert_eq!(
            saved.image_id.as_deref(),
            Some("sha256:immutable-test-image")
        );
    }
}
