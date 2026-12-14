use std::sync::Arc;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct CaddyClient {
    admin_url: String,
    http: reqwest::Client,
    writes: Arc<Mutex<()>>,
}

impl CaddyClient {
    pub fn new(admin_url: impl Into<String>) -> Self {
        Self {
            admin_url: admin_url.into(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .expect("HTTP client"),
            writes: Arc::new(Mutex::new(())),
        }
    }

    pub async fn is_online(&self) -> bool {
        self.http
            .get(format!("{}/config/", self.admin_url))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false)
    }

    /// Caddy applies each config write atomically. Read-modify-write with ETag
    /// preserves other apps and rejects concurrent edits, including other clients.
    async fn edit_routes(&self, prefix: &str, replacements: &[Value]) -> Result<Vec<Value>> {
        let _guard = self.writes.lock().await;
        for _ in 0..5 {
            let response = self
                .http
                .get(format!("{}/config/", self.admin_url))
                .send()
                .await?
                .error_for_status()?;
            let etag = response.headers().get(reqwest::header::ETAG).cloned();
            let mut config: Value = response.json().await?;
            if config.is_null() {
                config = json!({});
            }
            // Only create missing structure; preserve TLS, logging and other servers.
            if config.pointer("/apps/http/servers/srv0").is_none() {
                config["apps"]["http"]["servers"]["srv0"] = json!({
                    "listen": [":80", ":443"], "protocols": ["h1", "h2"], "routes": []
                });
            }
            let server = &mut config["apps"]["http"]["servers"]["srv0"];
            // Keep the established h1/h2 setting when upgrading an existing
            // Caddy config; h3's UDP listener prevents some hot reloads.
            server["protocols"] = json!(["h1", "h2"]);
            if server.get("routes").is_none() {
                server["routes"] = json!([]);
            }
            let routes = server["routes"]
                .as_array_mut()
                .context("Caddy routes must be an array")?;
            let belongs = |r: &Value| {
                !prefix.is_empty()
                    && r["@id"].as_str().is_some_and(|id| {
                        id == prefix || id.strip_prefix(prefix).is_some_and(|s| s.starts_with('-'))
                    })
            };
            let old = routes.iter().filter(|r| belongs(r)).cloned().collect();
            routes.retain(|r| !belongs(r));
            routes.extend_from_slice(replacements);
            let mut request = self
                .http
                .post(format!("{}/config/", self.admin_url))
                .json(&config);
            if let Some(etag) = etag {
                request = request.header(reqwest::header::IF_MATCH, etag);
            }
            let response = request
                .send()
                .await
                .context("applying Caddy configuration")?;
            if response.status() == reqwest::StatusCode::PRECONDITION_FAILED {
                continue;
            }
            let status = response.status();
            anyhow::ensure!(
                status.is_success(),
                "Caddy rejected configuration: {status}: {}",
                response.text().await.unwrap_or_default()
            );
            return Ok(old);
        }
        anyhow::bail!("Caddy configuration changed concurrently; retry the operation")
    }

    pub async fn ensure_bootstrap(&self) -> Result<()> {
        self.edit_routes("", &[]).await?;
        Ok(())
    }

    pub fn route(id: String, host: &str, upstreams: &[String]) -> Value {
        let tls = upstreams.first().is_some_and(|u| u.starts_with("https://"));
        let mut proxy = json!({"handler": "reverse_proxy", "upstreams": upstreams.iter()
            .map(|u| json!({"dial": u.strip_prefix("https://").unwrap_or(u)})).collect::<Vec<_>>()});
        if tls {
            proxy["transport"] = json!({"protocol": "http", "tls": {}});
            proxy["headers"] =
                json!({"request": {"set": {"Host": ["{http.reverse_proxy.upstream.hostport}"]}}});
        } else if id.starts_with("swallow-route-")
            && host
                .split('.')
                .next()
                .and_then(|label| label.strip_prefix("samos-"))
                .is_some_and(|project| {
                    project.len() == 32 && project.bytes().all(|c| c.is_ascii_hexdigit())
                })
        {
            // Studio's relay can outlive the guest's idle HTTP connection.
            // A new upstream connection avoids hanging the next request.
            proxy["transport"] = json!({"protocol": "http", "keep_alive": {"enabled": false}});
        }
        json!({"@id": id, "match": [{"host": [host]}], "handle": [proxy]})
    }

