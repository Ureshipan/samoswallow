use axum::{
    extract::{Form, Path, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use maud::{html, Markup};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::{
    api::AppState,
    error::{ApiError, ApiResult},
    models::AppPort,
};

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct ProxyRoute {
    pub id: i64,
    pub host: String,
    pub upstream: String,
}

#[derive(Clone, Default, Deserialize)]
pub struct RouteInput {
    pub host: String,
    pub upstream: String,
}

pub async fn list(db: &SqlitePool) -> sqlx::Result<Vec<ProxyRoute>> {
    sqlx::query_as("SELECT id, host, upstream FROM proxy_routes ORDER BY host")
        .fetch_all(db)
        .await
}

pub async fn host_taken(db: &SqlitePool, host: &str, except: i64) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM proxy_routes WHERE host=? COLLATE NOCASE AND id!=?)",
    )
    .bind(host)
    .bind(except)
    .fetch_one(db)
    .await
}

fn validate(input: &RouteInput) -> Result<(String, String), ApiError> {
    let host = input.host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty()
        || host.len() > 253
        || !host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        })
    {
        return Err(ApiError::BadRequest(
            "Укажите доменное имя без схемы, пути и порта.".into(),
        ));
    }
    let raw = input.upstream.trim();
    let url_text = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("http://{raw}")
    };
    let url = reqwest::Url::parse(&url_text).map_err(|_| {
        ApiError::BadRequest(
            "Адрес сервиса: host:port, http://host:port или https://host:port.".into(),
        )
    })?;
    if !["http", "https"].contains(&url.scheme())
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || url.port_or_known_default() == Some(0)
    {
        return Err(ApiError::BadRequest(
            "Адрес сервиса должен содержать только HTTP(S) хост и порт, без пути или пароля."
                .into(),
        ));
    }
    let authority = format!(
        "{}:{}",
        url.host_str().unwrap(),
        url.port_or_known_default().unwrap()
    );
    let upstream = if url.scheme() == "https" {
        format!("https://{authority}")
    } else {
        authority
    };
    Ok((host, upstream))
}

async fn save(state: &AppState, id: Option<i64>, input: &RouteInput) -> ApiResult<()> {
    let (host, upstream) = validate(input)?;
    let _guard = state.operations.configuration.lock().await;
    if host == format!("samoswallow.{}", state.config.base_domain) {
        return Err(ApiError::BadRequest(
            "Этот домен занят интерфейсом samoswallow.".into(),
        ));
    }
    if host_taken(&state.db, &host, id.unwrap_or(-1)).await? {
        return Err(ApiError::BadRequest(
            "Этот домен уже используется внешним маршрутом.".into(),
        ));
    }
    if let Some(label) = host.strip_suffix(&format!(".{}", state.config.base_domain)) {
        if AppPort::domain_taken(&state.db, label, -1, -1).await? {
            return Err(ApiError::BadRequest(
                "Этот домен занят приложением samoswallow.".into(),
            ));
        }
    }
    let mut tx = state.db.begin().await?;
    if let Some(id) = id {
        let result = sqlx::query("UPDATE proxy_routes SET host=?, upstream=? WHERE id=?")
            .bind(&host)
            .bind(&upstream)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if result.rows_affected() == 0 {
            return Err(ApiError::NotFound);
        }
    } else {
        sqlx::query("INSERT INTO proxy_routes(host,upstream) VALUES (?,?)")
            .bind(&host)
            .bind(&upstream)
            .execute(&mut *tx)
            .await?;
    }
    let routes = sqlx::query_as("SELECT id, host, upstream FROM proxy_routes ORDER BY host")
        .fetch_all(&mut *tx)
        .await?;
    let previous = state
        .caddy
        .replace_manual_routes(&routes)
        .await
        .map_err(ApiError::Internal)?;
    if let Err(e) = tx.commit().await {
        state
            .caddy
            .restore_manual_routes(&previous)
            .await
            .map_err(ApiError::Internal)?;
        return Err(e.into());
    }
    Ok(())
}

async fn delete(state: &AppState, id: i64) -> ApiResult<()> {
    let _guard = state.operations.configuration.lock().await;
    let mut tx = state.db.begin().await?;
    if sqlx::query("DELETE FROM proxy_routes WHERE id=?")
        .bind(id)
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 0
    {
        return Err(ApiError::NotFound);
    }
    let routes = sqlx::query_as("SELECT id, host, upstream FROM proxy_routes ORDER BY host")
        .fetch_all(&mut *tx)
        .await?;
    let previous = state
        .caddy
        .replace_manual_routes(&routes)
        .await
        .map_err(ApiError::Internal)?;
    if let Err(e) = tx.commit().await {
        state
            .caddy
            .restore_manual_routes(&previous)
            .await
            .map_err(ApiError::Internal)?;
        return Err(e.into());
    }
    Ok(())
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/caddy", get(page).post(create))
        .route("/caddy/{id}", post(update))
        .route("/caddy/{id}/delete", post(remove))
        .route("/api/caddy/routes", get(api_list).post(api_create))
        .route(
            "/api/caddy/routes/{id}",
            axum::routing::put(api_update).delete(api_delete),
        )
        .with_state(state)
}

