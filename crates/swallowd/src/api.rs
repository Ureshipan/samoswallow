use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::caddy::CaddyClient;
use crate::config::Config;
use crate::deploy::{DeployResult, Deployer};
use crate::docker::{DockerEngine, StatsSnapshot};
use crate::error::{ApiError, ApiResult};
use crate::models::{App, AppPort, Build, Instance};

/// Shared application state handed to every request handler.
#[derive(Clone)]
pub struct AppState {
    pub operations: crate::operations::Operations,
    pub db: SqlitePool,
    pub config: Config,
    pub docker: DockerEngine,
    pub caddy: CaddyClient,
    pub sessions: crate::auth::SessionStore,
    /// Single-user mode: every app belongs to this user.
    pub owner_id: i64,
}

impl AppState {
    pub fn deployer(&self) -> Deployer {
        Deployer {
            operations: self.operations.clone(),
            db: self.db.clone(),
            docker: self.docker.clone(),
            caddy: self.caddy.clone(),
            config: self.config.clone(),
        }
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/version", get(version))
        .route("/api/caddy/status", get(caddy_status))
        .route("/api/apps", get(list_apps).post(create_app))
        .route("/api/apps/{id}", get(get_app).delete(delete_app))
        .route("/api/apps/{id}/settings", post(update_app_settings))
        .route("/api/apps/{id}/readiness", post(update_readiness))
        .route("/api/apps/{id}/ports", get(list_app_ports))
        .route(
            "/api/apps/{id}/ports/{port}/domain",
            post(update_port_domain),
        )
        .route(
            "/api/apps/{id}/ports/{port}/external",
            post(update_port_external),
        )
        .route("/api/apps/{id}/deploy", post(deploy_app))
        .route("/api/apps/{id}/builds", get(list_builds))
        .route("/api/builds/{id}/rollback", post(rollback_build))
        .route("/api/apps/{id}/instances", get(list_instances))
        .route("/api/instances/{id}/restart", post(restart_instance))
        .route("/api/instances/{id}/stop", post(stop_instance))
        .route("/api/instances/{id}/logs", get(instance_logs))
        .route("/api/instances/{id}/stats", get(instance_stats))
        .with_state(state)
}

#[derive(Serialize)]
struct Health {
    status: &'static str,
    db: &'static str,
}

/// Liveness + DB readiness probe.
async fn healthz(State(state): State<AppState>) -> Json<Health> {
    let db = match sqlx::query("SELECT 1").execute(&state.db).await {
        Ok(_) => "ok",
        Err(_) => "down",
    };
    Json(Health { status: "ok", db })
}

#[derive(Serialize)]
struct Version {
    name: &'static str,
    version: &'static str,
    base_domain: String,
}

async fn version(State(state): State<AppState>) -> Json<Version> {
    Json(Version {
        name: env!("CARGO_PKG_NAME"),
        version: env!("CARGO_PKG_VERSION"),
        base_domain: state.config.base_domain.clone(),
    })
}

#[derive(Serialize)]
struct CaddyStatus {
    online: bool,
}

async fn caddy_status(State(state): State<AppState>) -> Json<CaddyStatus> {
    Json(CaddyStatus {
        online: state.caddy.is_online().await,
    })
}

// --- Apps ------------------------------------------------------------------

async fn list_apps(State(state): State<AppState>) -> ApiResult<Json<Vec<App>>> {
    Ok(Json(App::list(&state.db, state.owner_id).await?))
}

async fn get_app(State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<Json<App>> {
    Ok(Json(App::get(&state.db, id).await?))
}

#[derive(Deserialize)]
struct CreateApp {
    name: String,
    repo_url: String,
    #[serde(default = "default_branch")]
    default_branch: String,
    domain: String,
    /// Optional host directory to bind-mount for persistent data.
    #[serde(default)]
    data_dir: Option<String>,
    /// Where the data directory appears inside the container (default `/data`).
    #[serde(default)]
    mount_path: Option<String>,
}

fn default_branch() -> String {
    "main".to_string()
}

async fn create_app(
    State(state): State<AppState>,
    Json(body): Json<CreateApp>,
) -> ApiResult<(StatusCode, Json<App>)> {
    let _configuration_guard = state.operations.configuration.lock().await;
    if body.name.trim().is_empty() {
        return Err(ApiError::BadRequest("name is required".into()));
    }
    if body.repo_url.trim().is_empty() {
        return Err(ApiError::BadRequest("repo_url is required".into()));
    }
    let domain = validate_subdomain(&body.domain)?;
    if AppPort::domain_taken(&state.db, &domain, -1, -1).await? {
        return Err(ApiError::BadRequest(format!(
            "domain '{domain}' is already in use"
        )));
    }
    if crate::proxy::host_taken(
        &state.db,
        &format!("{domain}.{}", state.config.base_domain),
        -1,
    )
    .await?
    {
        return Err(ApiError::BadRequest(
            "domain is reserved by an external Caddy route".into(),
        ));
    }
    let (data_dir, mount_path) =
        validate_data_mount(body.data_dir.as_deref(), body.mount_path.as_deref())?;

    let app = App::create(
        &state.db,
        state.owner_id,
        body.name.trim(),
        body.repo_url.trim(),
        body.default_branch.trim(),
        &domain,
        data_dir.as_deref(),
        mount_path.as_deref(),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(app)))
}

#[derive(Deserialize)]
struct UpdateSettings {
    /// Host directory for persistent data; `null`/empty clears it.
    #[serde(default)]
    data_dir: Option<String>,
    /// Container mount path for the data directory (default `/data`).
    #[serde(default)]
    mount_path: Option<String>,
}

async fn update_app_settings(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<UpdateSettings>,
) -> ApiResult<Json<App>> {
    let _configuration_guard = state.operations.configuration.lock().await;
    App::get(&state.db, id).await?;
    let (data_dir, mount_path) =
        validate_data_mount(body.data_dir.as_deref(), body.mount_path.as_deref())?;
    App::set_data_mount(&state.db, id, data_dir.as_deref(), mount_path.as_deref()).await?;
    Ok(Json(App::get(&state.db, id).await?))
}

#[derive(Deserialize)]
struct ReadinessSettings {
    timeout_secs: i64,
    #[serde(default)]
    path_override: Option<String>,
}

pub(crate) fn validate_readiness(
    timeout: i64,
    path: Option<&str>,
) -> Result<Option<String>, ApiError> {
    if !(10..=3600).contains(&timeout) {
        return Err(ApiError::BadRequest(
            "readiness timeout must be between 10 and 3600 seconds".into(),
        ));
    }
    let path = path.map(str::trim).filter(|p| !p.is_empty());
    if let Some(path) = path {
        if path.len() > 2048
            || !path.starts_with('/')
            || path.starts_with("//")
            || path.chars().any(char::is_control)
        {
            return Err(ApiError::BadRequest(
                "healthcheck path must be an absolute HTTP path".into(),
            ));
        }
    }
    Ok(path.map(str::to_owned))
}

async fn update_readiness(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<ReadinessSettings>,
) -> ApiResult<Json<App>> {
    let path = validate_readiness(body.timeout_secs, body.path_override.as_deref())?;
    let _guard = state.operations.configuration.lock().await;
    App::get(&state.db, id).await?;
    App::set_readiness(&state.db, id, body.timeout_secs, path.as_deref()).await?;
    Ok(Json(App::get(&state.db, id).await?))
}

/// Validate the persistent-data mount inputs. Returns the normalized
/// `(data_dir, mount_path)` to store: both `None` when no host path is given, an
/// absolute host path otherwise, and a `mount_path` only when a host path is set.
pub(crate) fn validate_data_mount(
    data_dir: Option<&str>,
    mount_path: Option<&str>,
) -> Result<(Option<String>, Option<String>), ApiError> {
    let host = data_dir.map(str::trim).filter(|s| !s.is_empty());
    let target = mount_path.map(str::trim).filter(|s| !s.is_empty());

    let Some(host) = host else {
        // No host directory => clear the mount entirely (target is meaningless).
        return Ok((None, None));
    };
    if !std::path::Path::new(host).is_absolute() {
        return Err(ApiError::BadRequest(format!(
            "data directory must be an absolute path, got '{host}'"
        )));
    }
    if let Some(t) = target {
        if !std::path::Path::new(t).is_absolute() {
            return Err(ApiError::BadRequest(format!(
                "container mount path must be absolute, got '{t}'"
            )));
        }
    }
    Ok((Some(host.to_string()), target.map(str::to_string)))
}

async fn list_app_ports(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<AppPort>>> {
    App::get(&state.db, id).await?;
    Ok(Json(AppPort::list_for_app(&state.db, id).await?))
}

#[derive(Deserialize)]
struct UpdatePortDomain {
    domain: String,
}

async fn update_port_domain(
    State(state): State<AppState>,
    Path((id, port)): Path<(i64, i64)>,
    Json(body): Json<UpdatePortDomain>,
) -> ApiResult<Json<AppPort>> {
    let row = set_port_domain(&state, id, port, &body.domain).await?;
    Ok(Json(row))
}

#[derive(Deserialize)]
struct UpdatePortExternal {
    /// Fixed 0.0.0.0 host port for this container port; `null` clears it.
    external_port: Option<i64>,
}

async fn update_port_external(
    State(state): State<AppState>,
    Path((id, port)): Path<(i64, i64)>,
    Json(body): Json<UpdatePortExternal>,
) -> ApiResult<Json<AppPort>> {
    let row = set_port_external(&state, id, port, body.external_port).await?;
    Ok(Json(row))
}

/// Set (or clear) the fixed external port of one container port. Takes effect
/// on the next deploy (the running container keeps its current bindings).
/// Shared by the JSON API and the web UI.
pub(crate) async fn set_port_external(
    state: &AppState,
    app_id: i64,
    container_port: i64,
    external_port: Option<i64>,
) -> Result<AppPort, ApiError> {
    let _configuration_guard = state.operations.configuration.lock().await;
    App::get(&state.db, app_id).await?;
    AppPort::get(&state.db, app_id, container_port)
        .await?
        .ok_or(ApiError::NotFound)?;

    let port = validate_external_port(external_port)?;
    if let Some(p) = port {
        if AppPort::external_port_taken(&state.db, p, app_id, container_port).await? {
            return Err(ApiError::BadRequest(format!(
                "external port {p} is already used by another app/port"
            )));
        }
    }
    AppPort::set_external_port(&state.db, app_id, container_port, port).await?;

    AppPort::get(&state.db, app_id, container_port)
        .await?
        .ok_or(ApiError::NotFound)
}

/// Validate a subdomain label: lowercase it and require a DNS-label shape
/// (letters/digits/hyphens, no leading/trailing hyphen, at most 63 chars).
pub(crate) fn validate_subdomain(domain: &str) -> Result<String, ApiError> {
    let label = domain.trim().to_ascii_lowercase();
    let valid = !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid {
        return Err(ApiError::BadRequest(format!(
            "'{domain}' is not a valid subdomain label (use letters, digits and hyphens)"
        )));
    }
    if label == "samoswallow" {
        return Err(ApiError::BadRequest(
            "'samoswallow' is reserved for the control plane".into(),
        ));
    }
    Ok(label)
}

/// Change the domain label of one container port of an app and re-point its
/// Caddy route right away (no redeploy needed). When the primary port is
/// renamed the app's own `domain` is updated too, so they stay in sync.
/// Shared by the JSON API and the web UI.
pub(crate) async fn set_port_domain(
    state: &AppState,
    app_id: i64,
    container_port: i64,
    domain: &str,
) -> Result<AppPort, ApiError> {
    let _configuration_guard = state.operations.configuration.lock().await;
    App::get(&state.db, app_id).await?;
    let row = AppPort::get(&state.db, app_id, container_port)
        .await?
        .ok_or(ApiError::NotFound)?;

    let label = validate_subdomain(domain)?;
    if AppPort::domain_taken(&state.db, &label, app_id, container_port).await? {
        return Err(ApiError::BadRequest(format!(
            "domain '{label}' is already in use"
        )));
    }

    if crate::proxy::host_taken(
        &state.db,
        &format!("{label}.{}", state.config.base_domain),
        -1,
    )
    .await?
    {
        return Err(ApiError::BadRequest(
            "domain is reserved by an external Caddy route".into(),
        ));
    }
    // Gather live upstreams before starting the write transaction.
    let primary_port = AppPort::list_for_app(&state.db, app_id)
        .await?
        .first()
        .map(|r| r.container_port)
        .unwrap_or(container_port);
    let mut upstreams = Vec::new();
    if let Ok(instances) = Instance::list_running_for_app(&state.db, app_id).await {
        for inst in instances {
            if let Some(hp) = inst.port_map(primary_port).get(&container_port) {
                upstreams.push(format!("127.0.0.1:{hp}"));
            }
        }
    }
    let mut tx = state.db.begin().await?;
    sqlx::query("UPDATE app_ports SET domain=? WHERE app_id=? AND container_port=?")
        .bind(&label)
        .bind(app_id)
        .bind(container_port)
        .execute(&mut *tx)
        .await?;
    if row.idx == 0 {
        sqlx::query("UPDATE apps SET domain=? WHERE id=?")
            .bind(&label)
            .bind(app_id)
            .execute(&mut *tx)
            .await?;
    }

    if row.protocol == "tcp" && !upstreams.is_empty() {
        let host = format!("{label}.{}", state.config.base_domain);
        state
            .caddy
            .sync_app_port_route(app_id, container_port, &host, &upstreams)
            .await
            .map_err(ApiError::Internal)?;
    }
    if let Err(error) = tx.commit().await {
        if row.protocol == "tcp" && !upstreams.is_empty() {
            state
                .caddy
                .sync_app_port_route(
                    app_id,
                    container_port,
                    &format!("{}.{}", row.domain, state.config.base_domain),
                    &upstreams,
                )
                .await
                .map_err(ApiError::Internal)?;
        }
        return Err(error.into());
    }

    AppPort::get(&state.db, app_id, container_port)
        .await?
        .ok_or(ApiError::NotFound)
}

/// Validate a user-supplied external port: must be in 1..=65535, or `None` to
/// clear. Returns the normalized value to store.
pub(crate) fn validate_external_port(port: Option<i64>) -> Result<Option<i64>, ApiError> {
    match port {
        None => Ok(None),
        Some(p) if (1..=65535).contains(&p) => Ok(Some(p)),
        Some(p) => Err(ApiError::BadRequest(format!(
            "external_port {p} is out of range (1-65535)"
        ))),
    }
}

async fn delete_app(State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    let _app_guard = state.operations.app(id).await;
    let _configuration_guard = state.operations.configuration.lock().await;
    // Stop any running instances and drop the Caddy routes before deleting.
    if let Ok(instances) = Instance::list_running_for_app(&state.db, id).await {
        for inst in instances {
            if let Some(cid) = &inst.container_id {
                let _ = state.docker.stop_and_remove(cid).await;
            }
        }
    }
    if let Ok(ports) = AppPort::list_for_app(&state.db, id).await {
        for p in ports {
            let _ = state
                .caddy
                .remove_app_port_route(id, p.container_port)
                .await;
        }
    }
    let _ = state.caddy.remove_app_route(id).await;

    if App::delete(&state.db, id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

// --- Deploy / builds / instances ------------------------------------------

async fn deploy_app(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<DeployResult>> {
    // Ensure the app exists for a clean 404 before the heavy lifting.
    App::get(&state.db, id).await?;
    let result = state
        .deployer()
        .deploy(id)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(result))
}

async fn list_builds(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<Build>>> {
    Ok(Json(Build::list(&state.db, id).await?))
}

async fn rollback_build(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<DeployResult>> {
    let result = state
        .deployer()
        .rollback(id)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(result))
}

async fn list_instances(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Vec<Instance>>> {
    Ok(Json(Instance::list_for_app(&state.db, id).await?))
}

async fn restart_instance(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let inst = Instance::get(&state.db, id).await?;
    let _app_guard = state.operations.app(inst.app_id).await;
    let _configuration_guard = state.operations.configuration.lock().await;
    let app = App::get(&state.db, inst.app_id).await?;
    state
        .config
        .require_volume(app.data_dir.as_deref())
        .map_err(ApiError::Internal)?;
    let cid = inst
        .container_id
        .ok_or_else(|| ApiError::BadRequest("instance has no container".into()))?;
    state
        .docker
        .restart(&cid)
        .await
        .map_err(ApiError::Internal)?;
    Instance::set_status(&state.db, id, "running").await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn stop_instance(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<StatusCode> {
    let inst = Instance::get(&state.db, id).await?;
    let _app_guard = state.operations.app(inst.app_id).await;
    let _configuration_guard = state.operations.configuration.lock().await;
    if let Some(cid) = &inst.container_id {
        state
            .docker
            .stop_and_remove(cid)
            .await
            .map_err(ApiError::Internal)?;
    }
    Instance::set_status(&state.db, id, "stopped").await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct LogsQuery {
    #[serde(default = "default_tail")]
    tail: String,
}

fn default_tail() -> String {
    "200".to_string()
}

#[derive(Serialize)]
struct LogsResponse {
    logs: String,
}

async fn instance_logs(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(q): Query<LogsQuery>,
) -> ApiResult<Json<LogsResponse>> {
    let inst = Instance::get(&state.db, id).await?;
    let cid = inst
        .container_id
        .ok_or_else(|| ApiError::BadRequest("instance has no container".into()))?;
    let logs = state
        .docker
        .logs(&cid, &q.tail)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(LogsResponse { logs }))
}

async fn instance_stats(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<StatsSnapshot>> {
    let inst = Instance::get(&state.db, id).await?;
    let cid = inst
        .container_id
        .ok_or_else(|| ApiError::BadRequest("instance has no container".into()))?;
    let stats = state
        .docker
        .stats_snapshot(&cid)
        .await
        .map_err(ApiError::Internal)?;
    Ok(Json(stats))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_validation() {
        assert_eq!(
            validate_readiness(180, Some(" /ping ")).unwrap().as_deref(),
            Some("/ping")
        );
        assert_eq!(validate_readiness(10, Some(" ")).unwrap(), None);
        assert!(validate_readiness(9, Some("/ping")).is_err());
        assert!(validate_readiness(3601, Some("/ping")).is_err());
        assert!(validate_readiness(180, Some("https://example.test/")).is_err());
        assert!(validate_readiness(180, Some("//example.test/")).is_err());
        assert!(validate_readiness(180, Some("/ping\nextra")).is_err());
    }

    #[tokio::test]
    async fn readiness_settings_persist_without_changing_data_mount() {
        let state = crate::test_support::state("http://127.0.0.1:1", "http://127.0.0.1:2").await;
        let app = App::create(
            &state.db,
            state.owner_id,
            "navidrome",
            "repo",
            "main",
            "navidrome",
            Some("/data/music"),
            Some("/data"),
        )
        .await
        .unwrap();
        let Json(updated) = update_readiness(
            State(state.clone()),
            Path(app.id),
            Json(ReadinessSettings {
                timeout_secs: 300,
                path_override: Some("/ping".into()),
            }),
        )
        .await
        .unwrap();
        assert_eq!(updated.readiness_timeout_secs, 300);
        assert_eq!(updated.readiness_path_override.as_deref(), Some("/ping"));
        assert_eq!(updated.data_dir.as_deref(), Some("/data/music"));
        assert_eq!(updated.mount_path.as_deref(), Some("/data"));
        let Json(reset) = update_readiness(
            State(state),
            Path(app.id),
            Json(ReadinessSettings {
                timeout_secs: 180,
                path_override: None,
            }),
        )
        .await
        .unwrap();
        assert!(reset.readiness_path_override.is_none());
    }

    #[test]
    fn external_port_validation() {
        assert_eq!(validate_external_port(None).unwrap(), None);
        assert_eq!(validate_external_port(Some(8081)).unwrap(), Some(8081));
        assert_eq!(validate_external_port(Some(1)).unwrap(), Some(1));
        assert_eq!(validate_external_port(Some(65535)).unwrap(), Some(65535));
        assert!(validate_external_port(Some(0)).is_err());
        assert!(validate_external_port(Some(65536)).is_err());
        assert!(validate_external_port(Some(-1)).is_err());
    }

    #[test]
    fn subdomain_validation() {
        assert_eq!(validate_subdomain("My-App").unwrap(), "my-app");
        assert_eq!(validate_subdomain("  demo3000 ").unwrap(), "demo3000");
        assert!(validate_subdomain("").is_err());
        assert!(validate_subdomain("-bad").is_err());
        assert!(validate_subdomain("bad-").is_err());
        assert!(validate_subdomain("has.dot").is_err());
        assert!(validate_subdomain("under_score").is_err());
        assert!(validate_subdomain("samoswallow").is_err());
        assert!(validate_subdomain(&"a".repeat(64)).is_err());
    }

    #[test]
    fn data_mount_validation() {
        // Nothing set => fully cleared.
        assert_eq!(validate_data_mount(None, None).unwrap(), (None, None));
        assert_eq!(
            validate_data_mount(Some("  "), Some("/data")).unwrap(),
            (None, None)
        );
        // Absolute host path, default container path.
        assert_eq!(
            validate_data_mount(Some("/srv/app-data"), None).unwrap(),
            (Some("/srv/app-data".to_string()), None)
        );
        // Both absolute.
        assert_eq!(
            validate_data_mount(Some("/srv/app-data"), Some("/var/lib/app")).unwrap(),
            (
                Some("/srv/app-data".to_string()),
                Some("/var/lib/app".to_string())
            )
        );
        // Relative paths are rejected.
        assert!(validate_data_mount(Some("relative/dir"), None).is_err());
        assert!(validate_data_mount(Some("/ok"), Some("rel")).is_err());
    }
}