    pub fn app_port_route(app_id: i64, port: i64, host: &str, upstreams: &[String]) -> Value {
        Self::route(format!("swallow-route-{app_id}-{port}"), host, upstreams)
    }

    pub async fn replace_app_routes(&self, app_id: i64, routes: &[Value]) -> Result<Vec<Value>> {
        self.edit_routes(&format!("swallow-route-{app_id}"), routes)
            .await
    }

    pub async fn sync_app_route(
        &self,
        app_id: i64,
        host: &str,
        upstreams: &[String],
    ) -> Result<()> {
        let id = format!("swallow-route-{app_id}");
        self.edit_routes(&id, &[Self::route(id.clone(), host, upstreams)])
            .await?;
        Ok(())
    }

    pub async fn sync_app_port_route(
        &self,
        app_id: i64,
        port: i64,
        host: &str,
        upstreams: &[String],
    ) -> Result<()> {
        let id = format!("swallow-route-{app_id}-{port}");
        self.edit_routes(&id, &[Self::route(id.clone(), host, upstreams)])
            .await?;
        Ok(())
    }

    pub async fn remove_app_port_route(&self, app_id: i64, port: i64) -> Result<()> {
        self.edit_routes(&format!("swallow-route-{app_id}-{port}"), &[])
            .await?;
        Ok(())
    }

    pub async fn remove_app_route(&self, app_id: i64) -> Result<()> {
        self.replace_app_routes(app_id, &[]).await?;
        Ok(())
    }

    pub async fn sync_self_route(&self, host: &str, upstream: &str) -> Result<()> {
        self.edit_routes(
            "swallow-self",
            &[Self::route("swallow-self".into(), host, &[upstream.into()])],
        )
        .await?;
        Ok(())
    }

    pub async fn replace_manual_routes(
        &self,
        routes: &[crate::proxy::ProxyRoute],
    ) -> Result<Vec<Value>> {
        let routes: Vec<_> = routes
            .iter()
            .map(|r| {
                Self::route(
                    format!("swallow-manual-{}", r.id),
                    &r.host,
                    &[r.upstream.clone()],
                )
            })
            .collect();
        self.edit_routes("swallow-manual", &routes).await
    }