fn form(action: &str, input: &RouteInput, label: &str) -> Markup {
    html! {
        form method="post" action=(action) {
            div class="grid" {
                div { label { "Домен" } input type="text" name="host" value=(&input.host) placeholder="app.example.com" required; }
                div { label { "Адрес сервиса" } input type="text" name="upstream" value=(&input.upstream) placeholder="127.0.0.1:3000" required; }
            }
            p { button class="primary" type="submit" { (label) } }
        }
    }
}

async fn render(
    state: &AppState,
    error: Option<&str>,
    draft: Option<(Option<i64>, &RouteInput)>,
) -> ApiResult<Markup> {
    let routes = list(&state.db).await?;
    Ok(crate::web::layout(
        "Caddy",
        html! {
            h1 { "Caddy · внешние приложения" }
            p { "Добавляйте домены для веб-сервисов, запущенных через Docker Compose или напрямую на сервере." }
            p class="muted" { "Каждому порту можно назначить отдельный домен. DNS должен указывать на этот сервер. Адрес сервиса доступен с хоста, где работает Caddy; например, опубликуйте порт Compose как 127.0.0.1:3000:3000." }
            p class="muted" { "Поддерживаются HTTP и HTTPS, включая WebSocket. Для HTTPS к сервису используйте https://host:port с действительным сертификатом. Произвольные TCP/UDP-протоколы здесь не проксируются." }
            @if let Some(error) = error { div class="card" role="alert" { (error) } }
            @for route in &routes {
                div class="card" {
                    h2 { (route.host) }
                    (form(&format!("/caddy/{}", route.id), &draft.filter(|(id, _)| *id == Some(route.id)).map(|(_, input)| input.clone()).unwrap_or(RouteInput { host: route.host.clone(), upstream: route.upstream.clone() }), "Сохранить"))
                    form method="post" action=(format!("/caddy/{}/delete", route.id)) {
                        button class="danger" type="submit" { "Удалить маршрут" }
                    }
                }
            }
            @if routes.is_empty() { p class="muted" { "Внешних маршрутов пока нет." } }
            div class="card" {
                h2 { "Новый маршрут" }
                (form("/caddy", &draft.filter(|(id, _)| id.is_none()).map(|(_, input)| input.clone()).unwrap_or_default(), "Добавить"))
            }
        },
    ))
}

async fn page(State(state): State<AppState>) -> ApiResult<Markup> {
    render(&state, None, None).await
}

