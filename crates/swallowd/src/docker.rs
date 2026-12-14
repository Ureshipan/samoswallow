use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use bollard::container::{
    Config, CreateContainerOptions, LogsOptions, RemoveContainerOptions, StartContainerOptions,
    StatsOptions, StopContainerOptions,
};
use bollard::image::BuildImageOptions;
use bollard::models::{HostConfig, PortBinding};
use bollard::Docker;
use futures_util::StreamExt;

use crate::manifest::Manifest;

/// Thin wrapper around the Docker daemon used by the control plane.
#[derive(Clone)]
pub struct DockerEngine {
    docker: Docker,
}

/// Result of running a container.
pub struct RunningContainer {
    pub container_id: String,
    pub ports: std::collections::BTreeMap<i64, i64>,
}

/// One published port of a container: which container port to expose on which
/// host port, and whether it is reachable from outside the host.
pub struct PortMap {
    pub container: u16,
    pub host: u16,
    /// `true` => bind to `0.0.0.0` (direct external access); `false` => bind
    /// to `127.0.0.1` so only Caddy (running locally) can reach it.
    pub external: bool,
    /// "tcp" or "udp".
    pub protocol: String,
}

/// Outcome of reconciling an existing container against Docker on startup.
#[derive(Debug, PartialEq, Eq)]
pub enum ContainerStatus {
    /// Already up — nothing to do.
    Running,
    /// Existed but was stopped (e.g. after a host reboot); we started it.
    Started,
    /// No such container anymore — the DB record is stale.
    Missing,
}

impl DockerEngine {
    #[cfg(test)]
    pub fn for_test(url: &str) -> Self {
        Self {
            docker: Docker::connect_with_http(url, 2, bollard::API_DEFAULT_VERSION).unwrap(),
        }
    }

    /// Connect to the local Docker daemon (unix socket / npipe / DOCKER_HOST).
    pub fn connect() -> Result<Self> {
        let docker =
            Docker::connect_with_local_defaults().context("connecting to Docker daemon")?;
        Ok(Self { docker })
    }

    /// Verify the daemon is reachable; returns the server version string.
    pub async fn ping(&self) -> Result<String> {
        let v = self.docker.version().await.context("docker version")?;
        Ok(v.version.unwrap_or_else(|| "unknown".to_string()))
    }

    /// Build an image from a local build context directory.
    ///
    /// Every log chunk is sent to `progress` as it arrives so the caller can
    /// persist/show it live. `tag` is the resulting image tag.
    pub async fn build_image(
        &self,
        context_dir: &Path,
        dockerfile: &str,
        tag: &str,
        progress: tokio::sync::mpsc::UnboundedSender<String>,
    ) -> Result<()> {
        let context_dir = context_dir.to_path_buf();
        let tar = tokio::task::spawn_blocking(move || tar_directory(&context_dir)).await??;
        // Uploading the context produces no build output, so announce it —
        // on a fat repo this phase alone can look like a hang.
        let _ = progress.send(format!(
            "==> контекст сборки: {:.1} МБ, загружаем в Docker…\n",
            tar.len() as f64 / (1024.0 * 1024.0)
        ));

        // Dockerfile path inside the tar must be relative; strip a leading "./".
        let dockerfile = dockerfile.trim_start_matches("./");

        let options = BuildImageOptions {
            dockerfile: dockerfile.to_string(),
            t: tag.to_string(),
            rm: true,
            forcerm: true,
            ..Default::default()
        };

        let mut stream = self.docker.build_image(options, None, Some(tar.into()));
        while let Some(item) = stream.next().await {
            let info = item.context("docker build stream error")?;
            if let Some(s) = info.stream {
                let _ = progress.send(s);
            }
            // Milestone status lines (base image pull etc.); the per-layer
            // progress-bar updates are skipped to keep the log readable.
            if let Some(status) = info.status.filter(|_| info.progress.is_none()) {
                let line = match &info.id {
                    Some(id) => format!("{id}: {status}\n"),
                    None => format!("{status}\n"),
                };
                let _ = progress.send(line);
            }
            if let Some(err) = info.error {
                anyhow::bail!("docker build failed: {err}");
            }
        }
        Ok(())
    }

