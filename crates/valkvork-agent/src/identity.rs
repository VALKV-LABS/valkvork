//! Node identity and capacity (FR-AGE-02).

use std::net::UdpSocket;
use std::path::Path;
use uuid::Uuid;
use valkvork_common::ValkvorkError;

/// Fixed namespace for `node_id = UUIDv5(namespace, machine-id)`.
const NODE_ID_NAMESPACE: Uuid = Uuid::from_u128(0x4e15_7846_1971_478f_93f8_c997_03b2_8555);

pub fn node_id_from_machine_id(machine_id: &str) -> String {
    Uuid::new_v5(&NODE_ID_NAMESPACE, machine_id.trim().as_bytes()).to_string()
}

/// Load `<data_dir>/node_id`, or derive it from `/etc/machine-id` on first
/// boot and persist it. Stable across agent restarts; distinct per cloned VM
/// because the image build truncates machine-id (FR-AGE-01, AT-14).
pub fn load_or_create_node_id(data_dir: &Path) -> Result<String, ValkvorkError> {
    let path = data_dir.join("node_id");
    if let Ok(id) = std::fs::read_to_string(&path) {
        let id = id.trim().to_string();
        if Uuid::parse_str(&id).is_ok() {
            return Ok(id);
        }
    }
    let id = match std::fs::read_to_string("/etc/machine-id") {
        Ok(m) if !m.trim().is_empty() => node_id_from_machine_id(&m),
        _ => {
            tracing::warn!(
                "/etc/machine-id missing or empty; using a random node id (development only)"
            );
            Uuid::new_v4().to_string()
        }
    };
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(&path, &id)?;
    Ok(id)
}

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".to_string())
}

/// Where the node runs: its provider, region, zone (AWS availability zone,
/// OCI availability domain), fault domain (OCI; empty on AWS) and cloud
/// instance id. Every field is empty when unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Topology {
    /// `aws` or `none`.
    pub provider: String,
    pub region: String,
    pub zone: String,
    pub fault_domain: String,
    pub instance_id: String,
}

/// agent.toml's topology settings.
#[derive(Debug, Clone, Copy, Default)]
pub struct TopologyConfig<'a> {
    pub provider: Option<&'a str>,
    pub region: Option<&'a str>,
    pub zone: Option<&'a str>,
    pub fault_domain: Option<&'a str>,
    pub instance_id: Option<&'a str>,
}

impl<'a> TopologyConfig<'a> {
    pub fn from_agent(cfg: &'a valkvork_common::config::AgentConfig) -> Self {
        Self {
            provider: cfg.provider.as_deref(),
            region: cfg.region.as_deref(),
            zone: cfg.zone.as_deref(),
            fault_domain: cfg.fault_domain.as_deref(),
            instance_id: cfg.instance_id.as_deref(),
        }
    }
}

/// The node's topology: agent.toml's values, the rest from the provider's
/// metadata service. With `provider = "none"` only agent.toml's; unset, the
/// provider is `aws` when the EC2 metadata service answers, else `none`.
/// Anything not a plain cloud name is dropped.
pub async fn topology(cfg: TopologyConfig<'_>) -> Topology {
    topology_from(crate::secrets::IMDS, cfg).await
}

pub(crate) async fn topology_from(imds: &str, cfg: TopologyConfig<'_>) -> Topology {
    let ask = cfg.provider != Some("none");
    let get = |path: &'static str| async move {
        if ask {
            crate::secrets::imds_get(imds, path).await
        } else {
            None
        }
    };
    // Every path is asked even when agent.toml sets its value: an answer
    // is what says the node is on EC2.
    let (region, zone, instance_id) = tokio::join!(
        get("placement/region"),
        get("placement/availability-zone"),
        get("instance-id"),
    );
    let on_ec2 = region.is_some() || zone.is_some() || instance_id.is_some();
    let pick = |set: Option<&str>, found: Option<String>| {
        set.map(str::to_string)
            .or(found)
            .filter(|v| valkvork_common::models::is_cloud_name(v))
            .unwrap_or_default()
    };
    let provider = match cfg.provider {
        Some(p) => p.to_string(),
        None if on_ec2 => "aws".to_string(),
        None => "none".to_string(),
    };
    Topology {
        provider,
        region: pick(cfg.region, region),
        zone: pick(cfg.zone, zone),
        fault_domain: pick(cfg.fault_domain, None),
        instance_id: pick(cfg.instance_id, instance_id),
    }
}

/// The local address used to reach the controller. A UDP "connect" picks the
/// route without sending any packet.
pub fn local_ip_towards(endpoint: &str) -> Option<String> {
    let uri: tonic::transport::Uri = endpoint.parse().ok()?;
    let host = uri.host()?;
    let port = uri.port_u16().unwrap_or(50051);
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect((host, port)).ok()?;
    Some(sock.local_addr().ok()?.ip().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_id_is_deterministic() {
        assert_eq!(
            node_id_from_machine_id("abc\n"),
            node_id_from_machine_id("abc")
        );
        assert_ne!(
            node_id_from_machine_id("abc"),
            node_id_from_machine_id("abd")
        );
    }

    #[tokio::test]
    async fn topology_from_config_or_metadata() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = if req.starts_with("PUT /latest/api/token") {
                    "tok"
                } else if req.starts_with("GET /latest/meta-data/placement/availability-zone") {
                    "us-west-1b\n"
                } else if req.starts_with("GET /latest/meta-data/placement/region") {
                    "us-west-1"
                } else if req.starts_with("GET /latest/meta-data/instance-id") {
                    "i-0abc123"
                } else {
                    ""
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });
        let t = topology_from(&addr, TopologyConfig::default()).await;
        assert_eq!(
            t,
            Topology {
                provider: "aws".into(),
                region: "us-west-1".into(),
                zone: "us-west-1b".into(),
                fault_domain: String::new(),
                instance_id: "i-0abc123".into(),
            }
        );
        // agent.toml's values win; a bad one is dropped.
        let t = topology_from(
            &addr,
            TopologyConfig {
                zone: Some("local"),
                instance_id: Some("bad id!"),
                fault_domain: Some("fd-1"),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            (t.provider.as_str(), t.zone.as_str(), t.instance_id.as_str()),
            ("aws", "local", "")
        );
        assert_eq!(t.fault_domain, "fd-1");
        // provider = "none": the metadata service is not asked.
        let t = topology_from(
            &addr,
            TopologyConfig {
                provider: Some("none"),
                zone: Some("rack-1"),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(
            t,
            Topology {
                provider: "none".into(),
                zone: "rack-1".into(),
                ..Default::default()
            }
        );
        // Off EC2: provider none, everything else empty, quickly.
        assert_eq!(
            topology_from("127.0.0.1:9", TopologyConfig::default()).await,
            Topology {
                provider: "none".into(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn node_id_persists() {
        let d = tempfile::tempdir().unwrap();
        let a = load_or_create_node_id(d.path()).unwrap();
        assert_eq!(a, load_or_create_node_id(d.path()).unwrap());
    }
}
