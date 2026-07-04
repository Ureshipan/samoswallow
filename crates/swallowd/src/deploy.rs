use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use sqlx::SqlitePool;
use tracing::{info, warn};

use crate::caddy::CaddyClient;
use crate::config::Config;
use crate::docker::{ContainerStatus, DockerEngine, PortMap};
use crate::manifest::Manifest;
use crate::models::{set_app_manifest, App, AppPort, Build, Instance};

/// Everything the deploy pipeline needs to do its job.
#[derive(Clone)]
pub struct Deployer {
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
        let app = App::get(&self.db, app_id)
            .await
            .context("loading app")?;
        let build_id = Build::create(&self.db, app_id, "").await?;
        match self.deploy_inner(&app, build_id).await {
            Ok(r) => Ok(r),
            Err(e) => {
                let msg = format!("\n==> ОШИБКА: {e:#}\n");
                // Don't demote a build whose image was actually produced —
                // only post-build steps (run/route) failed then.
                let status = Build::get(&self.db, build_id)
                    .await
                    .map(|b| b.status)
                    .unwrap_or_default();
                if status == "success" {
                    let _ = Build::append_log(&self.db, build_id, &msg).await;
                } else {
                    let _ = Build::mark_failed(&self.db, build_id, &msg).await;
                }
                Err(e)
            }
        }
    }

    async fn deploy_inner(&self, app: &App, build_id: i64) -> Result<DeployResult> {
        let mut log = String::new();

        // 1. Clone the repo at the configured branch.
        let work_dir = self.config.state_dir.join("repos").join(app.id.to_string());
        log.push_str(&format!(
            "==> git clone {} (ветка {})\n",
            app.repo_url, app.default_branch
        ));
        Build::set_logs(&self.db, build_id, &log).await?;
        let clone_out = clone_repo(app, &work_dir).await?;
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
        set_app_manifest(&self.db, app.id, &manifest_raw).await?;

        // Register the manifest's ports right away — before the (possibly
        // long) build — so the "ports & domains" section shows up and the
        // subdomains can be renamed without waiting for the build to finish.
        let (_, removed) = AppPort::sync_with_manifest(&self.db, app, &manifest.unique_ports())
            .await
            .context("syncing app ports")?;
        for port in removed {
            let _ = self.caddy.remove_app_port_route(app.id, port).await;
        }

        // 3. Build the image, streaming the log into the Build row as it
        // happens so the UI can follow along.
        let image_tag = format!("samoswallow/{}:{}", app.name, &commit_sha[..short_len(&commit_sha)]);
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
            Ok(Ok(())) => {
                Build::mark_success(&self.db, build_id, &image_tag, &build_log).await?;
            }
            Ok(Err(e)) => return Err(e).context("building image"),
            Err(_) => anyhow::bail!(
                "build timed out after {} minutes",
                BUILD_TIMEOUT.as_secs() / 60
            ),
        }
        info!(app = %app.name, %image_tag, "image built ({} bytes of log)", build_log.len());

        // 4-6. Run a new instance, route it, retire old ones.
        let (instance_id, host, host_port) = self
            .run_and_route(app, &manifest, build_id, &image_tag)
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
        let image_tag = build
            .image_tag
            .clone()
            .filter(|_| build.status == "success")
            .ok_or_else(|| anyhow::anyhow!("build #{build_id} has no successful image"))?;

        let app = App::get(&self.db, build.app_id).await.context("loading app")?;
        let manifest_raw = app
            .manifest
            .clone()
            .ok_or_else(|| anyhow::anyhow!("app has no manifest cached; deploy once first"))?;
        let manifest = Manifest::parse(&manifest_raw).context("parsing cached manifest")?;

        info!(app = %app.name, build_id, %image_tag, "rolling back");
        let (instance_id, host, host_port) = self
            .run_and_route(&app, &manifest, build_id, &image_tag)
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
        // Sync the per-port rows with the manifest: new ports get a default
        // domain, ports dropped from the manifest lose their route. The synced
        // rows are the source of truth for protocol and external port below.
        let ports = manifest.unique_ports();
        let (port_rows, removed) = AppPort::sync_with_manifest(&self.db, app, &ports)
            .await
            .context("syncing app ports")?;
        for port in removed {
            let _ = self.caddy.remove_app_port_route(app.id, port).await;
        }

        // A fixed external port can only be held by one container at a time, so
        // the old instance must be retired before the new one can bind it (this
        // costs a short downtime window). With only random localhost ports the
        // new instance starts alongside the old one (blue-green) and the old
        // one is retired after.
        let has_fixed = port_rows.iter().any(|r| r.external_port.is_some());
        if has_fixed {
            self.retire_old_instances(app.id, -1).await;
        }
        let mut mappings = Vec::with_capacity(port_rows.len());
        for row in &port_rows {
            let (host, external) = match row.external_port {
                Some(p) => (
                    u16::try_from(p)
                        .map_err(|_| anyhow::anyhow!("external_port {p} out of range"))?,
                    true,
                ),
                None => (pick_free_port().context("allocating host port")?, false),
            };
            mappings.push(PortMap {
                container: row.container_port as u16,
                host,
                external,
                protocol: row.protocol.clone(),
            });
        }
        let host_port = mappings[0].host;

        let container_name = format!(
            "sw-{}-{}",
            sanitize(&app.name),
            uuid::Uuid::new_v4().simple()
        );
        let running = self
            .docker
            .run_container(
                image_tag,
                &container_name,
                manifest,
                &mappings,
                app.data_mount(),
            )
            .await
            .context("running container")?;
        let port_json: std::collections::BTreeMap<i64, i64> = mappings
            .iter()
            .map(|m| (m.container as i64, m.host as i64))
            .collect();
        let instance_id = Instance::create(
            &self.db,
            app.id,
            build_id,
            &running.container_id,
            host_port as i64,
            &serde_json::to_string(&port_json)?,
        )
        .await?;
        info!(app = %app.name, instance_id, host_port, has_fixed, ports = port_rows.len(), "instance started");

        // Point Caddy at the new instance, one route per TCP port (best-effort
        // in dev). UDP ports can't go through Caddy — they are reachable only
        // via their external port, so any stale route is dropped instead. The
        // pre-multi-port route id is retired so it can't shadow the per-port
        // routes.
        let _ = self.caddy.remove_app_route(app.id).await;
        let mut primary_host = format!("{}.{}", app.domain, self.config.base_domain);
        for row in &port_rows {
            if row.protocol == "udp" {
                let _ = self.caddy.remove_app_port_route(app.id, row.container_port).await;
                continue;
            }
            let Some(&hp) = port_json.get(&row.container_port) else { continue };
            let host = format!("{}.{}", row.domain, self.config.base_domain);
            if row.idx == 0 {
                primary_host = host.clone();
            }
            let upstream = format!("127.0.0.1:{hp}");
            if let Err(e) = self
                .caddy
                .sync_app_port_route(app.id, row.container_port, &host, &[upstream])
                .await
            {
                warn!(app = %app.name, port = row.container_port, error = %e, "could not update Caddy route (is Caddy running?)");
            }
        }

        // With no fixed ports the new instance is already serving — retire the
        // rest now. Otherwise the old one was retired up front.
        if !has_fixed {
            self.retire_old_instances(app.id, instance_id).await;
        }
        Ok((instance_id, primary_host, host_port))
    }

    /// Reconcile persisted state with reality at startup.
    ///
    /// After a host reboot the Docker daemon comes back but our routing and DB
    /// can be out of sync: containers may need (re)starting, some may be gone
    /// entirely while the DB still marks them `running`, and Caddy starts with
    /// an empty config so every route must be re-applied. For each app we bring
    /// surviving containers back up, mark vanished ones `stopped`, then point
    /// Caddy at whatever ended up running. Best-effort: failures are logged, not
    /// fatal, so the daemon still serves its UI.
    pub async fn reconcile(&self) -> Result<()> {
        let apps = App::list_all(&self.db).await.context("listing apps")?;
        for app in apps {
            let instances = Instance::list_running_for_app(&self.db, app.id)
                .await
                .context("listing running instances")?;

            // Apps deployed before multi-port support have no `app_ports` rows
            // yet — seed them from the cached manifest so their domains can be
            // edited right away instead of only after the next deploy.
            let mut port_rows = AppPort::list_for_app(&self.db, app.id).await?;
            if port_rows.is_empty() {
                if let Some(m) = app.manifest.as_deref().and_then(|raw| Manifest::parse(raw).ok()) {
                    port_rows = AppPort::sync_with_manifest(&self.db, &app, &m.unique_ports())
                        .await?
                        .0;
                }
            }
            let primary_port = port_rows.first().map(|r| r.container_port).unwrap_or(0);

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
                        continue;
                    }
                }
                for (cport, hport) in inst.port_map(primary_port) {
                    upstreams_by_port
                        .entry(cport)
                        .or_default()
                        .push(format!("127.0.0.1:{hport}"));
                }
            }

            if upstreams_by_port.is_empty() {
                continue;
            }
            if port_rows.is_empty() {
                // No manifest cached — fall back to the legacy single route so
                // the app stays reachable at its primary domain.
                let host = format!("{}.{}", app.domain, self.config.base_domain);
                let upstreams: Vec<String> =
                    upstreams_by_port.into_values().flatten().collect();
                if let Err(e) = self.caddy.sync_app_route(app.id, &host, &upstreams).await {
                    warn!(app = %app.name, error = %e, "could not re-apply Caddy route on startup");
                }
                continue;
            }
            let _ = self.caddy.remove_app_route(app.id).await;
            for row in &port_rows {
                // UDP ports have no Caddy route — external port only.
                if row.protocol == "udp" {
                    continue;
                }
                let Some(upstreams) = upstreams_by_port.get(&row.container_port) else {
                    continue;
                };
                let host = format!("{}.{}", row.domain, self.config.base_domain);
                if let Err(e) = self
                    .caddy
                    .sync_app_port_route(app.id, row.container_port, &host, upstreams)
                    .await
                {
                    warn!(app = %app.name, port = row.container_port, error = %e, "could not re-apply Caddy route on startup");
                }
            }
        }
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
                }
            }
            let _ = Instance::set_status(&self.db, inst.id, "stopped").await;
        }
    }
}

/// Clone the app's repo, returning git's combined output for the build log.
async fn clone_repo(app: &App, work_dir: &Path) -> Result<String> {
    if work_dir.exists() {
        tokio::fs::remove_dir_all(work_dir)
            .await
            .context("clearing previous clone")?;
    }
    if let Some(parent) = work_dir.parent() {
        tokio::fs::create_dir_all(parent).await.ok();
    }

    let out = tokio::process::Command::new("git")
        // A private/typo'd URL must fail immediately, not sit waiting for
        // credentials on the daemon's terminal (looked like an endless build).
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "clone",
            "--depth",
            "1",
            "--branch",
            &app.default_branch,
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

/// Ask the OS for a free TCP port by binding to :0 and releasing it.
fn pick_free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    Ok(port)
}

fn short_len(sha: &str) -> usize {
    sha.len().min(12)
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}