    pub async fn restore_manual_routes(&self, routes: &[Value]) -> Result<()> {
        self.edit_routes("swallow-manual", routes).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::CaddyMock;
    use std::sync::atomic::Ordering;

    #[test]
    fn only_managed_studio_routes_disable_upstream_keepalive() {
        let host = "samos-0123456789abcdef0123456789abcdef.example.test";
        let upstreams = ["127.0.0.1:30123".to_string()];
        let studio = CaddyClient::app_port_route(7, 8080, host, &upstreams);
        assert_eq!(
            studio["handle"][0]["transport"]["keep_alive"]["enabled"],
            false
        );
        for route in [
            CaddyClient::app_port_route(8, 8080, "samos-other.example.test", &upstreams),
            CaddyClient::route("swallow-manual-7".into(), host, &upstreams),
        ] {
            assert!(route["handle"][0].get("transport").is_none());
        }
    }

    #[tokio::test]
    async fn atomic_replace_preserves_other_apps_manual_routes_and_config() {
        let mock = CaddyMock::default();
        *mock.config.lock().unwrap() = json!({"logging": {"logs": {}}, "apps": {"http": {"servers": {"srv0": {
            "listen": [":8181"], "routes": [
                {"@id":"swallow-route-1-80"}, {"@id":"swallow-route-10-80"},
                {"@id":"swallow-manual-1"}, {"@id":"swallow-self"}
            ]
        }}}}});
        let server = mock.server().await;
        let client = CaddyClient::new(&server.url);
        mock.conflict_once.store(true, Ordering::SeqCst);
        client
            .replace_app_routes(
                1,
                &[CaddyClient::app_port_route(
                    1,
                    8080,
                    "app.test",
                    &["127.0.0.1:9000".into()],
                )],
            )
            .await
            .unwrap();
        let config = mock.config.lock().unwrap().clone();
        assert_eq!(
            config["apps"]["http"]["servers"]["srv0"]["listen"],
            json!([":8181"])
        );
        let routes = config
            .pointer("/apps/http/servers/srv0/routes")
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(routes.len(), 4);
        assert!(routes.iter().any(|r| r["@id"] == "swallow-route-10-80"));
        assert!(routes.iter().any(|r| r["@id"] == "swallow-manual-1"));
        mock.reject.store(true, Ordering::SeqCst);
        assert!(client.replace_app_routes(1, &[]).await.is_err());
        assert_eq!(*mock.config.lock().unwrap(), config);
    }

    #[tokio::test]
    async fn concurrent_updates_preserve_both_routes() {
        let mock = CaddyMock::default();
        let server = mock.server().await;
        let client = CaddyClient::new(&server.url);
        let upstreams = ["127.0.0.1:8081".into()];
        let (a, b) = tokio::join!(
            client.sync_self_route("panel.test", "127.0.0.1:8080"),
            client.sync_app_port_route(2, 80, "app.test", &upstreams)
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(
            mock.config
                .lock()
                .unwrap()
                .pointer("/apps/http/servers/srv0/routes")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }
}

#[cfg(test)]
mod real_caddy_tests {
    use super::*;
    use crate::test_support;
    use axum::{routing::get, Router};

    /// Run explicitly on hosts with Caddy installed. Uses isolated high ports,
    /// its own config/state directory, and never touches the installed service.
    #[tokio::test]
    #[ignore = "requires the caddy binary and local socket access"]
    async fn real_caddy_routes_and_rejects_invalid_switch_atomically() {
        let backend =
            test_support::serve(Router::new().route("/", get(|| async { "compose backend" })))
                .await;
        let admin = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let listen = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let admin_addr = admin.local_addr().unwrap();
        let listen_addr = listen.local_addr().unwrap();
        let dir = std::env::temp_dir().join(format!("swallow-caddy-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = json!({
            "admin": {"listen": admin_addr.to_string()},
            "apps": {"http": {"servers": {"srv0": {
                "listen": [listen_addr.to_string()], "automatic_https": {"disable": true}, "routes": []
            }}}}
        });
        let path = dir.join("config.json");
        std::fs::write(&path, config.to_string()).unwrap();
        drop(admin);
        drop(listen);
        let mut child = tokio::process::Command::new("caddy")
            .args(["run", "--config"])
            .arg(&path)
            .env("XDG_DATA_HOME", dir.join("data"))
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .kill_on_drop(true)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("caddy must be installed");
        let client = CaddyClient::new(format!("http://{admin_addr}"));
        for _ in 0..100 {
            if client.is_online().await {
                break;
            }
            assert!(
                child.try_wait().unwrap().is_none(),
                "Caddy exited during startup"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let route = crate::proxy::ProxyRoute {
            id: 1,
            host: "compose.example.test".into(),
            upstream: backend.url.trim_start_matches("http://").into(),
        };
        client.replace_manual_routes(&[route]).await.unwrap();
        let http = reqwest::Client::new();
        let request = || {
            http.get(format!("http://{listen_addr}/"))
                .header("Host", "compose.example.test")
        };
        assert_eq!(
            request().send().await.unwrap().text().await.unwrap(),
            "compose backend"
        );
        // Invalid app switch cannot destroy the independently configured route.
        assert!(client.replace_app_routes(1, &[json!({"@id":"swallow-route-1-80", "handle":[{"handler":"nonexistent_test_handler"}]})]).await.is_err());
        assert_eq!(
            request().send().await.unwrap().text().await.unwrap(),
            "compose backend"
        );
        client.replace_manual_routes(&[]).await.unwrap();
        assert_ne!(
            request().send().await.unwrap().text().await.unwrap(),
            "compose backend"
        );
        child.kill().await.unwrap();
        child.wait().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
