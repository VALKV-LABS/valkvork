//! Core data models shared by the controller, agent and CLI.
//!
//! Units follow spec §2.6: CPU in integer millicores, sizes in bytes,
//! durations in seconds, timestamps in Unix epoch milliseconds.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

/// Current wall-clock time in Unix epoch milliseconds.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Generates `as_str`, `Display` and `FromStr` for a fieldless enum whose
/// variants map to fixed strings (the values stored in SQLite and on the wire).
macro_rules! string_enum {
    ($name:ident { $($variant:ident => $s:expr),+ $(,)? }) => {
        impl $name {
            pub fn as_str(&self) -> &'static str {
                match self { $($name::$variant => $s),+ }
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
        impl FromStr for $name {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s {
                    $($s => Ok($name::$variant),)+
                    other => Err(format!("invalid {}: {}", stringify!($name), other)),
                }
            }
        }
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeStatus {
    Healthy,
    Unhealthy,
}
string_enum!(NodeStatus { Healthy => "HEALTHY", Unhealthy => "UNHEALTHY" });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceStatus {
    Active,
    Degraded,
    Deleting,
}
string_enum!(ServiceStatus { Active => "ACTIVE", Degraded => "DEGRADED", Deleting => "DELETING" });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RolloutStatus {
    None,
    InProgress,
    Halted,
}
string_enum!(RolloutStatus { None => "NONE", InProgress => "IN_PROGRESS", Halted => "HALTED" });

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesiredState {
    Run,
    Stop,
}
string_enum!(DesiredState { Run => "RUN", Stop => "STOP" });

/// Workload status (spec §3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorkloadStatus {
    Pending,
    Assigned,
    Running,
    Stopping,
    Lost,
    Stopped,
    Failed,
    /// A batch workload that exited 0 (terminal, never restarted).
    Completed,
}
string_enum!(WorkloadStatus {
    Pending => "PENDING",
    Assigned => "ASSIGNED",
    Running => "RUNNING",
    Stopping => "STOPPING",
    Lost => "LOST",
    Stopped => "STOPPED",
    Failed => "FAILED",
    Completed => "COMPLETED",
});

impl WorkloadStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            WorkloadStatus::Stopped | WorkloadStatus::Failed | WorkloadStatus::Completed
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    Node,
    Workload,
    Deploy,
    Scale,
    Audit,
}
string_enum!(EventKind {
    Node => "NODE",
    Workload => "WORKLOAD",
    Deploy => "DEPLOY",
    Scale => "SCALE",
    Audit => "AUDIT",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubjectType {
    Node,
    Service,
    Workload,
}
string_enum!(SubjectType { Node => "node", Service => "service", Workload => "workload" });

// ============================================================================
// Service specification (canonical, validated manifest)
// ============================================================================

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestartPolicy {
    pub attempts: u32,
    pub interval_seconds: u32,
    pub delay_seconds: u32,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            attempts: 3,
            interval_seconds: 300,
            delay_seconds: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UpdatePolicy {
    pub max_parallel: u32,
    pub min_healthy_time_seconds: u32,
    /// Rolling updates and drains move workloads out of at most this many
    /// zones at once. Unset: no limit. Omitted when unset (stable hashes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel_zones: Option<u32>,
}

impl Default for UpdatePolicy {
    fn default() -> Self {
        Self {
            max_parallel: 1,
            min_healthy_time_seconds: 10,
            max_parallel_zones: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutoscaleSpec {
    pub min_replicas: u32,
    pub max_replicas: u32,
    pub target_cpu_percent: f64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortSpec {
    pub name: String,
    pub container_port: u16,
    pub host_port: u16,
    /// Host address to publish on: an IP, or `"advertise"` for the node's
    /// advertised address. Unset: every address (0.0.0.0). Omitted when unset,
    /// so specs stored before it existed keep their hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_ip: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeSpec {
    #[serde(rename = "type")]
    pub kind: String,
    pub source: String,
    pub target: String,
    pub read_only: bool,
    /// Manifest `single_writer = false`: several workloads may use the
    /// directory at once. Stored inverted and omitted when false, so specs
    /// stored before the setting existed keep their canonical JSON and hash.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared: bool,
    /// Block volumes: the size and EBS class it is created with. Omitted
    /// for other volumes (stable hashes). A block volume's name is `source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// Block volumes, gp3: provisioned IOPS and throughput (MiB/s) at
    /// creation. Omitted when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iops: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub throughput_mibps: Option<u32>,
}

impl VolumeSpec {
    /// A cloud block volume (docs/block-volumes.md), named by `source`.
    pub fn is_block(&self) -> bool {
        self.kind == "block"
    }

    /// A directory the node declares (`[host_volumes.<name>]`): the
    /// scheduler places the workload only where it exists.
    pub fn is_host(&self) -> bool {
        self.kind == "host"
    }

    /// Only one live workload may use the directory at a time: writable
    /// host volumes are single-writer unless declared `single_writer = false`.
    /// An ephemeral volume belongs to one workload, so never.
    pub fn single_writer(&self) -> bool {
        (self.is_host() && !self.read_only && !self.shared) || self.is_block()
    }
}

/// A health check (`[check]`): the agent probes the workload through one of
/// its published ports, or runs a command inside its container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckSpec {
    /// `tcp` (connects), `http` (GET, healthy on 2xx and 3xx) or `exec`
    /// (runs `command` in the container, healthy on exit 0).
    #[serde(rename = "type")]
    pub kind: String,
    /// A `[[ports]]` name; empty for `exec`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub port: String,
    /// HTTP path; only for `http`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The command; only for `exec`. Not run through a shell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    pub interval_seconds: u32,
    pub timeout_seconds: u32,
    /// Consecutive failures that make the workload unhealthy and restart it.
    pub failures: u32,
    /// After a start, failures before the first success are not counted
    /// for this long.
    pub grace_seconds: u32,
}

/// What a service's replicas are spread across (`[constraints] spread_by`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpreadBy {
    /// Availability zones (AWS) or availability domains (OCI).
    #[default]
    Zone,
    /// OCI fault domains, within their availability domain; zones where
    /// nodes report no fault domain.
    FaultDomain,
    /// Nodes only.
    Node,
}

impl SpreadBy {
    pub const NAMES: &'static [&'static str] = &["zone", "fault_domain", "node"];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Zone => "zone",
            Self::FaultDomain => "fault_domain",
            Self::Node => "node",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "zone" => Some(Self::Zone),
            "fault_domain" => Some(Self::FaultDomain),
            "node" => Some(Self::Node),
            _ => None,
        }
    }

    /// How a domain is named in messages.
    pub fn noun(&self) -> &'static str {
        match self {
            Self::Zone => "zone",
            Self::FaultDomain => "fault domain",
            Self::Node => "node",
        }
    }
}

/// Canonical form of a validated manifest. Field order and `BTreeMap` make the
/// JSON serialisation deterministic, which `spec_hash` relies on (FR-MAN-02).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceSpec {
    pub id: String,
    /// `service` (long-running, the default) or `batch` (runs to
    /// completion). Omitted for services (stable hashes).
    #[serde(
        rename = "type",
        default,
        skip_serializing_if = "ServiceType::is_service"
    )]
    pub service_type: ServiceType,
    pub image: String,
    /// Replaces the image's entrypoint. Omitted when unset (stable hashes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<Vec<String>>,
    /// Replaces the image's default command (Docker CMD), keeping its
    /// entrypoint. Omitted when unset (stable hashes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Vec<String>>,
    pub replicas: u32,
    pub kill_timeout_seconds: u32,
    pub cpu_millicores: u32,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
    pub required_class: Option<String>,
    /// What replicas are spread across (`[constraints] spread_by`). None:
    /// zones, where nodes report them. Omitted when unset (stable hashes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spread_by: Option<SpreadBy>,
    /// The most replicas in one spread domain (a zone, fault domain or node,
    /// per `spread_by`); more stay PENDING. Omitted when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_per_zone: Option<u32>,
    /// Zones replicas may run in; empty: any. Omitted when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_zones: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Environment variables whose values the agent resolves at container
    /// start: name -> reference (`ssm:<parameter>` or `file:<path>`). Only
    /// the references are stored. Omitted when empty (stable hashes).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secrets: BTreeMap<String, String>,
    /// Secrets the agent writes to files at `/run/secrets/<NAME>` on an
    /// in-memory filesystem instead of the environment. Omitted when empty
    /// (stable hashes).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_files: BTreeMap<String, SecretFileSpec>,
    pub ports: Vec<PortSpec>,
    pub volumes: Vec<VolumeSpec>,
    pub autoscale: Option<AutoscaleSpec>,
    pub update: UpdatePolicy,
    pub restart: RestartPolicy,
    /// Omitted when unset (stable hashes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<CheckSpec>,
    /// Container hardening (`[security]`). None when every setting is off,
    /// Docker's defaults (stable hashes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub security: Option<SecuritySpec>,
    /// Log driver (`[logging]`). None: the node's default (stable hashes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logging: Option<LoggingSpec>,
    /// Kernel parameters of the container's own network namespace
    /// (`[sysctls]`, Docker's `--sysctl`): `net.*` only. Omitted when empty
    /// (stable hashes).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sysctls: BTreeMap<String, String>,
}