    /// Create and start a container for the given image, publishing every
    /// declared container port on its assigned host port (see [`PortMap`]).
    pub async fn run_container(
        &self,
        image: &str,
        name: &str,
        manifest: &Manifest,
        ports: &[PortMap],
        data_mount: Option<(String, String)>,
    ) -> Result<RunningContainer> {
        let mut exposed = HashMap::new();
        let mut bindings = HashMap::new();
        for p in ports {
            let port_key = format!("{}/{}", p.container, p.protocol);
            exposed.insert(port_key.clone(), HashMap::new());
            let host_ip = if p.external { "0.0.0.0" } else { "127.0.0.1" };
            bindings.insert(
                port_key,
                Some(vec![PortBinding {
                    host_ip: Some(host_ip.to_string()),
                    host_port: Some(p.host.to_string()),
                }]),
            );
        }

        let env: Vec<String> = manifest
            .env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();

        // Cap container logs so they can't fill the disk: 3 rotated 10MB files.
        let mut log_opts = HashMap::new();
        log_opts.insert("max-size".to_string(), "10m".to_string());
        log_opts.insert("max-file".to_string(), "3".to_string());

        // Bind-mount a host directory for persistent data, if configured. The
        // host side is created up front so Docker doesn't auto-create it as root
        // and the user can read/write the files directly.
        let binds = match &data_mount {
            Some((host, container)) => {
                if let Err(e) = std::fs::create_dir_all(host) {
                    anyhow::bail!("creating data directory {host}: {e}");
                }
                Some(vec![format!("{host}:{container}")])
            }
            None => None,
        };

        let host_config = HostConfig {
            port_bindings: Some(bindings),
            binds,
            memory: parse_memory(manifest.resources.memory.as_deref()),
            nano_cpus: parse_cpus(manifest.resources.cpu.as_deref()),
            // `unless-stopped` so instances come back automatically after a host
            // reboot or Docker daemon restart. (`on-failure` does NOT restart
            // containers that were running at shutdown, which left apps down
            // after the nightly reboot while the DB still showed them running.)
            restart_policy: Some(bollard::models::RestartPolicy {
                name: Some(bollard::models::RestartPolicyNameEnum::UNLESS_STOPPED),
                maximum_retry_count: None,
            }),
            log_config: Some(bollard::models::HostConfigLogConfig {
                typ: Some("json-file".to_string()),
                config: Some(log_opts),
            }),
            ..Default::default()
        };

        let config = Config {
            image: Some(image.to_string()),
            env: Some(env),
            exposed_ports: Some(exposed),
            host_config: Some(host_config),
            ..Default::default()
        };

        let created = self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: name.to_string(),
                    platform: None,
                }),
                config,
            )
            .await
            .context("creating container")?;

        let start = async {
            self.docker
                .start_container(&created.id, None::<StartContainerOptions<String>>)
                .await
                .context("starting container")?;
            let expected: Vec<_> = ports
                .iter()
                .map(|p| (i64::from(p.container), p.protocol.as_str()))
                .collect();
            self.published_ports(&created.id, &expected).await
        }
        .await;
        match start {
            Ok(ports) => Ok(RunningContainer {
                container_id: created.id,
                ports,
            }),
            Err(error) => {
                self.stop_and_remove(&created.id)
                    .await
                    .context("cleaning up container after startup failure")?;
                Err(error)
            }
        }
    }

    /// Host ports assigned by Docker can change on every start. Inspect the
    /// running container before publishing a route, including after a reboot.
    pub async fn published_ports(
        &self,
        id: &str,
        expected: &[(i64, &str)],
    ) -> Result<std::collections::BTreeMap<i64, i64>> {
        let info = self.docker.inspect_container(id, None).await?;
        let bindings = info
            .network_settings
            .and_then(|n| n.ports)
            .context("container has no published ports")?;
        let mut actual = std::collections::BTreeMap::new();
        for &(port, protocol) in expected {
            let key = format!("{port}/{protocol}");
            let host = bindings
                .get(&key)
                .and_then(|p| p.as_ref())
                .and_then(|p| p.first())
                .and_then(|p| p.host_port.as_ref())
                .and_then(|p| p.parse::<u16>().ok())
                .filter(|&p| p != 0)
                .with_context(|| format!("Docker did not allocate a host port for {key}"))?;
            actual.insert(port, i64::from(host));
        }
        Ok(actual)
    }

    pub async fn image_id(&self, tag: &str) -> Result<String> {
        self.docker
            .inspect_image(tag)
            .await?
            .id
            .context("image has no immutable id")
    }

    /// Stop without removing: a fixed-port deployment can restart the previous
    /// container if its replacement fails to start, become ready, or route.
    pub async fn stop(&self, id: &str) -> Result<()> {
        self.docker
            .stop_container(id, Some(StopContainerOptions { t: 10 }))
            .await?;
        Ok(())
    }

    pub async fn wait_ready(
        &self,
        id: &str,
        manifest: &Manifest,
        ports: &std::collections::BTreeMap<i64, i64>,
        timeout: std::time::Duration,
    ) -> Result<std::collections::BTreeMap<i64, i64>> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let mut last_failure = "waiting for the first readiness check".to_string();
        let result = tokio::time::timeout(timeout, async {
            loop {
                let info = self.docker.inspect_container(id, None).await?;
                let state = info.state.context("container state missing")?;
                if state.restarting == Some(true) {
                    last_failure = "container is restarting".to_string();
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                }
                anyhow::ensure!(
                    state.running == Some(true),
                    "new container exited before becoming ready"
                );
                // Docker can allocate a different ephemeral port on restart.
                let mut actual_ports = ports.clone();
                if let Some(bindings) = info.network_settings.and_then(|n| n.ports) {
                    for spec in manifest.unique_ports() {
                        let key = format!("{}/{}", spec.container, spec.protocol);
                        if let Some(host_port) = bindings
                            .get(&key)
                            .and_then(|b| b.as_ref())
                            .and_then(|b| b.first())
                            .and_then(|b| b.host_port.as_ref())
                            .and_then(|p| p.parse::<i64>().ok())
                        {
                            actual_ports.insert(i64::from(spec.container), host_port);
                        }
                    }
                }
                let docker_healthy = state
                    .health
                    .as_ref()
                    .and_then(|h| h.status.as_ref())
                    .is_none_or(|s| s.to_string() == "healthy");
                let mut failures = Vec::new();
                if !docker_healthy {
                    failures.push(format!(
                        "Docker health: {}",
                        state
                            .health
                            .as_ref()
                            .and_then(|h| h.status.as_ref())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| "unknown".into())
                    ));
                }
                for port in manifest
                    .unique_ports()
                    .iter()
                    .filter(|p| p.protocol == "tcp")
                {
                    let host_port = actual_ports
                        .get(&i64::from(port.container))
                        .context("published port missing")?;
                    if !matches!(
                        tokio::time::timeout(
                            std::time::Duration::from_secs(1),
                            tokio::net::TcpStream::connect(format!("127.0.0.1:{host_port}"))
                        )
                        .await,
                        Ok(Ok(_))
                    ) {
                        failures.push(format!("TCP port {host_port} is not accepting connections"));
                    }
                }
                if let Some(check) = &manifest.healthcheck {
                    let primary = manifest
                        .ports
                        .first()
                        .context("healthcheck requires a port")?;
                    anyhow::ensure!(
                        primary.protocol == "tcp",
                        "HTTP healthcheck requires a primary TCP port"
                    );
                    let port = actual_ports
                        .get(&i64::from(primary.container))
                        .context("healthcheck port missing")?;
                    match client
                        .get(format!("http://127.0.0.1:{port}{}", check.path))
                        .send()
                        .await
                    {
                        Ok(response) if response.status().is_success() => {}
                        Ok(response) => failures.push(format!(
                            "HTTP {} returned {} (expected 2xx)",
                            check.path,
                            response.status()
                        )),
                        Err(error) => failures.push(format!("HTTP {}: {error}", check.path)),
                    }
                }
                if failures.is_empty() {
                    return anyhow::Ok(actual_ports);
                }
                last_failure = failures.join("; ");
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        })
        .await;
        match result {
            Ok(result) => result,
            Err(_) => anyhow::bail!(
                "new container did not become ready within {} seconds: {}",
                timeout.as_secs(),
                last_failure
            ),
        }
    }

    /// Stop and remove a container by id. Missing containers are ignored.
    pub async fn stop_and_remove(&self, container_id: &str) -> Result<()> {
        let _ = self
            .docker
            .stop_container(container_id, Some(StopContainerOptions { t: 10 }))
            .await;
        self.docker
            .remove_container(
                container_id,
                Some(RemoveContainerOptions {
                    force: true,
                    ..Default::default()
                }),
            )
            .await
            .context("removing container")?;
        Ok(())
    }

    /// Reconcile an existing container with Docker: if it exists but is stopped,
    /// start it; report whether it was already running, just started, or gone.
    /// Used on startup to bring instances back after a host reboot.
    pub async fn ensure_running(&self, container_id: &str) -> Result<ContainerStatus> {
        match self.docker.inspect_container(container_id, None).await {
            Ok(info) => {
                let running = info.state.and_then(|s| s.running).unwrap_or(false);
                if running {
                    Ok(ContainerStatus::Running)
                } else {
                    self.docker
                        .start_container(container_id, None::<StartContainerOptions<String>>)
                        .await
                        .context("starting existing container")?;
                    Ok(ContainerStatus::Started)
                }
            }
            Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(ContainerStatus::Missing),
            Err(e) => Err(e).context("inspecting container"),
        }
    }

    pub async fn stop_if_running(&self, id: &str) -> Result<()> {
        match self.docker.inspect_container(id, None).await {
            Ok(info) if info.state.as_ref().and_then(|s| s.running) == Some(true) => {
                self.stop(id).await
            }
            Ok(_)
            | Err(bollard::errors::Error::DockerResponseServerError {
                status_code: 404, ..
            }) => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    /// Restart a running container in place.
    pub async fn restart(&self, container_id: &str) -> Result<()> {
        self.docker
            .restart_container(container_id, None)
            .await
            .context("restarting container")?;
        Ok(())
    }

    /// Fetch the last `tail` lines of a container's logs.
    pub async fn logs(&self, container_id: &str, tail: &str) -> Result<String> {
        let mut stream = self.docker.logs(
            container_id,
            Some(LogsOptions::<String> {
                stdout: true,
                stderr: true,
                tail: tail.to_string(),
                ..Default::default()
            }),
        );
        let mut out = String::new();
        while let Some(item) = stream.next().await {
            let chunk = item.context("docker logs stream error")?;
            out.push_str(&chunk.to_string());
        }
        Ok(out)
    }

    /// Take a single CPU/memory stats snapshot for a running container.
    pub async fn stats_snapshot(&self, container_id: &str) -> Result<StatsSnapshot> {
        let mut stream = self.docker.stats(
            container_id,
            Some(StatsOptions {
                stream: false,
                one_shot: true,
            }),
        );
        let s = stream
            .next()
            .await
            .context("no stats returned")?
            .context("docker stats error")?;

        let mem = s.memory_stats.usage.unwrap_or(0);
        let mem_limit = s.memory_stats.limit.unwrap_or(0);

        // CPU percentage relative to the system, mirroring `docker stats`.
        let cpu_pct = compute_cpu_percent(&s);

        Ok(StatsSnapshot {
            cpu_percent: cpu_pct,
            memory_bytes: mem,
            memory_limit_bytes: mem_limit,
        })
    }
}

#[derive(Debug, serde::Serialize)]
pub struct StatsSnapshot {
    pub cpu_percent: f64,
    pub memory_bytes: u64,
    pub memory_limit_bytes: u64,
}

fn compute_cpu_percent(s: &bollard::container::Stats) -> f64 {
    let cpu_delta =
        s.cpu_stats.cpu_usage.total_usage as f64 - s.precpu_stats.cpu_usage.total_usage as f64;
    let system_delta = s.cpu_stats.system_cpu_usage.unwrap_or(0) as f64
        - s.precpu_stats.system_cpu_usage.unwrap_or(0) as f64;
    let online = s.cpu_stats.online_cpus.unwrap_or(1).max(1) as f64;
    if system_delta > 0.0 && cpu_delta > 0.0 {
        (cpu_delta / system_delta) * online * 100.0
    } else {
        0.0
    }
}

/// Parse a memory string like "256m", "1g" into bytes.
fn parse_memory(s: Option<&str>) -> Option<i64> {
    let s = s?.trim().to_lowercase();
    if s.is_empty() {
        return None;
    }
    let (num, mult) = if let Some(n) = s.strip_suffix('g') {
        (n, 1024 * 1024 * 1024)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 1024 * 1024)
    } else if let Some(n) = s.strip_suffix('k') {
        (n, 1024)
    } else {
        (s.as_str(), 1)
    };
    num.trim().parse::<i64>().ok().map(|v| v * mult)
}

