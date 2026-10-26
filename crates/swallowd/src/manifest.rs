use serde::{Deserialize, Serialize};

/// Parsed representation of an app's `swallow.yaml`.
///
/// Only `name`, `domain` and at least one port are strictly required; everything
/// else has a sensible default so small apps can ship a tiny manifest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub name: String,

    #[serde(default = "default_dockerfile")]
    pub dockerfile: String,

    pub domain: String,

    #[serde(default)]
    pub ports: Vec<PortSpec>,

    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,

    #[serde(default)]
    pub resources: Resources,

    #[serde(default)]
    pub healthcheck: Option<Healthcheck>,

    #[serde(default)]
    pub scale: Scale,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortSpec {
    pub container: u16,
    /// "tcp" (default) or "udp". UDP ports can't be proxied by Caddy — give
    /// them a fixed external port in the UI/API to reach them from outside.
    #[serde(default = "default_protocol")]
    pub protocol: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Resources {
    /// CPU limit in cores, e.g. "0.5". Empty = unlimited.
    #[serde(default)]
    pub cpu: Option<String>,
    /// Memory limit, e.g. "256m". Empty = unlimited.
    #[serde(default)]
    pub memory: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Healthcheck {
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scale {
    #[serde(default = "default_instances")]
    pub default_instances: u32,
}

impl Default for Scale {
    fn default() -> Self {
        Self {
            default_instances: default_instances(),
        }
    }
}

fn default_dockerfile() -> String {
    "./Dockerfile".to_string()
}

fn default_protocol() -> String {
    "tcp".to_string()
}

fn default_instances() -> u32 {
    1
}

#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    #[error("invalid yaml: {0}")]
    Yaml(#[from] serde_yaml::Error),
    #[error("manifest must declare a non-empty `name`")]
    MissingName,
    #[error("manifest must declare a non-empty `domain`")]
    MissingDomain,
    #[error("manifest must declare at least one port")]
    NoPorts,
    #[error("port {0}: protocol must be 'tcp' or 'udp', got '{1}'")]
    BadProtocol(u16, String),
    #[error("container port must be nonzero and may only use one protocol")]
    BadPort,
    #[error("healthcheck requires an absolute HTTP path and a primary TCP port")]
    BadHealthcheck,
}

impl Manifest {
    /// Parse and validate a manifest from raw YAML.
    pub fn parse(raw: &str) -> Result<Self, ManifestError> {
        let mut m: Manifest = serde_yaml::from_str(raw)?;
        for p in &mut m.ports {
            p.protocol = p.protocol.trim().to_ascii_lowercase();
        }
        m.validate()?;
        Ok(m)
    }

    fn validate(&self) -> Result<(), ManifestError> {
        if self.name.trim().is_empty() {
            return Err(ManifestError::MissingName);
        }
        if self.domain.trim().is_empty() {
            return Err(ManifestError::MissingDomain);
        }
        if self.ports.is_empty() {
            return Err(ManifestError::NoPorts);
        }
        if let Some(check) = &self.healthcheck {
            if !check.path.starts_with('/')
                || check.path.starts_with("//")
                || check.path.chars().any(char::is_control)
                || self.ports[0].protocol != "tcp"
            {
                return Err(ManifestError::BadHealthcheck);
            }
        }
        for p in &self.ports {
            if p.container == 0
                || self
                    .ports
                    .iter()
                    .any(|other| other.container == p.container && other.protocol != p.protocol)
            {
                return Err(ManifestError::BadPort);
            }
            if p.protocol != "tcp" && p.protocol != "udp" {
                return Err(ManifestError::BadProtocol(p.container, p.protocol.clone()));
            }
        }
        Ok(())
    }

    /// All declared ports in manifest order, duplicates (same container port)
    /// removed. The first one is the app's primary port.
    pub fn unique_ports(&self) -> Vec<PortSpec> {
        let mut seen = std::collections::HashSet::new();
        self.ports
            .iter()
            .filter(|p| seen.insert(p.container))
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_manifest() {
        let yaml = r#"
name: my-app
dockerfile: ./Dockerfile
domain: my-app
ports:
  - container: 3000
env:
  NODE_ENV: production
resources:
  cpu: "0.5"
  memory: "256m"
healthcheck:
  path: /health
scale:
  default_instances: 2
"#;
        let m = Manifest::parse(yaml).unwrap();
        assert_eq!(m.name, "my-app");
        assert_eq!(
            m.unique_ports()
                .iter()
                .map(|p| p.container)
                .collect::<Vec<_>>(),
            vec![3000]
        );
        assert_eq!(m.unique_ports()[0].protocol, "tcp");
        assert_eq!(m.scale.default_instances, 2);
        assert_eq!(m.env.get("NODE_ENV").unwrap(), "production");
    }

    #[test]
    fn applies_defaults() {
        let yaml = r#"
name: tiny
domain: tiny
ports:
  - container: 8080
"#;
        let m = Manifest::parse(yaml).unwrap();
        assert_eq!(m.dockerfile, "./Dockerfile");
        assert_eq!(m.scale.default_instances, 1);
    }

    #[test]
    fn collects_ports_in_order_without_duplicates() {
        let yaml = r#"
name: multi
domain: multi
ports:
  - container: 3000
  - container: 9090
  - container: 3000
"#;
        let m = Manifest::parse(yaml).unwrap();
        assert_eq!(
            m.unique_ports()
                .iter()
                .map(|p| p.container)
                .collect::<Vec<_>>(),
            vec![3000, 9090]
        );
    }

    #[test]
    fn parses_udp_protocol() {
        let yaml = r#"
name: game
domain: game
ports:
  - container: 8080
  - container: 27015
    protocol: UDP
"#;
        let m = Manifest::parse(yaml).unwrap();
        let ports = m.unique_ports();
        assert_eq!(ports[0].protocol, "tcp");
        assert_eq!(ports[1].protocol, "udp");
    }

    #[test]
    fn rejects_bad_protocol() {
        let yaml = "name: x\ndomain: x\nports:\n  - container: 80\n    protocol: sctp\n";
        assert!(matches!(
            Manifest::parse(yaml),
            Err(ManifestError::BadProtocol(80, _))
        ));
    }

    #[test]
    fn rejects_missing_ports() {
        let yaml = "name: x\ndomain: x\n";
        assert!(matches!(Manifest::parse(yaml), Err(ManifestError::NoPorts)));
    }
}