/// A `[secrets]` entry delivered as a file (`file = true`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretFileSpec {
    /// `ssm:<parameter>` or `file:<path>`, as for environment secrets.
    pub reference: String,
    /// Numeric `uid` or `uid:gid` owning the file. Unset: root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Octal permission bits. Unset: `0400` with an owner, else `0444`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

impl SecretFileSpec {
    /// (uid, gid, mode) the agent writes the file with.
    pub fn file_owner_mode(&self) -> Result<(u32, u32, u32), String> {
        let (uid, gid) = match self.owner.as_deref() {
            None => (0, 0),
            Some(o) => {
                let num = |s: &str| {
                    s.parse::<u32>()
                        .map_err(|_| format!("owner {o:?} must be a numeric uid or uid:gid"))
                };
                match o.split_once(':') {
                    None => (num(o)?, 0),
                    Some((u, g)) => (num(u)?, num(g)?),
                }
            }
        };
        let mode = match self.mode.as_deref() {
            None if self.owner.is_some() => 0o400,
            None => 0o444,
            Some(m) => match u32::from_str_radix(m, 8) {
                Ok(bits) if bits <= 0o777 && !m.is_empty() => bits,
                _ => {
                    return Err(format!(
                        "mode {m:?} must be octal permission bits, e.g. \"0440\""
                    ))
                }
            },
        };
        Ok((uid, gid, mode))
    }
}