/// Parse a CPU string like "0.5" (cores) into nano-cpus.
fn parse_cpus(s: Option<&str>) -> Option<i64> {
    let s = s?.trim();
    if s.is_empty() {
        return None;
    }
    s.parse::<f64>().ok().map(|c| (c * 1e9) as i64)
}

/// Pack a directory into an uncompressed tar archive (build context).
fn tar_directory(dir: &Path) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut buf);
        builder.append_dir_all(".", dir)?;
        builder.finish()?;
    }
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readiness_timeout_reports_the_http_status() {
        use axum::{http::StatusCode, routing::get, Router};
        let server = crate::test_support::serve(
            Router::new().route("/health", get(|| async { StatusCode::FOUND })),
        )
        .await;
        let port = reqwest::Url::parse(&server.url).unwrap().port().unwrap();
        let mock = crate::test_support::DockerMock {
            port,
            ..Default::default()
        };
        mock.containers.lock().unwrap().insert("probe".into(), true);
        let daemon = mock.server().await;
        let engine = DockerEngine::for_test(&daemon.url);
        let manifest = crate::manifest::Manifest::parse(
            "name: app\ndomain: app\nports:\n  - container: 8080\nhealthcheck:\n  path: /health\n",
        )
        .unwrap();
        let ports = std::collections::BTreeMap::from([(8080, i64::from(port))]);
        let error = engine
            .wait_ready(
                "probe",
                &manifest,
                &ports,
                std::time::Duration::from_millis(300),
            )
            .await
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("HTTP /health returned 302"), "{message}");
    }

    #[tokio::test]
    async fn readiness_uses_fresh_port_after_container_restart() {
        use axum::{routing::get, Router};
        let server =
            crate::test_support::serve(Router::new().route("/ping", get(|| async { "ok" }))).await;
        let port = reqwest::Url::parse(&server.url).unwrap().port().unwrap();
        let mock = crate::test_support::DockerMock {
            port,
            ..Default::default()
        };
        mock.containers.lock().unwrap().insert("probe".into(), true);
        mock.creates
            .lock()
            .unwrap()
            .push(serde_json::json!({"HostConfig":{"PortBindings":{"8080/tcp":[]}}}));
        let daemon = mock.server().await;
        let engine = DockerEngine::for_test(&daemon.url);
        let manifest = crate::manifest::Manifest::parse(
            "name: app\ndomain: app\nports:\n  - container: 8080\nhealthcheck:\n  path: /ping\n",
        )
        .unwrap();
        let stale = std::collections::BTreeMap::from([(8080, 1)]);
        let actual = engine
            .wait_ready(
                "probe",
                &manifest,
                &stale,
                std::time::Duration::from_secs(2),
            )
            .await
            .unwrap();
        assert_eq!(actual[&8080], i64::from(port));
    }

    #[test]
    fn parses_memory_units() {
        assert_eq!(parse_memory(Some("256m")), Some(256 * 1024 * 1024));
        assert_eq!(parse_memory(Some("1g")), Some(1024 * 1024 * 1024));
        assert_eq!(parse_memory(Some("512")), Some(512));
        assert_eq!(parse_memory(None), None);
        assert_eq!(parse_memory(Some("")), None);
    }

    #[test]
    fn parses_cpus() {
        assert_eq!(parse_cpus(Some("0.5")), Some(500_000_000));
        assert_eq!(parse_cpus(Some("2")), Some(2_000_000_000));
        assert_eq!(parse_cpus(None), None);
    }
}