async fn form_result(
    state: &AppState,
    result: ApiResult<()>,
    draft: Option<(Option<i64>, &RouteInput)>,
) -> Response {
    match result {
        Ok(()) => Redirect::to("/caddy").into_response(),
        Err(error) => {
            let status = match &error {
                ApiError::BadRequest(_) => StatusCode::BAD_REQUEST,
                ApiError::NotFound => StatusCode::NOT_FOUND,
                _ => StatusCode::BAD_GATEWAY,
            };
            let message = match &error {
                ApiError::Internal(e) => format!(
                    "Не удалось применить маршрут: {e:#}. Проверьте доступность Caddy и повторите."
                ),
                _ => error.to_string(),
            };
            match render(state, Some(&message), draft).await {
                Ok(page) => (status, page).into_response(),
                Err(e) => e.into_response(),
            }
        }
    }
}
async fn create(State(state): State<AppState>, Form(input): Form<RouteInput>) -> Response {
    form_result(
        &state,
        save(&state, None, &input).await,
        Some((None, &input)),
    )
    .await
}
async fn update(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Form(input): Form<RouteInput>,
) -> Response {
    form_result(
        &state,
        save(&state, Some(id), &input).await,
        Some((Some(id), &input)),
    )
    .await
}
async fn remove(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    form_result(&state, delete(&state, id).await, None).await
}
async fn api_list(State(state): State<AppState>) -> ApiResult<Json<Vec<ProxyRoute>>> {
    Ok(Json(list(&state.db).await?))
}
async fn api_create(
    State(state): State<AppState>,
    Json(input): Json<RouteInput>,
) -> ApiResult<StatusCode> {
    save(&state, None, &input).await?;
    Ok(StatusCode::CREATED)
}
async fn api_update(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<RouteInput>,
) -> ApiResult<StatusCode> {
    save(&state, Some(id), &input).await?;
    Ok(StatusCode::NO_CONTENT)
}
async fn api_delete(State(state): State<AppState>, Path(id): Path<i64>) -> ApiResult<StatusCode> {
    delete(&state, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{self, CaddyMock};
    use std::sync::atomic::Ordering;

    #[test]
    fn validates_domains_and_upstreams() {
        let input = |host: &str, upstream: &str| RouteInput {
            host: host.into(),
            upstream: upstream.into(),
        };
        assert_eq!(
            validate(&input("APP.Example.com.", "127.0.0.1:3000")).unwrap(),
            ("app.example.com".into(), "127.0.0.1:3000".into())
        );
        assert_eq!(
            validate(&input("app.test", "https://service.test:8443"))
                .unwrap()
                .1,
            "https://service.test:8443"
        );
        assert_eq!(
            validate(&input("app.test", "[::1]:3000")).unwrap().1,
            "[::1]:3000"
        );
        for host in [
            "",
            "https://app.test",
            "*.example.com",
            "bad..test",
            "bad:80",
            "-bad.test",
        ] {
            assert!(validate(&input(host, "localhost:8080")).is_err(), "{host}");
        }
        for upstream in [
            "",
            "tcp://localhost:30",
            "http://user:pw@host:80",
            "host:0",
            "host:65536",
            "http://host/path",
            "host:80?x=1",
        ] {
            assert!(
                validate(&input("app.test", upstream)).is_err(),
                "{upstream}"
            );
        }
    }

    #[tokio::test]
    async fn crud_conflicts_failure_and_restore() {
        let mock = CaddyMock::default();
        let server = mock.server().await;
        let state = test_support::state(&server.url, &server.url).await;
        let input = RouteInput {
            host: "compose.example.test".into(),
            upstream: "127.0.0.1:3000".into(),
        };
        save(&state, None, &input).await.unwrap();
        let route = list(&state.db).await.unwrap().remove(0);
        assert!(save(&state, None, &input).await.is_err());
        let updated = RouteInput {
            host: "api.example.test".into(),
            upstream: "https://localhost:8443".into(),
        };
        mock.reject.store(true, Ordering::SeqCst);
        assert!(save(&state, Some(route.id), &updated).await.is_err());
        assert!(delete(&state, route.id).await.is_err());
        assert_eq!(list(&state.db).await.unwrap()[0].host, input.host);
        mock.reject.store(false, Ordering::SeqCst);
        save(&state, Some(route.id), &updated).await.unwrap();
        *mock.config.lock().unwrap() = serde_json::Value::Null;
        state
            .caddy
            .replace_manual_routes(&list(&state.db).await.unwrap())
            .await
            .unwrap();
        assert!(mock
            .config
            .lock()
            .unwrap()
            .to_string()
            .contains("api.example.test"));
        let reserved = RouteInput {
            host: "samoswallow.example.test".into(),
            upstream: "127.0.0.1:3000".into(),
        };
        assert!(save(&state, None, &reserved).await.is_err());
        crate::models::App::create(
            &state.db,
            state.owner_id,
            "owned",
            "repo",
            "main",
            "owned",
            None,
            None,
        )
        .await
        .unwrap();
        let owned = RouteInput {
            host: "owned.example.test".into(),
            upstream: "127.0.0.1:3000".into(),
        };
        assert!(save(&state, None, &owned).await.is_err());
        delete(&state, route.id).await.unwrap();
        assert!(list(&state.db).await.unwrap().is_empty());
    }
    #[tokio::test]
    async fn ui_and_api_require_auth_and_render_saved_routes() {
        let mock = CaddyMock::default();
        let caddy = mock.server().await;
        let state = test_support::state(&caddy.url, &caddy.url).await;
        let token = state.sessions.create();
        let router = router(state.clone()).layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::auth::require_auth,
        ));
        let server = test_support::serve(router).await;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        assert_eq!(
            http.get(format!("{}/api/caddy/routes", server.url))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            http.get(format!("{}/caddy", server.url))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::SEE_OTHER
        );
        let cookie = format!("swallow_session={token}");
        let response = http
            .post(format!("{}/caddy", server.url))
            .header("Cookie", &cookie)
            .form(&[
                ("host", "compose.example.test"),
                ("upstream", "127.0.0.1:3000"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let html = http
            .get(format!("{}/caddy", server.url))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(html.contains("compose.example.test"));
        assert!(html.contains("127.0.0.1:3000"));
        assert!(html.contains("Удалить маршрут"));
        mock.reject.store(true, Ordering::SeqCst);
        let response = http
            .post(format!("{}/caddy", server.url))
            .header("Cookie", cookie)
            .form(&[
                ("host", "retry.example.test"),
                ("upstream", "127.0.0.1:8081"),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let html = response.text().await.unwrap();
        assert!(html.contains("retry.example.test"));
        assert!(html.contains("Не удалось применить маршрут"));
        assert_eq!(list(&state.db).await.unwrap().len(), 1);
    }
}