/// Container hardening (`[security]`). Every setting defaults to off, as
/// Docker's defaults.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SecuritySpec {
    /// A read-only root filesystem; volumes, `/alloc` and `tmpfs` stay writable.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only_root: bool,
    /// setuid binaries and file capabilities can't raise privileges.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_new_privileges: bool,
    /// Capability names without `CAP_`, upper case; `ALL` for every one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_drop: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cap_add: Vec<String>,
    /// Writable in-memory mounts: `"/tmp"` or `"/tmp:size=64m,mode=1777"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tmpfs: Vec<String>,
    /// The container may reach the instance metadata service, and so use
    /// the node's cloud role. Agents that block it (agent.toml
    /// `[instance_metadata] block`) let only these containers through.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub instance_metadata: bool,
    /// The most processes and threads the container may have (Docker's
    /// `PidsLimit`). Unset: agent.toml `default_pids_limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids_limit: Option<u32>,
}

impl SecuritySpec {
    pub fn is_default(&self) -> bool {
        *self == SecuritySpec::default()
    }

    /// Whether the agent must apply hardening settings (the `security`
    /// feature). `instance_metadata` alone needs nothing: an agent that does
    /// not know it does not block the metadata service either.
    pub fn needs_hardening(&self) -> bool {
        SecuritySpec {
            instance_metadata: false,
            pids_limit: None,
            ..self.clone()
        } != SecuritySpec::default()
    }
}

/// A container's log driver and its options (`[logging]`). Option values
/// may contain `${node.NAME}`, `${service.id}` and `${workload.id}`, which
/// the agent substitutes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoggingSpec {
    pub driver: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
}

