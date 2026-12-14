use axum::{
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
};

pub struct Server {
    pub url: String,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}
pub async fn serve(router: Router) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Server { url, task }
}

#[derive(Clone, Default)]
pub struct CaddyMock {
    pub config: Arc<Mutex<Value>>,
    pub reject: Arc<AtomicBool>,
    pub conflict_once: Arc<AtomicBool>,
    revision: Arc<Mutex<u64>>,
}
impl CaddyMock {
    pub async fn server(&self) -> Server {
        serve(
            Router::new()
                .route("/config/", get(caddy_get).post(caddy_post))
                .with_state(self.clone()),
        )
        .await
    }
}
async fn caddy_get(State(mock): State<CaddyMock>) -> Response {
    let revision = mock.revision.lock().unwrap();
    let etag = format!("\"/config/ {revision}\"");
    ([("etag", etag)], Json(mock.config.lock().unwrap().clone())).into_response()
}
async fn caddy_post(
    State(mock): State<CaddyMock>,
    headers: HeaderMap,
    Json(config): Json<Value>,
) -> Response {
    if mock.reject.load(Ordering::SeqCst) {
        return (StatusCode::BAD_REQUEST, "injected invalid config").into_response();
    }
    if mock.conflict_once.swap(false, Ordering::SeqCst) {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    let mut revision = mock.revision.lock().unwrap();
    let expected = format!("\"/config/ {revision}\"");
    if headers.get("if-match").and_then(|s| s.to_str().ok()) != Some(expected.as_str()) {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    *mock.config.lock().unwrap() = config;
    *revision += 1;
    StatusCode::OK.into_response()
}

#[derive(Clone, Default)]
pub struct DockerMock {
    pub containers: Arc<Mutex<HashMap<String, bool>>>,
    pub events: Arc<Mutex<Vec<String>>>,
    pub creates: Arc<Mutex<Vec<Value>>>,
    pub fail_start: Arc<AtomicBool>,
    pub exit_candidate: Arc<AtomicBool>,
    pub fail_build: Arc<AtomicBool>,
    pub port: u16,
}
impl DockerMock {
    pub async fn server(&self) -> Server {
        serve(
            Router::new()
                .fallback(docker_request)
                .with_state(self.clone()),
        )
        .await
    }
}
async fn docker_request(
    State(mock): State<DockerMock>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let raw = uri.path().trim_start_matches('/');
    let path = match raw.split_once('/') {
        Some((version, rest))
            if version.starts_with('v')
                && version.as_bytes().get(1).is_some_and(u8::is_ascii_digit) =>
        {
            rest
        }
        _ => raw,
    }
    .to_string();
    mock.events.lock().unwrap().push(format!("{method} {path}"));
    if path == "build" {
        return if mock.fail_build.load(Ordering::SeqCst) {
            Json(json!({"error": "injected build failure"})).into_response()
        } else {
            Json(json!({"stream": "image built\n"})).into_response()
        };
    }
    if path.starts_with("images/") {
        return Json(json!({"Id": "sha256:immutable-test-image"})).into_response();
    }
    if path == "containers/create" {
        let mut creates = mock.creates.lock().unwrap();
        creates.push(serde_json::from_slice(&body).unwrap());
        let id = format!("candidate-{}", creates.len());
        mock.containers.lock().unwrap().insert(id.clone(), false);
        return (StatusCode::CREATED, Json(json!({"Id": id, "Warnings": []}))).into_response();
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts.first() == Some(&"containers") {
        let id = parts.get(1).unwrap_or(&"").to_string();
        if method == Method::DELETE {
            mock.containers.lock().unwrap().remove(&id);
            return StatusCode::NO_CONTENT.into_response();
        }
        if parts.get(2) == Some(&"start") {
            if id.starts_with("candidate-") && mock.fail_start.load(Ordering::SeqCst) {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"message": "injected start failure"})),
                )
                    .into_response();
            }
            mock.containers.lock().unwrap().insert(id, true);
            return StatusCode::NO_CONTENT.into_response();
        }
        if parts.get(2) == Some(&"stop") {
            mock.containers.lock().unwrap().insert(id, false);
            return StatusCode::NO_CONTENT.into_response();
        }
        if parts.get(2) == Some(&"json") {
            let running = mock.containers.lock().unwrap().get(&id).copied();
            let Some(mut running) = running else {
                return (StatusCode::NOT_FOUND, Json(json!({"message": "missing"})))
                    .into_response();
            };
            if id.starts_with("candidate-") && mock.exit_candidate.load(Ordering::SeqCst) {
                running = false;
            }
            let mut ports = serde_json::Map::new();
            if let Some(created) = mock.creates.lock().unwrap().last() {
                if let Some(bindings) = created["HostConfig"]["PortBindings"].as_object() {
                    for key in bindings.keys() {
                        ports.insert(
                            key.clone(),
                            json!([{"HostIp":"127.0.0.1", "HostPort":mock.port.to_string()}]),
                        );
                    }
                }
            }
            return Json(json!({"Id": id, "State": {"Running": running}, "NetworkSettings": {"Ports": ports}})).into_response();
        }
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({"message": format!("unexpected {method} {path}")})),
    )
        .into_response()
}

pub async fn state(caddy_url: &str, docker_url: &str) -> crate::api::AppState {
    let db = crate::db::connect("sqlite::memory:").await.unwrap();
    let owner_id = crate::models::ensure_default_user(&db).await.unwrap();
    crate::api::AppState {
        db,
        owner_id,
        docker: crate::docker::DockerEngine::for_test(docker_url),
        caddy: crate::caddy::CaddyClient::new(caddy_url),
        sessions: Default::default(),
        operations: Default::default(),
        config: crate::config::Config {
            volumes: Vec::new(),
            listen_addr: "127.0.0.1:8080".parse().unwrap(),
            database_url: "sqlite::memory:".into(),
            base_domain: "example.test".into(),
            state_dir: std::env::temp_dir().join(format!("swallow-test-{}", uuid::Uuid::new_v4())),
            caddy_admin_url: caddy_url.into(),
        },
    }
}
