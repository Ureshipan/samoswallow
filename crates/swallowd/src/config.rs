use std::net::SocketAddr;
use std::path::Path;

/// A directory can still exist on the root filesystem after a USB disconnect.
/// Match the mounted filesystem to its UUID and track the mount ID as well:
/// a rapid replug can reuse the same device number with a new mount.
#[derive(Debug, Clone)]
pub struct Volume {
    pub root: std::path::PathBuf,
    pub device: std::path::PathBuf,
}

impl Volume {
    fn parse(pair: &str) -> anyhow::Result<Self> {
        let (root, uuid) = pair
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("expected mount=UUID"))?;
        anyhow::ensure!(
            Path::new(root).is_absolute() && root != "/",
            "invalid mount point"
        );
        Ok(Self {
            root: root.into(),
            device: format!("/dev/disk/by-uuid/{}", uuid::Uuid::parse_str(uuid)?).into(),
        })
    }

    pub fn contains(&self, path: Option<&str>) -> bool {
        path.is_some_and(|p| Path::new(p).starts_with(&self.root))
    }

    #[cfg(target_os = "linux")]
    pub fn mount_id(&self) -> Option<u64> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        let device = self.device.metadata().ok()?;
        if !device.file_type().is_block_device()
            || device.rdev() != self.root.metadata().ok()?.dev()
        {
            return None;
        }
        let table = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
        table.lines().rev().find_map(|line| {
            let mut fields = line.split_whitespace();
            let id = fields.next()?;
            if Path::new(fields.nth(3)?) != self.root
                || !fields.next()?.split(',').any(|v| v == "rw")
            {
                return None;
            }
            id.parse().ok()
        })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn mount_id(&self) -> Option<u64> {
        None
    }
}

/// Runtime configuration for the daemon, sourced from environment variables.
///
/// All variables are prefixed `SWALLOW_`. Sensible defaults let the daemon boot
/// for local development without any configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Address the HTTP API / web UI listens on.
    pub listen_addr: SocketAddr,
    /// SQLite connection string, e.g. `sqlite:///var/lib/samoswallow/state.db`.
    pub database_url: String,
    /// Base domain; app `domain: foo` is served at `foo.<base_domain>`.
    pub base_domain: String,
    /// Directory for working state (cloned repos, build contexts).
    pub state_dir: std::path::PathBuf,
    /// Caddy Admin API base URL.
    pub caddy_admin_url: String,
    pub volumes: Vec<Volume>,
}

impl Config {
    pub fn require_volume(&self, path: Option<&str>) -> anyhow::Result<()> {
        for volume in &self.volumes {
            if volume.contains(path) {
                anyhow::ensure!(
                    volume.mount_id().is_some(),
                    "data volume {} unavailable",
                    volume.root.display()
                );
            }
        }
        Ok(())
    }

    pub fn from_env() -> anyhow::Result<Self> {
        let listen_addr = std::env::var("SWALLOW_LISTEN")
            .unwrap_or_else(|_| "127.0.0.1:8080".to_string())
            .parse()?;

        let database_url = std::env::var("SWALLOW_DATABASE_URL")
            .unwrap_or_else(|_| "sqlite://samoswallow.db?mode=rwc".to_string());

        let base_domain = std::env::var("SWALLOW_BASE_DOMAIN")
            .unwrap_or_else(|_| "localhost".to_string())
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();

        let state_dir = std::env::var("SWALLOW_STATE_DIR")
            .unwrap_or_else(|_| "./state".to_string())
            .into();

        let caddy_admin_url = std::env::var("SWALLOW_CADDY_ADMIN")
            .unwrap_or_else(|_| "http://127.0.0.1:2019".to_string());

        Ok(Self {
            volumes: std::env::var("SWALLOW_VOLUMES")
                .unwrap_or_default()
                .split_whitespace()
                .map(Volume::parse)
                .collect::<anyhow::Result<_>>()?,
            listen_addr,
            database_url,
            base_domain,
            state_dir,
            caddy_admin_url,
        })
    }
}