/// Manifest features an agent must support to run a workload that uses them.
/// Agents list theirs in `Register`; the scheduler places a workload only on a
/// node whose agent has every feature its spec uses. Protobuf ignores fields
/// a receiver does not know, so without this an older agent would start the
/// container without its secrets, check or bind address.
pub const AGENT_FEATURES: &[&str] = &[
    "batch",
    "command",
    "ephemeral_volumes",
    "exec_checks",
    "health_checks",
    "host_ip",
    "logging",
    "node_topology",
    "node_values",
    "pids_limit",
    "secret_files",
    "secret_values",
    "secrets",
    "security",
    "sysctls",
    // Not a manifest feature: the agent accepts Endpoints messages.
    "service_discovery",
];

/// A zone or instance id as clouds name them: `us-west-1a`, `i-0123abcd`.
pub fn is_cloud_name(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// What `${node.NAME}` in an [env] value can name, substituted by the agent
/// with its own node's value at container start.
pub const NODE_VALUES: &[&str] = &[
    "advertise_ip",
    "class",
    "fault_domain",
    "hostname",
    "id",
    "provider",
    "region",
    "zone",
];

/// The `NODE_VALUES` that only agents with the `node_topology` feature know.
pub const NODE_TOPOLOGY_VALUES: &[&str] = &["fault_domain", "provider", "region", "zone"];

/// Whether `value` names one of `NODE_TOPOLOGY_VALUES`.
fn uses_node_topology(value: &str) -> bool {
    NODE_TOPOLOGY_VALUES
        .iter()
        .any(|n| value.contains(&format!("${{node.{n}}}")))
}

/// Replace `${service.id}` and `${workload.id}` in a `[logging]` option
/// value. An unclosed reference or another name is an error.
pub fn interpolate_workload(
    value: &str,
    service_id: &str,
    workload_id: &str,
) -> Result<String, String> {
    let v = interpolate(value, "${service.", "service value", |n| {
        (n == "id").then_some(service_id)
    })?;
    interpolate(&v, "${workload.", "workload value", |n| {
        (n == "id").then_some(workload_id)
    })
}

/// What a service's workloads do when their process exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceType {
    /// Long-running: every exit is a failure, restarted under the policy.
    #[default]
    Service,
    /// Runs to completion: exit 0 is COMPLETED and is never restarted.
    Batch,
}

impl ServiceType {
    pub fn is_service(&self) -> bool {
        *self == ServiceType::Service
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            ServiceType::Service => "service",
            ServiceType::Batch => "batch",
        }
    }
}

/// The names in an [env] value's `${secret:NAME}` references, in order.
pub fn secret_refs(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = value;
    while let Some(i) = rest.find("${secret:") {
        let after = &rest[i + "${secret:".len()..];
        match after.find('}') {
            Some(j) => {
                out.push(&after[..j]);
                rest = &after[j + 1..];
            }
            None => break,
        }
    }
    out
}

/// Replace each `${secret:NAME}` in `value` with `lookup(NAME)`. An unclosed
/// reference or an unknown name is an error naming it.
pub fn interpolate_secrets<'a>(
    value: &str,
    lookup: impl Fn(&str) -> Option<&'a str>,
) -> Result<String, String> {
    interpolate(value, "${secret:", "secret", lookup)
}

/// Replace each `${node.NAME}` in `value` with `lookup(NAME)` (see
/// `NODE_VALUES`). An unclosed reference or an unknown name is an error.
pub fn interpolate_node<'a>(
    value: &str,
    lookup: impl Fn(&str) -> Option<&'a str>,
) -> Result<String, String> {
    interpolate(value, "${node.", "node value", lookup)
}

