use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::Router;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use tracing::{info, warn};

use crate::api::AppState;
use crate::models::App;

type HmacSha256 = Hmac<Sha256>;

/// Webhook routes. These are intentionally outside the auth gate (external
/// services call them) and are protected by per-app HMAC signatures instead.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/hooks/{id}", post(handle))
        .with_state(state)
}

/// Handle an incoming push webhook (GitHub-compatible).
///
/// - Verifies the `X-Hub-Signature-256` HMAC against the app's secret.
/// - Responds to GitHub `ping` events.
/// - On a push to the app's default branch, triggers a deploy in the background
///   and returns 202 immediately (builds outlast GitHub's delivery timeout).
async fn handle(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, &'static str) {
    let app = match App::get(&state.db, id).await {
        Ok(a) => a,
        Err(_) => return (StatusCode::NOT_FOUND, "unknown app"),
    };

    // Verify signature if the app has a secret (it always does after creation).
    if let Some(secret) = app.webhook_secret.as_deref() {
        if !signature_valid(secret, &headers, &body) {
            warn!(app = %app.name, "webhook rejected: bad signature");
            return (StatusCode::UNAUTHORIZED, "bad signature");
        }
    }

    if let Some(event) = headers.get("X-GitHub-Event") {
        if event == "ping" {
            return (StatusCode::OK, "pong");
        }
        if event != "push" || !updates_branch(&body, &app.default_branch) {
            info!(app = %app.name, "webhook ignored: no update to tracked branch");
            return (StatusCode::OK, "ignored: no branch update");
        }
    }

    info!(app = %app.name, "webhook accepted — deploying in background");
    let deployer = state.deployer();
    tokio::spawn(async move {
        if let Err(e) = deployer.deploy(id).await {
            warn!(app_id = id, error = %e, "background deploy failed");
        }
    });

    (StatusCode::ACCEPTED, "accepted")
}

/// Constant-time verification of the GitHub `X-Hub-Signature-256` header.
fn signature_valid(secret: &str, headers: &HeaderMap, body: &[u8]) -> bool {
    let header = match headers
        .get("X-Hub-Signature-256")
        .and_then(|v| v.to_str().ok())
    {
        Some(h) => h,
        None => return false,
    };
    let hex_sig = match header.strip_prefix("sha256=") {
        Some(s) => s,
        None => return false,
    };
    let provided = match hex::decode(hex_sig) {
        Ok(b) => b,
        Err(_) => return false,
    };

    let mut mac = match HmacSha256::new_from_slice(secret.as_bytes()) {
        Ok(m) => m,
        Err(_) => return false,
    };
    mac.update(body);
    mac.verify_slice(&provided).is_ok()
}

/// GitHub also sends push events for tag changes and branch deletions.
fn updates_branch(body: &[u8], branch: &str) -> bool {
    #[derive(serde::Deserialize)]
    struct Push {
        #[serde(rename = "ref")]
        reference: String,
        #[serde(default)]
        deleted: bool,
    }
    let Ok(push) = serde_json::from_slice::<Push>(body) else {
        return false;
    };
    !push.deleted && push.reference.strip_prefix("refs/heads/") == Some(branch)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_branch_updates_and_minimal_local_pushes() {
        assert!(updates_branch(br#"{"ref":"refs/heads/main"}"#, "main"));
        assert!(updates_branch(
            br#"{"ref":"refs/heads/site/prod","deleted":false,"forced":true}"#,
            "site/prod"
        ));
    }

    #[test]
    fn ignores_unrelated_and_invalid_pushes() {
        for body in [
            r#"{"ref":"refs/heads/data"}"#,
            r#"{"ref":"refs/tags/main"}"#,
            r#"{"ref":"refs/heads/main","deleted":true}"#,
            r#"{"ref":"refs/heads/main","deleted":"false"}"#,
            r#"{"ref":null}"#,
            "{}",
            "not JSON",
        ] {
            assert!(!updates_branch(body.as_bytes(), "main"), "{body}");
        }
    }
}
