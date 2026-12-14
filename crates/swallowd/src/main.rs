mod api;
mod auth;
mod caddy;
mod config;
mod db;
mod deploy;
mod docker;
mod error;
mod hooks;
mod manifest;
mod metrics;
mod models;
mod operations;
mod proxy;
#[cfg(test)]
mod test_support;
mod web;

use anyhow::Context;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::api::AppState;
use crate::config::Config;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_env("SWALLOW_LOG").unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = Config::from_env().context("loading configuration")?;
    info!(?config.listen_addr, base_domain = %config.base_domain, "starting swallowd");

    let db = db::connect(&config.database_url)
        .await
        .context("connecting to database")?;

    let owner_id = models::ensure_default_user(&db)
        .await
        .context("ensuring default user")?;
    auth::ensure_admin_password(&db, owner_id)
        .await
        .context("ensuring admin password")?;

    let docker = docker::DockerEngine::connect().context("connecting to Docker")?;
    match docker.ping().await {
        Ok(v) => info!(docker_version = %v, "connected to Docker"),
        Err(e) => warn!(error = %e, "Docker not reachable yet — deploys will fail until it is"),
    }

    let caddy = caddy::CaddyClient::new(config.caddy_admin_url.clone());
    // Expose samoswallow's own UI/API by subdomain (no port in the URL). The
    // upstream port is taken from SWALLOW_LISTEN so it always matches where the
    // daemon actually bound. When listening on 0.0.0.0 we dial loopback, since
    // Caddy runs on the same host.
    let self_host = format!("samoswallow.{}", config.base_domain);
    let dial_ip = if config.listen_addr.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else {
        config.listen_addr.ip().to_string()
    };
    let self_upstream = format!("{dial_ip}:{}", config.listen_addr.port());
    // A cold Docker or Caddy start must not block the panel's HTTP listener.
    let operations = operations::Operations::default();
    let reconciler = deploy::Deployer {
        operations: operations.clone(),
        db: db.clone(),
        docker: docker.clone(),
        caddy: caddy.clone(),
        config: config.clone(),
    };
    let mounts: Vec<_> = config
        .volumes
        .iter()
        .map(|v| (v.clone(), v.mount_id()))
        .collect();
    let startup = reconciler.clone();
    tokio::spawn(async move {
        let mut delay = 5;
        loop {
            // Attempt all three even when one dependency is not ready yet.
            let panel = async {
                startup.caddy.ensure_bootstrap().await?;
                startup
                    .caddy
                    .sync_self_route(&self_host, &self_upstream)
                    .await
            }
            .await;
            let apps = startup.reconcile().await;
            let manual = async {
                let _guard = startup.operations.configuration.lock().await;
                let routes = proxy::list(&startup.db).await?;
                startup.caddy.replace_manual_routes(&routes).await?;
                anyhow::Ok(())
            }
            .await;
            match panel.and(apps).and(manual) {
                Ok(()) => {
                    info!("reconciled instances and routes after startup");
                    break;
                }
                Err(error) => {
                    warn!(%error, delay, "retrying startup recovery");
                    tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                    delay = (delay * 2).min(300);
                }
            }
        }
    });
    for (volume, mut previous) in mounts {
        let manager = reconciler.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let current = volume.mount_id();
                if current == previous {
                    continue;
                }
                // A quick unplug/replug can look like Some(old) -> Some(new).
                // Detach stale binds once, then retry starting on the new disk
                // without stopping successful instances on every Caddy failure.
                if previous.is_some() && current.is_some() {
                    if let Err(error) = manager.reconcile_volume(Some(&volume), true).await {
                        warn!(mount = %volume.root.display(), %error, "retrying volume detach");
                        continue;
                    }
                    previous = None;
                }
                match manager.reconcile_volume(Some(&volume), false).await {
                    Ok(()) => {
                        info!(mount = %volume.root.display(), ?current, "data volume changed");
                        previous = current;
                    }
                    Err(error) => {
                        warn!(mount = %volume.root.display(), %error, "retrying data volume change");
                    }
                }
            }
        });
    }

    // Background sampler: records CPU/memory time-series for running instances.
    metrics::spawn(db.clone(), docker.clone());

    let listener = tokio::net::TcpListener::bind(config.listen_addr)
        .await
        .with_context(|| format!("binding {}", config.listen_addr))?;

    let state = AppState {
        operations,
        db,
        config,
        docker,
        caddy,
        sessions: auth::SessionStore::default(),
        owner_id,
    };
    let app = web::router(state.clone())
        .merge(api::router(state.clone()))
        .merge(auth::router(state.clone()))
        .merge(hooks::router(state.clone()))
        .merge(proxy::router(state.clone()))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ));

    info!("swallowd is listening");
    axum::serve(listener, app)
        .await
        .context("running http server")?;

    Ok(())
}