fn interpolate<'a>(
    value: &str,
    open: &str,
    what: &str,
    lookup: impl Fn(&str) -> Option<&'a str>,
) -> Result<String, String> {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(i) = rest.find(open) {
        out.push_str(&rest[..i]);
        let after = &rest[i + open.len()..];
        let j = after.find('}').ok_or_else(|| format!("unclosed {open}"))?;
        let name = &after[..j];
        out.push_str(lookup(name).ok_or_else(|| format!("no {what} {name:?}"))?);
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

impl ServiceSpec {
    /// The `AGENT_FEATURES` this spec uses.
    pub fn required_features(&self) -> Vec<&'static str> {
        let mut f = Vec::new();
        if self.command.is_some() || self.entrypoint.is_some() {
            f.push("command");
        }
        if let Some(c) = &self.check {
            f.push("health_checks");
            if c.kind == "exec" {
                f.push("exec_checks");
            }
        }
        if self.ports.iter().any(|p| p.host_ip.is_some()) {
            f.push("host_ip");
        }
        if !self.secrets.is_empty() {
            f.push("secrets");
        }
        if !self.secret_files.is_empty() {
            f.push("secret_files");
        }
        if self.volumes.iter().any(|v| v.is_block()) {
            f.push("block_volumes");
        }
        if self.env.values().any(|v| v.contains("${secret:")) {
            f.push("secret_values");
        }
        if self.env.values().any(|v| v.contains("${node.")) {
            f.push("node_values");
        }
        if self.env.values().any(|v| uses_node_topology(v))
            || self
                .logging
                .as_ref()
                .is_some_and(|l| l.options.values().any(|v| uses_node_topology(v)))
        {
            f.push("node_topology");
        }
        if self.service_type == ServiceType::Batch {
            f.push("batch");
        }
        if self.volumes.iter().any(|v| v.kind == "ephemeral") {
            f.push("ephemeral_volumes");
        }
        if self.security.as_ref().is_some_and(|s| s.needs_hardening()) {
            f.push("security");
        }
        if self
            .security
            .as_ref()
            .is_some_and(|s| s.pids_limit.is_some())
        {
            f.push("pids_limit");
        }
        if self.logging.is_some() {
            f.push("logging");
        }
        if !self.sysctls.is_empty() {
            f.push("sysctls");
        }
        f
    }

    pub fn is_batch(&self) -> bool {
        self.service_type == ServiceType::Batch
    }
}

/// Classification of the difference between a stored spec and a new one
/// (FR-MAN-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Created,
    Unchanged,
    ScaleOnly,
    PolicyOnly,
    Replacing,
    /// A batch service whose run has finished, applied again unchanged: a
    /// new version, so it runs once more.
    Rerun,
}
string_enum!(ChangeKind {
    Created => "created",
    Unchanged => "unchanged",
    ScaleOnly => "scale-only",
    PolicyOnly => "policy-only",
    Replacing => "replacing",
    Rerun => "rerun",
});

impl ServiceSpec {
    pub fn canonical_json(&self) -> String {
        serde_json::to_string(self).expect("ServiceSpec serialises")
    }

    /// SHA-256 of the canonical JSON form, hex encoded.
    pub fn spec_hash(&self) -> String {
        hex::encode(Sha256::digest(self.canonical_json().as_bytes()))
    }

    /// True when every replacement-requiring field (spec §3.3) is equal.
    pub fn same_replacement_fields(&self, other: &ServiceSpec) -> bool {
        self.image == other.image
            && self.service_type == other.service_type
            && self.entrypoint == other.entrypoint
            && self.command == other.command
            && self.cpu_millicores == other.cpu_millicores
            && self.memory_bytes == other.memory_bytes
            && self.disk_bytes == other.disk_bytes
            && self.required_class == other.required_class
            && self.spread_by == other.spread_by
            && self.max_per_zone == other.max_per_zone
            && self.required_zones == other.required_zones
            && self.env == other.env
            && self.secrets == other.secrets
            && self.secret_files == other.secret_files
            && self.ports == other.ports
            && self.volumes == other.volumes
            && self.restart == other.restart
            && self.kill_timeout_seconds == other.kill_timeout_seconds
            && self.check == other.check
            && self.security == other.security
            && self.logging == other.logging
    }

    /// Classify `new` against `self` (the stored spec), ignoring live target
    /// replicas; the caller handles manual-scale drift.
    pub fn classify_change(&self, new: &ServiceSpec) -> ChangeKind {
        if !self.same_replacement_fields(new) {
            ChangeKind::Replacing
        } else if self.autoscale != new.autoscale || self.update != new.update {
            ChangeKind::PolicyOnly
        } else if self.replicas != new.replicas {
            ChangeKind::ScaleOnly
        } else {
            ChangeKind::Unchanged
        }
    }

    /// Updates and drains stop the old workload before starting its
    /// replacement when any volume is single-writer.
    pub fn stop_first(&self) -> bool {
        self.volumes.iter().any(VolumeSpec::single_writer)
    }