#[cfg(test)]
mod real_docker_tests {
    use super::*;
    use std::process::Command;

    /// Builds a static local HTTP server from scratch, so the smoke test never
    /// pulls an image or depends on the operator's application containers.
    #[tokio::test]
    #[ignore = "requires local Docker daemon and gcc with static libc"]
    async fn real_docker_allocates_port_and_serves_healthcheck() {
        let dir =
            std::env::temp_dir().join(format!("swallow-docker-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let source = r#"
#include <arpa/inet.h>
#include <sys/socket.h>
#include <unistd.h>
#include <string.h>
int main(void) {
    int fd=socket(AF_INET, SOCK_STREAM, 0), yes=1;
    setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, sizeof(yes));
    struct sockaddr_in addr={.sin_family=AF_INET,.sin_port=htons(3000),.sin_addr.s_addr=htonl(INADDR_ANY)};
    if(bind(fd,(struct sockaddr*)&addr,sizeof(addr))||listen(fd,8)) return 1;
    for(;;){int client=accept(fd,0,0); if(client<0) return 2;
        char request[1024]; read(client,request,sizeof(request));
        const char *response="HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK";
        write(client,response,strlen(response)); close(client);}
}
"#;
        let source_path = dir.join("server.c");
        std::fs::write(&source_path, source).unwrap();
        let binary_path = dir.join("server");
        let compile = Command::new("gcc")
            .args(["-static", "-O2", "-s", "-o"])
            .arg(&binary_path)
            .arg(&source_path)
            .output()
            .unwrap();
        assert!(
            compile.status.success(),
            "{}",
            String::from_utf8_lossy(&compile.stderr)
        );
        std::fs::write(
            dir.join("Dockerfile"),
            "FROM scratch\nCOPY server /server\nEXPOSE 3000\nCMD [\"/server\"]\n",
        )
        .unwrap();
        let engine = DockerEngine::connect().unwrap();
        let tag = format!("samoswallow-smoke:{}", uuid::Uuid::new_v4().simple());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        engine
            .build_image(&dir, "Dockerfile", &tag, tx)
            .await
            .unwrap();
        let manifest = crate::manifest::Manifest::parse("name: smoke\ndomain: smoke\nports:\n  - container: 3000\nhealthcheck:\n  path: /health\n").unwrap();
        let mapping = PortMap {
            container: 3000,
            host: 0,
            external: false,
            protocol: "tcp".into(),
        };
        let running = engine
            .run_container(
                &tag,
                &format!("sw-smoke-{}", uuid::Uuid::new_v4().simple()),
                &manifest,
                &[mapping],
                None,
            )
            .await
            .unwrap();
        let result = engine
            .wait_ready(
                &running.container_id,
                &manifest,
                &running.ports,
                std::time::Duration::from_secs(15),
            )
            .await;
        let host_port = running.ports[&3000];
        let response = reqwest::get(format!("http://127.0.0.1:{host_port}/health")).await;
        engine.stop_and_remove(&running.container_id).await.unwrap();
        engine.docker.remove_image(&tag, None, None).await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        result.unwrap();
        assert_eq!(response.unwrap().status(), reqwest::StatusCode::OK);
    }
}