    /// Human-readable field-level diff, used by `plan` output.
    pub fn diff_lines(&self, new: &ServiceSpec) -> Vec<String> {
        let mut out = Vec::new();
        macro_rules! cmp {
            ($label:expr, $a:expr, $b:expr) => {
                if $a != $b {
                    out.push(format!("{}: {:?} → {:?}", $label, $a, $b));
                }
            };
        }
        cmp!("image", self.image, new.image);
        cmp!("replicas", self.replicas, new.replicas);
        cmp!(
            "kill_timeout_seconds",
            self.kill_timeout_seconds,
            new.kill_timeout_seconds
        );
        cmp!("cpu_millicores", self.cpu_millicores, new.cpu_millicores);
        cmp!("memory_bytes", self.memory_bytes, new.memory_bytes);
        cmp!("disk_bytes", self.disk_bytes, new.disk_bytes);
        cmp!("required_class", self.required_class, new.required_class);
        cmp!("spread_by", self.spread_by, new.spread_by);
        cmp!("max_per_zone", self.max_per_zone, new.max_per_zone);
        cmp!("required_zones", self.required_zones, new.required_zones);
        cmp!("env", self.env, new.env);
        cmp!("ports", self.ports, new.ports);
        cmp!("volumes", self.volumes, new.volumes);
        cmp!("autoscale", self.autoscale, new.autoscale);
        cmp!("update", self.update, new.update);
        cmp!("restart", self.restart, new.restart);
        cmp!("check", self.check, new.check);
        cmp!("security", self.security, new.security);
        cmp!("logging", self.logging, new.logging);
        cmp!("sysctls", self.sysctls, new.sysctls);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> ServiceSpec {
        ServiceSpec {
            id: "web".into(),
            service_type: ServiceType::Service,
            image: "nginx:1.27".into(),
            entrypoint: None,
            command: None,
            replicas: 1,
            kill_timeout_seconds: 10,
            cpu_millicores: 500,
            memory_bytes: 512 << 20,
            disk_bytes: 1 << 30,
            required_class: None,
            spread_by: None,
            max_per_zone: None,
            required_zones: vec![],
            env: BTreeMap::new(),
            secrets: BTreeMap::new(),
            secret_files: BTreeMap::new(),
            ports: vec![],
            volumes: vec![],
            autoscale: None,
            update: UpdatePolicy::default(),
            restart: RestartPolicy::default(),
            check: None,
            security: None,
            logging: None,
            sysctls: BTreeMap::new(),
        }
    }

    /// Specs stored before `single_writer` existed keep their hash, so
    /// re-applying an unchanged manifest after an upgrade is `unchanged`.
    #[test]
    fn volume_sharing_flag_keeps_old_hashes() {
        let mut a = spec();
        a.volumes.push(VolumeSpec {
            kind: "host".into(),
            source: "pgdata".into(),
            target: "/d".into(),
            read_only: false,
            shared: false,
            size_bytes: None,
            class: None,
            iops: None,
            throughput_mibps: None,
        });
        let json = a.canonical_json();
        assert!(!json.contains("shared"));
        let old: ServiceSpec = serde_json::from_str(&json).unwrap();
        assert_eq!(old.spec_hash(), a.spec_hash());
        assert!(old.stop_first());
        a.volumes[0].shared = true;
        assert!(a.canonical_json().contains("\"shared\":true"));
        assert!(!a.stop_first());
    }

    #[test]
    fn hash_is_stable_and_sensitive() {
        let a = spec();
        let mut b = spec();
        assert_eq!(a.spec_hash(), b.spec_hash());
        b.replicas = 2;
        assert_ne!(a.spec_hash(), b.spec_hash());
    }

    #[test]
    fn classify() {
        let a = spec();
        let mut b = spec();
        assert_eq!(a.classify_change(&b), ChangeKind::Unchanged);
        b.replicas = 3;
        assert_eq!(a.classify_change(&b), ChangeKind::ScaleOnly);
        b.update.max_parallel = 2;
        assert_eq!(a.classify_change(&b), ChangeKind::PolicyOnly);
        b.image = "nginx:1.28".into();
        assert_eq!(a.classify_change(&b), ChangeKind::Replacing);
    }

    #[test]
    fn status_round_trip() {
        for s in [
            "PENDING", "ASSIGNED", "RUNNING", "STOPPING", "LOST", "STOPPED", "FAILED",
        ] {
            assert_eq!(s.parse::<WorkloadStatus>().unwrap().as_str(), s);
        }
    }

    #[test]
    fn secret_references_in_values() {
        let v = "postgresql://valkv:${secret:PW}@db:5432/x?k=${secret:K}";
        assert_eq!(secret_refs(v), vec!["PW", "K"]);
        assert_eq!(secret_refs("no refs, ${other}"), Vec::<&str>::new());
        let look = |n: &str| match n {
            "PW" => Some("p4ss"),
            "K" => Some("key"),
            _ => None,
        };
        assert_eq!(
            interpolate_secrets(v, look).unwrap(),
            "postgresql://valkv:p4ss@db:5432/x?k=key"
        );
        assert_eq!(interpolate_secrets("plain", look).unwrap(), "plain");
        assert!(interpolate_secrets("${secret:NOPE}", look)
            .unwrap_err()
            .contains("NOPE"));
        assert!(interpolate_secrets("${secret:PW", look).is_err());
    }

    /// A service spec's hash is unchanged by the new type field; a batch
    /// spec's is not.
    #[test]
    fn service_type_keeps_old_hashes() {
        let a = spec();
        assert!(!a.canonical_json().contains("\"type\""));
        let mut b = spec();
        b.service_type = ServiceType::Batch;
        assert!(b.canonical_json().contains("\"type\":\"batch\""));
        assert!(!a.same_replacement_fields(&b));
        assert_eq!(b.required_features(), vec!["batch"]);
    }

    #[test]
    fn node_values_in_env() {
        let look = |n: &str| match n {
            "advertise_ip" => Some("10.0.0.5"),
            "id" => Some("n-1"),
            _ => None,
        };
        assert_eq!(
            interpolate_node("http://${node.advertise_ip}:4000/x?n=${node.id}", look).unwrap(),
            "http://10.0.0.5:4000/x?n=n-1"
        );
        assert!(interpolate_node("${node.nope}", look)
            .unwrap_err()
            .contains("nope"));
        assert!(interpolate_node("${node.id", look).is_err());
        // Secrets and node values don't see each other's syntax.
        assert_eq!(
            interpolate_node("${secret:X}", look).unwrap(),
            "${secret:X}"
        );
        let mut s = spec();
        s.env.insert("A".into(), "${node.id}".into());
        assert_eq!(s.required_features(), vec!["node_values"]);
        // Topology values need agents that report them.
        s.env.insert("B".into(), "${node.zone}".into());
        assert_eq!(s.required_features(), vec!["node_values", "node_topology"]);
        let mut l = spec();
        l.logging = Some(LoggingSpec {
            driver: "awslogs".into(),
            options: [("awslogs-region".to_string(), "${node.region}".to_string())].into(),
        });
        assert_eq!(l.required_features(), vec!["node_topology", "logging"]);
    }

    /// Old specs keep their hash; hardening and logging require the
    /// agent features and replace the workloads.
    #[test]
    fn security_and_logging() {
        let a = spec();
        let json = a.canonical_json();
        assert!(!json.contains("security") && !json.contains("logging"));
        let mut b = spec();
        b.security = Some(SecuritySpec {
            read_only_root: true,
            cap_drop: vec!["ALL".into()],
            ..Default::default()
        });
        b.logging = Some(LoggingSpec {
            driver: "awslogs".into(),
            options: BTreeMap::from([("mode".into(), "non-blocking".into())]),
        });
        assert!(b
            .canonical_json()
            .contains("\"security\":{\"read_only_root\":true,\"cap_drop\":[\"ALL\"]}"));
        assert_eq!(a.classify_change(&b), ChangeKind::Replacing);
        assert_eq!(b.required_features(), vec!["security", "logging"]);
        let back: ServiceSpec = serde_json::from_str(&b.canonical_json()).unwrap();
        assert_eq!(back, b);
    }

    #[test]
    fn workload_values_in_log_options() {
        assert_eq!(
            interpolate_workload("${service.id}-${workload.id}", "web", "w1").unwrap(),
            "web-w1"
        );
        assert!(interpolate_workload("${service.name}", "web", "w1").is_err());
        assert_eq!(
            interpolate_workload("${node.id}", "web", "w1").unwrap(),
            "${node.id}"
        );
    }
}
