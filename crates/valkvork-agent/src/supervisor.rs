//! Local workload supervisor.
//!
//! Owns the agent's view of its containers and carries out commands:
//! idempotent start/stop (FR-AGE-04), the local restart policy (FR-AGE-06),
//! adoption after an agent restart (FR-AGE-07), ephemeral disk enforcement
//! (FR-AGE-08) and per-container telemetry (FR-AGE-03).
//!
//! It never acts on its own when the controller is unreachable except for
//! restart-on-failure, which the policy delegates to it (FR-AGE-05).

use crate::health::{CheckKind, Probe};
use crate::metadata::LABEL_INSTANCE_METADATA;
use crate::runtime::{
    BindMount, ContainerRuntime, ContainerSpec, PublishedPort, RunState, RuntimeEvent,
    LABEL_WORKLOAD,
};
use crate::secrets::SecretResolver;
use crate::telemetry::{dir_size, read_container, CpuRate};
use futures::StreamExt;
use pb::WorkloadState;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use valkvork_common::config::HostVolume;
use valkvork_common::errors::RuntimeError;
use valkvork_proto::v1 as pb;

const LABEL_SERVICE: &str = "valkvork.service_id";
const LABEL_VERSION: &str = "valkvork.service_version";
const LABEL_RESTART: &str = "valkvork.restart";
const LABEL_KILL_TIMEOUT: &str = "valkvork.kill_timeout";
const LABEL_DISK: &str = "valkvork.disk_bytes";
/// The health check, so an adopted container keeps it (see `health::Probe`).
const LABEL_CHECK: &str = "valkvork.check";
/// "1" on a batch workload's container, so adoption knows exit 0 is success.
const LABEL_BATCH: &str = "valkvork.batch";
/// The block volumes a container uses, comma-separated: reported as in use
/// until the container is gone, also after an agent restart.
const LABEL_BLOCK_VOLUMES: &str = "valkvork.block_volumes";

/// How long a FAILED workload's container is kept for its logs, at most.
/// A service's next FAILED container replaces it sooner.
const KEEP_FAILED_FOR: Duration = Duration::from_secs(24 * 3600);

/// Paths a workload may never mount (FR-SEC-06).
const FORBIDDEN_MOUNTS: &[&str] = &[
    "/var/run/docker.sock",
    "/run/docker.sock",
    "/var/lib/docker",
    "/run/containerd",
    "/var/lib/containerd",
];

#[derive(Debug, Clone, Copy)]
struct Policy {
    attempts: u32,
    interval: Duration,
    delay: Duration,
}

#[derive(Debug)]
struct Local {
    service_id: String,
    service_version: u64,
    container_id: Option<String>,
    state: WorkloadState,
    reason: String,
    exit_code: i32,
    restart_count: u32,
    recent_restarts: VecDeque<Instant>,
    policy: Policy,
    kill_timeout: u32,
    disk_limit: u64,
    /// Stop requested: exits are expected and never restarted.
    stopping: bool,
    oom: bool,
    cpu: CpuRate,
    cpu_millicores: u32,
    memory_bytes: u64,
    alloc_bytes: u64,
    rw_bytes: u64,
    /// Health check, if the service has one.
    check: Option<Probe>,
    health: pb::HealthState,
    check_failures: u32,
    /// Passed at least once since the container last started.
    ever_healthy: bool,
    run_since: Instant,
    next_check: Instant,
    probing: bool,
    /// Bumped at every (re)start, so a probe from before it is ignored.
    check_gen: u64,
    /// The agent stopped the container for failing its check; its exit is
    /// restarted with reason UNHEALTHY.
    unhealthy_stop: bool,
    /// A batch workload: exit 0 is COMPLETED, not a crash.
    batch: bool,
    /// Block volumes the container uses (docs/block-volumes.md).
    block_volumes: Vec<String>,
}

impl Local {
    fn new(
        service_id: String,
        service_version: u64,
        policy: Policy,
        kill_timeout: u32,
        disk_limit: u64,
    ) -> Self {
        Self {
            service_id,
            service_version,
            container_id: None,
            state: WorkloadState::Starting,
            reason: String::new(),
            exit_code: 0,
            restart_count: 0,
            recent_restarts: VecDeque::new(),
            policy,
            kill_timeout,
            disk_limit,
            stopping: false,
            oom: false,
            cpu: CpuRate::default(),
            cpu_millicores: 0,
            memory_bytes: 0,
            alloc_bytes: 0,
            rw_bytes: 0,
            check: None,
            health: pb::HealthState::Unspecified,
            check_failures: 0,
            ever_healthy: false,
            run_since: Instant::now(),
            next_check: Instant::now(),
            probing: false,
            check_gen: 0,
            unhealthy_stop: false,
            batch: false,
            block_volumes: Vec::new(),
        }
    }

    /// The container (re)started: its check starts over.
    fn reset_check(&mut self) {
        let now = Instant::now();
        self.check_gen += 1;
        self.check_failures = 0;
        self.ever_healthy = false;
        self.probing = false;
        self.unhealthy_stop = false;
        self.run_since = now;
        match &self.check {
            Some(p) => {
                self.health = pb::HealthState::Starting;
                self.next_check = now + p.interval;
            }
            None => self.health = pb::HealthState::Unspecified,
        }
    }
}

pub struct SupervisorConfig {
    pub data_dir: PathBuf,
    pub registry_auth_file: PathBuf,
    pub docker_socket: PathBuf,
    /// Additional never-mountable paths, e.g. the runtime's data root.
    pub protected_paths: Vec<PathBuf>,
    pub host_volumes: BTreeMap<String, HostVolume>,
    /// The address reported to the controller; ports with
    /// `host_ip = "advertise"` are published on it.
    pub advertise_ip: String,
    /// The bind address of ports whose manifest sets no `host_ip`:
    /// "advertise", an IP, or empty for every address.
    pub default_host_ip: String,
    /// Blocks containers from the instance metadata service; None when
    /// agent.toml `[instance_metadata] block` is off.
    pub metadata: Option<Arc<crate::metadata::MetadataGuard>>,
    /// `PidsLimit` for containers whose manifest sets none; 0: no limit.
    pub default_pids_limit: u32,
    /// Where file secrets are written; None: workloads with them fail.
    pub secret_files: Option<Arc<crate::secret_files::SecretFiles>>,
    /// Cloud block devices; None: only local-driver block volumes mount.
    pub block: Option<Arc<crate::block::BlockDevices>>,
    /// This node's id, class and hostname, for `${node.NAME}` in [env].
    pub node_id: String,
    pub node_class: String,
    pub hostname: String,
    /// Where the node runs, for `${node.zone}` and the other topology values.
    pub topology: crate::identity::Topology,
    /// Resolves [secrets] references at container start.
    pub secrets: Arc<SecretResolver>,
    /// The controller's service endpoints, for the discovery DNS.
    pub endpoints: Arc<crate::discovery::Endpoints>,
    /// Containers' nameservers: the discovery DNS when it is on, else empty
    /// (Docker's default).
    pub dns: Vec<String>,
}

pub struct Supervisor {
    rt: Arc<dyn ContainerRuntime>,
    cfg: SupervisorConfig,
    workloads: Mutex<HashMap<String, Local>>,
}

impl Supervisor {
    pub fn new(rt: Arc<dyn ContainerRuntime>, cfg: SupervisorConfig) -> Arc<Self> {
        Arc::new(Self {
            rt,
            cfg,
            workloads: Mutex::new(HashMap::new()),
        })
    }

    /// Replace the service endpoints with the controller's.
    pub fn update_endpoints(&self, e: pb::Endpoints) {
        self.cfg.endpoints.update(e);
    }

    fn alloc_dir(&self, wid: &str) -> PathBuf {
        self.cfg.data_dir.join("alloc").join(wid)
    }

    /// A workload's ephemeral volumes, `<data_dir>/volumes/<wid>/<name>`:
    /// next to its alloc directory, counted against the same disk limit and
    /// removed with it.
    fn volumes_dir(&self, wid: &str) -> PathBuf {
        self.cfg.data_dir.join("volumes").join(wid)
    }

    /// Marker that survives agent restarts so a FAILED container is not
    /// restarted on adoption.
    fn failed_marker(&self, wid: &str) -> PathBuf {
        self.cfg.data_dir.join("failed").join(wid)
    }

    /// Marker for a FAILED workload's container kept after its stop, so
    /// `docker logs vk-<wid>` still shows why it failed. Holds the service id.
    /// Adoption ignores kept containers.
    fn kept_marker(&self, wid: &str) -> PathBuf {
        self.cfg.data_dir.join("kept").join(wid)
    }

    fn is_kept(&self, wid: &str) -> bool {
        self.kept_marker(wid).exists()
    }

    /// Kept containers: (workload id, service id, marker age).
    fn kept(&self) -> Vec<(String, String, Duration)> {
        let Ok(dir) = std::fs::read_dir(self.cfg.data_dir.join("kept")) else {
            return Vec::new();
        };
        dir.filter_map(|e| {
            let e = e.ok()?;
            let wid = e.file_name().into_string().ok()?;
            let svc = std::fs::read_to_string(e.path()).unwrap_or_default();
            let age = e
                .metadata()
                .ok()?
                .modified()
                .ok()?
                .elapsed()
                .unwrap_or_default();
            Some((wid, svc, age))
        })
        .collect()
    }

    /// Remove a kept container and its marker.
    async fn drop_kept(&self, wid: &str) {
        match self.rt.remove(&format!("vk-{wid}")).await {
            Ok(()) => {
                let _ = std::fs::remove_file(self.kept_marker(wid));
                tracing::info!(workload = wid, "removed the kept FAILED container");
            }
            Err(e) => {
                tracing::warn!(workload = wid, error = %e, "removing a kept container failed")
            }
        }
    }

    /// Keep `wid`'s stopped container for its logs, replacing the service's
    /// previously kept one.
    async fn keep_failed(&self, wid: &str, service_id: &str) {
        for (other, svc, _) in self.kept() {
            if svc == service_id && other != wid {
                self.drop_kept(&other).await;
            }
        }
        let marker = self.kept_marker(wid);
        if let Some(dir) = marker.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(marker, service_id);
        tracing::info!(
            workload = wid,
            service = service_id,
            "kept the FAILED container for its logs: docker logs vk-{wid}"
        );
    }

    /// Remove kept containers older than KEEP_FAILED_FOR.
    async fn prune_kept(&self) {
        for (wid, _, age) in self.kept() {
            if age > KEEP_FAILED_FOR {
                self.drop_kept(&wid).await;
            }
        }
    }

    fn mark_failed(&self, wid: &str, l: &mut Local, reason: &str) {
        l.state = WorkloadState::Failed;
        l.reason = reason.to_string();
        let marker = self.failed_marker(wid);
        if let Some(dir) = marker.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(marker, reason);
        tracing::warn!(workload = wid, reason, "workload FAILED");
    }

    // ------------------------------------------------------------------
    // Startup adoption (FR-AGE-07)
    // ------------------------------------------------------------------

    /// Resume managing containers that already exist. Never restarts a
    /// running container.
    pub async fn adopt(self: &Arc<Self>) -> Result<usize, RuntimeError> {
        let containers = self.rt.list_by_label(LABEL_WORKLOAD).await?;
        let mut exited = Vec::new();
        let mut created = Vec::new();
        {
            let mut map = self.workloads.lock().unwrap();
            for c in &containers {
                let Some(wid) = c.labels.get(LABEL_WORKLOAD).cloned() else {
                    continue;
                };
                if map.contains_key(&wid) || self.is_kept(&wid) {
                    continue; // already managed, or a FAILED one kept for its logs
                }
                let label = |k: &str| c.labels.get(k).cloned().unwrap_or_default();
                let policy = parse_policy(&label(LABEL_RESTART));
                let mut l = Local::new(
                    label(LABEL_SERVICE),
                    label(LABEL_VERSION).parse().unwrap_or(0),
                    policy,
                    label(LABEL_KILL_TIMEOUT).parse().unwrap_or(10),
                    label(LABEL_DISK).parse().unwrap_or(u64::MAX),
                );
                l.container_id = Some(c.id.clone());
                l.check = c.labels.get(LABEL_CHECK).and_then(|v| Probe::from_label(v));
                l.batch = label(LABEL_BATCH) == "1";
                l.block_volumes = label(LABEL_BLOCK_VOLUMES)
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
                match c.state {
                    RunState::Running | RunState::Restarting | RunState::Paused => {
                        l.state = WorkloadState::Running;
                        l.reset_check();
                    }
                    RunState::Exited => match std::fs::read_to_string(self.failed_marker(&wid)) {
                        Ok(reason) => {
                            l.state = WorkloadState::Failed;
                            l.reason = reason;
                        }
                        Err(_) => {
                            // Exited while the agent was down: treat as a crash.
                            l.state = WorkloadState::Running;
                            exited.push(wid.clone());
                        }
                    },
                    RunState::Created | RunState::Other => created.push(wid.clone()),
                }
                map.insert(wid, l);
            }
        }
        for wid in exited {
            let code = match self.container_of(&wid) {
                Some(cid) => self
                    .rt
                    .inspect(&cid)
                    .await
                    .map(|d| d.exit_code as i32)
                    .unwrap_or(-1),
                None => -1,
            };
            self.handle_exit(&wid, code);
        }
        for wid in created {
            // Agent died between create and start: finish the start.
            if let Some(cid) = self.container_of(&wid) {
                let ok = self.start_container(&cid).await.is_ok();
                let mut map = self.workloads.lock().unwrap();
                if let Some(l) = map.get_mut(&wid) {
                    if ok {
                        l.state = WorkloadState::Running;
                        l.reset_check();
                    } else {
                        self.mark_failed(&wid, l, "START_FAILED");
                    }
                }
            }
        }
        Ok(containers.len())
    }

    fn container_of(&self, wid: &str) -> Option<String> {
        self.workloads
            .lock()
            .unwrap()
            .get(wid)
            .and_then(|l| l.container_id.clone())
    }

    // ------------------------------------------------------------------
    // Commands (FR-AGE-04)
    // ------------------------------------------------------------------

    /// Accept or reject a start. The ack means "accepted"; progress is
    /// reported through heartbeats.
    pub async fn start(self: &Arc<Self>, cmd: pb::StartWorkload) -> Result<(), String> {
        if self
            .workloads
            .lock()
            .unwrap()
            .contains_key(&cmd.workload_id)
        {
            return Ok(()); // idempotent: already known
        }
        if tokio::time::timeout(Duration::from_secs(3), self.rt.version())
            .await
            .map_or(true, |r| r.is_err())
        {
            return Err("RUNTIME_UNAVAILABLE".into());
        }
        let restart = cmd.restart.clone().unwrap_or(pb::RestartPolicy {
            attempts: 3,
            interval_seconds: 300,
            delay_seconds: 5,
        });
        let policy = Policy {
            attempts: restart.attempts,
            interval: Duration::from_secs(restart.interval_seconds as u64),
            delay: Duration::from_secs(restart.delay_seconds as u64),
        };
        {
            let mut map = self.workloads.lock().unwrap();
            if map.contains_key(&cmd.workload_id) {
                return Ok(());
            }
            let mut l = Local::new(
                cmd.service_id.clone(),
                cmd.service_version,
                policy,
                cmd.kill_timeout_seconds,
                cmd.disk_bytes,
            );
            l.batch = cmd.batch;
            l.block_volumes = block_names(&cmd);
            map.insert(cmd.workload_id.clone(), l);
        }
        let _ = std::fs::remove_file(self.failed_marker(&cmd.workload_id));
        let me = self.clone();
        tokio::spawn(async move { me.run_start(cmd, policy).await });
        Ok(())
    }

    async fn run_start(self: Arc<Self>, cmd: pb::StartWorkload, policy: Policy) {
        let wid = cmd.workload_id.clone();
        let result = self.do_start(&cmd, policy).await;
        let mut map = self.workloads.lock().unwrap();
        let Some(l) = map.get_mut(&wid) else { return };
        match result {
            Ok(cid) => {
                l.container_id = Some(cid);
                if l.state == WorkloadState::Starting {
                    l.state = WorkloadState::Running;
                    l.reset_check();
                    tracing::info!(workload = %wid, service = %cmd.service_id, "workload running");
                }
            }
            Err((reason, detail)) => {
                tracing::warn!(workload = %wid, %detail, "start failed");
                if !l.stopping {
                    self.mark_failed(&wid, l, &reason);
                }
            }
        }
        if l.stopping {
            // A stop arrived mid-start; finish it now that we know the container.
            let cid = l.container_id.clone();
            let timeout = l.kill_timeout;
            drop(map);
            let me = self.clone();
            tokio::spawn(async move { me.finish_stop(&wid, cid, timeout).await });
        }
    }

    /// Resolve `cmd`'s file secrets, write them for `wid` and add their
    /// mount; returns the container label that lists them (no values).
    async fn write_secret_files(
        &self,
        wid: &str,
        cmd: &pb::StartWorkload,
        mounts: &mut Vec<BindMount>,
    ) -> Result<String, (String, String)> {
        let Some(store) = self.cfg.secret_files.as_ref() else {
            return Err((
                "SECRET_FILES_UNAVAILABLE".into(),
                "this agent has no store for file secrets".into(),
            ));
        };
        let mut files: Vec<&pb::SecretFile> = cmd.secret_files.iter().collect();
        files.sort_by(|a, b| a.name.cmp(&b.name));
        let mut entries = Vec::with_capacity(files.len());
        for f in files {
            let spec = valkvork_common::models::SecretFileSpec {
                reference: f.reference.clone(),
                owner: (!f.owner.is_empty()).then(|| f.owner.clone()),
                mode: (!f.mode.is_empty()).then(|| f.mode.clone()),
            };
            let bad = |e: String| {
                (
                    format!("SECRET_UNRESOLVED: {} ({}): {e}", f.name, f.reference),
                    format!("secret {} ({}): {e}", f.name, f.reference),
                )
            };
            let (uid, gid, mode) = spec.file_owner_mode().map_err(bad)?;
            let value = self
                .cfg
                .secrets
                .resolve_for_start(&f.reference)
                .await
                .map_err(bad)?;
            entries.push((
                crate::secret_files::LabelEntry {
                    name: f.name.clone(),
                    reference: f.reference.clone(),
                    uid,
                    gid,
                    mode,
                },
                value,
            ));
        }
        let refs: Vec<_> = entries.iter().map(|(e, v)| (e, v.as_str())).collect();
        store
            .write(wid, &refs)
            .map_err(|e| ("SECRET_FILES_FAILED".to_string(), e))?;
        mounts.push(BindMount {
            source: store.dir(wid),
            target: crate::secret_files::MOUNT_TARGET.into(),
            read_only: true,
        });
        let label: Vec<_> = entries.into_iter().map(|(e, _)| e).collect();
        Ok(serde_json::to_string(&label).expect("serialisable"))
    }

    fn remove_secret_files(&self, wid: &str) {
        if let Some(store) = &self.cfg.secret_files {
            store.remove(wid);
        }
    }

    /// Resolve running workloads' file secrets again every
    /// `secrets.refresh_seconds` and rewrite those whose value changed, so
    /// a rotated secret reaches the container without a restart. A failure
    /// keeps the current file. Found from container labels, so this works
    /// for workloads adopted after an agent restart too.
    pub async fn run_secret_refresh(self: Arc<Self>) {
        let (Some(store), every) = (
            self.cfg.secret_files.clone(),
            self.cfg.secrets.refresh_seconds(),
        ) else {
            return;
        };
        if every == 0 {
            return;
        }
        let mut tick = tokio::time::interval(Duration::from_secs(every));
        tick.tick().await;
        loop {
            tick.tick().await;
            self.refresh_secret_files(&store).await;
        }
    }

    pub(crate) async fn refresh_secret_files(&self, store: &crate::secret_files::SecretFiles) {
        let Ok(list) = self.rt.list_by_label(LABEL_WORKLOAD).await else {
            return;
        };
        for c in list.into_iter().filter(|c| c.state == RunState::Running) {
            let (Some(wid), Some(label)) = (
                c.labels.get(LABEL_WORKLOAD),
                c.labels.get(crate::secret_files::LABEL_SECRET_FILES),
            ) else {
                continue;
            };
            let Ok(entries) = serde_json::from_str::<Vec<crate::secret_files::LabelEntry>>(label)
            else {
                tracing::warn!(workload = %wid, "unreadable secret files label");
                continue;
            };
            for e in entries {
                match self.cfg.secrets.resolve(&e.reference).await {
                    Ok(v) => match store.update(wid, &e, &v) {
                        Ok(true) => {
                            tracing::info!(workload = %wid, secret = %e.name, reference = %e.reference, "secret file updated")
                        }
                        Ok(false) => {}
                        Err(err) => {
                            tracing::warn!(workload = %wid, secret = %e.name, error = %err, "cannot update the secret file")
                        }
                    },
                    Err(err) => {
                        tracing::warn!(workload = %wid, secret = %e.name, reference = %e.reference, error = %err, "cannot refresh the secret file; keeping its current value")
                    }
                }
            }
        }
    }

    async fn do_start(
        &self,
        cmd: &pb::StartWorkload,
        policy: Policy,
    ) -> Result<String, (String, String)> {
        let wid = &cmd.workload_id;
        let alloc = self.alloc_dir(wid);
        std::fs::create_dir_all(&alloc)
            .and_then(|()| make_alloc_writable(&alloc))
            .map_err(|e| ("ALLOC_DIR_FAILED".to_string(), e.to_string()))?;

        let mut mounts = vec![BindMount {
            source: alloc,
            target: "/alloc".into(),
            read_only: false,
        }];
        for v in &cmd.volumes {
            if v.r#type == "block" {
                // Attached to this node by the controller before the start.
                // The local driver's volume is a directory; real devices
                // (EBS) arrive in stage 3.
                let dir = if v.local_path.is_empty() {
                    // A cloud disk, attached to this instance by the controller.
                    let Some(block) = &self.cfg.block else {
                        return Err((
                            "VOLUME_ATTACH_FAILED".to_string(),
                            format!(
                                "block volume {}: block volumes are off on this node (agent.toml [block_volumes])",
                                v.source
                            ),
                        ));
                    };
                    block.mount(&v.source, &v.cloud_id).await.map_err(|e| {
                        (
                            format!("VOLUME_ATTACH_FAILED: block volume {}: {e}", v.source),
                            format!("block volume {}: {e}", v.source),
                        )
                    })?
                } else {
                    PathBuf::from(&v.local_path)
                };
                if !dir.is_dir() || self.forbidden(&dir) {
                    return Err((
                        "VOLUME_ATTACH_FAILED".to_string(),
                        format!("block volume {}: {} is not usable", v.source, dir.display()),
                    ));
                }
                mounts.push(BindMount {
                    source: dir,
                    target: v.target.clone(),
                    read_only: false,
                });
                continue;
            }
            if v.r#type == "ephemeral" {
                let dir = self.volumes_dir(wid).join(&v.source);
                std::fs::create_dir_all(&dir)
                    .and_then(|()| make_alloc_writable(&dir))
                    .map_err(|e| ("VOLUME_DIR_FAILED".to_string(), e.to_string()))?;
                mounts.push(BindMount {
                    source: dir,
                    target: v.target.clone(),
                    read_only: false,
                });
                continue;
            }
            let hv = self.cfg.host_volumes.get(&v.source).ok_or_else(|| {
                (
                    "HOST_VOLUME_NOT_FOUND".to_string(),
                    format!("host volume {:?} is not declared in agent.toml", v.source),
                )
            })?;
            if self.forbidden(&hv.path) {
                return Err((
                    "FORBIDDEN_MOUNT".into(),
                    format!("{} may not be mounted into a workload", hv.path.display()),
                ));
            }
            mounts.push(BindMount {
                source: hv.path.clone(),
                target: v.target.clone(),
                read_only: v.read_only || hv.read_only,
            });
        }

        // Secrets first: a reference that cannot be resolved fails the start
        // before the image is pulled. Values go only into the container's env.
        let mut secret_env: Vec<(String, String)> = Vec::with_capacity(cmd.secrets.len());
        let mut names: Vec<&String> = cmd.secrets.keys().collect();
        names.sort();
        for name in names {
            let reference = &cmd.secrets[name];
            let value = self
                .cfg
                .secrets
                .resolve_for_start(reference)
                .await
                .map_err(|e| {
                    (
                        format!("SECRET_UNRESOLVED: {name} ({reference}): {e}"),
                        format!("secret {name} ({reference}): {e}"),
                    )
                })?;
            secret_env.push((name.clone(), value));
        }
        // File secrets: written to the in-memory store and mounted read-only
        // at /run/secrets; never in the container's definition or env.
        let secret_label = if cmd.secret_files.is_empty() {
            None
        } else {
            Some(self.write_secret_files(wid, cmd, &mut mounts).await?)
        };

        let mut auth =
            crate::runtime::registry_credentials(&self.cfg.registry_auth_file, &cmd.image);
        // Amazon ECR: a short-lived login from the node's role, when agent.toml's
        // registry_auth_file has nothing for the registry.
        let registry = crate::runtime::image_registry(&cmd.image);
        if auth.is_none() {
            if let Some(region) = crate::secrets::ecr_region(&registry) {
                let password = self
                    .cfg
                    .secrets
                    .ecr_password(&registry, region)
                    .await
                    .map_err(|e| ("IMAGE_PULL_FAILED".to_string(), format!("ECR login: {e}")))?;
                auth = Some(crate::runtime::RegistryCredentials {
                    username: "AWS".into(),
                    password,
                    server: registry.clone(),
                });
            }
        }
        self.rt.pull(&cmd.image, auth).await.map_err(|e| match e {
            RuntimeError::Unavailable(d) => ("RUNTIME_UNAVAILABLE".to_string(), d),
            other => ("IMAGE_PULL_FAILED".to_string(), other.to_string()),
        })?;
        if self.is_stopping(wid) {
            return Err(("STOPPED".into(), "stop requested during pull".into()));
        }

        let mut labels = HashMap::from([
            (LABEL_WORKLOAD.to_string(), wid.clone()),
            (LABEL_SERVICE.to_string(), cmd.service_id.clone()),
            (LABEL_VERSION.to_string(), cmd.service_version.to_string()),
            (
                LABEL_RESTART.to_string(),
                format!(
                    "{}/{}/{}",
                    policy.attempts,
                    policy.interval.as_secs(),
                    policy.delay.as_secs()
                ),
            ),
            (
                LABEL_KILL_TIMEOUT.to_string(),
                cmd.kill_timeout_seconds.to_string(),
            ),
            (LABEL_DISK.to_string(), cmd.disk_bytes.to_string()),
        ]);
        if cmd.batch {
            labels.insert(LABEL_BATCH.to_string(), "1".to_string());
        }
        // ${secret:NAME} inside a value: substituted here, so the value with
        // the secret in it exists only in the container's environment.
        let mut env: Vec<(String, String)> = Vec::with_capacity(cmd.env.len());
        let node_value = |name: &str| match name {
            "advertise_ip" => Some(self.cfg.advertise_ip.as_str()).filter(|v| !v.is_empty()),
            "id" => Some(self.cfg.node_id.as_str()),
            "class" => Some(self.cfg.node_class.as_str()),
            "hostname" => Some(self.cfg.hostname.as_str()),
            "provider" => Some(self.cfg.topology.provider.as_str()),
            // Unknown off a cloud unless agent.toml sets them.
            "region" => Some(self.cfg.topology.region.as_str()).filter(|v| !v.is_empty()),
            "zone" => Some(self.cfg.topology.zone.as_str()).filter(|v| !v.is_empty()),
            // Empty where the provider has none (AWS).
            "fault_domain" => Some(self.cfg.topology.fault_domain.as_str()),
            _ => None,
        };
        for (k, v) in &cmd.env {
            let v = &if v.contains("${node.") {
                valkvork_common::models::interpolate_node(v, node_value).map_err(|e| {
                    (
                        format!("NODE_VALUE_UNAVAILABLE: {k}: {e}"),
                        format!("env {k}: {e}"),
                    )
                })?
            } else {
                v.clone()
            };
            let value = if v.contains("${secret:") {
                valkvork_common::models::interpolate_secrets(v, |name| {
                    secret_env
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, val)| val.as_str())
                })
                .map_err(|e| {
                    (
                        format!("SECRET_UNRESOLVED: {k}: {e}"),
                        format!("env {k}: {e}"),
                    )
                })?
            } else {
                v.clone()
            };
            env.push((k.clone(), value));
        }
        env.sort();
        env.extend(secret_env);
        env.push(("VALKVORK_WORKLOAD_ID".into(), wid.clone()));
        env.push(("VALKVORK_SERVICE_ID".into(), cmd.service_id.clone()));
        let mut ports = Vec::with_capacity(cmd.ports.len());
        for p in &cmd.ports {
            let host_ip = match self.host_ip_of(&p.host_ip) {
                "" => None,
                "advertise" if self.cfg.advertise_ip.is_empty() => {
                    return Err((
                        "HOST_IP_UNAVAILABLE".into(),
                        format!(
                            "port {:?} binds the advertise address, which is unknown",
                            p.name
                        ),
                    ))
                }
                "advertise" => Some(self.cfg.advertise_ip.clone()),
                ip => Some(ip.to_string()),
            };
            ports.push(PublishedPort {
                container_port: p.container_port as u16,
                host_port: p.host_port as u16,
                host_ip,
            });
        }
        let probe = match &cmd.check {
            None => None,
            Some(c) => Some(self.probe_for(c, &cmd.ports)?),
        };
        if let Some(p) = &probe {
            labels.insert(LABEL_CHECK.to_string(), p.to_label());
        }
        if let Some(l) = secret_label {
            labels.insert(crate::secret_files::LABEL_SECRET_FILES.to_string(), l);
        }
        let blocks = block_names(cmd);
        if !blocks.is_empty() {
            labels.insert(LABEL_BLOCK_VOLUMES.to_string(), blocks.join(","));
        }
        if cmd.security.as_ref().is_some_and(|s| s.instance_metadata) {
            labels.insert(LABEL_INSTANCE_METADATA.to_string(), "true".to_string());
        }
        let mut security = cmd
            .security
            .as_ref()
            .map(|x| crate::runtime::Security {
                read_only_root: x.read_only_root,
                no_new_privileges: x.no_new_privileges,
                cap_drop: x.cap_drop.clone(),
                cap_add: x.cap_add.clone(),
                tmpfs: x
                    .tmpfs
                    .iter()
                    .map(|t| match t.split_once(':') {
                        Some((path, opts)) => (path.to_string(), opts.to_string()),
                        None => (t.clone(), String::new()),
                    })
                    .collect(),
                sysctls: HashMap::new(),
                pids_limit: (x.pids_limit > 0).then_some(x.pids_limit),
            })
            .unwrap_or_default();
        if security.pids_limit.is_none() && self.cfg.default_pids_limit > 0 {
            security.pids_limit = Some(self.cfg.default_pids_limit);
        }
        security.sysctls = cmd
            .sysctls
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let log = match &cmd.logging {
            None => None,
            Some(l) => {
                let mut options = HashMap::with_capacity(l.options.len());
                for (k, v) in &l.options {
                    let err = |e: String| {
                        (
                            format!("NODE_VALUE_UNAVAILABLE: logging {k}: {e}"),
                            format!("logging option {k}: {e}"),
                        )
                    };
                    let v = valkvork_common::models::interpolate_node(v, node_value)
                        .and_then(|v| {
                            valkvork_common::models::interpolate_workload(&v, &cmd.service_id, wid)
                        })
                        .map_err(err)?;
                    options.insert(k.clone(), v);
                }
                Some(crate::runtime::LogConfig {
                    driver: l.driver.clone(),
                    options,
                })
            }
        };
        let non_empty = |l: &Vec<String>| (!l.is_empty()).then(|| l.clone());
        let spec = ContainerSpec {
            name: format!("vk-{wid}"),
            image: cmd.image.clone(),
            cpu_millicores: cmd.cpu_millicores,
            memory_bytes: cmd.memory_bytes,
            env,
            entrypoint: non_empty(&cmd.entrypoint),
            command: non_empty(&cmd.command),
            ports,
            mounts,
            labels,
            dns: self.cfg.dns.clone(),
            security,
            log,
        };
        let cid = self
            .rt
            .create(&spec)
            .await
            .map_err(|e| ("CREATE_FAILED".to_string(), e.to_string()))?;
        if let Some(l) = self.workloads.lock().unwrap().get_mut(wid) {
            l.container_id = Some(cid.clone());
            l.check = probe;
        }
        if self.is_stopping(wid) {
            return Ok(cid);
        }
        self.start_container(&cid)
            .await
            .map_err(|e| ("START_FAILED".to_string(), e.to_string()))?;
        Ok(cid)
    }

    /// The bind address for a port's manifest `host_ip`: its own, or
    /// agent.toml's `default_host_ip` when it sets none.
    fn host_ip_of<'a>(&'a self, manifest: &'a str) -> &'a str {
        if manifest.is_empty() {
            &self.cfg.default_host_ip
        } else {
            manifest
        }
    }

    /// Start a container, then let it through to the metadata service if
    /// it may reach it (it has an address only once started).
    async fn start_container(&self, cid: &str) -> Result<(), RuntimeError> {
        self.rt.start(cid).await?;
        self.sync_metadata(None).await;
        Ok(())
    }

    /// Rewrite the metadata service rules from the running containers
    /// labelled for it, leaving out `exclude` (a container about to stop, so
    /// its address is not let through once Docker gives it to another).
    pub async fn sync_metadata(&self, exclude: Option<&str>) {
        let Some(g) = &self.cfg.metadata else { return };
        let mut last = g.lock.lock().await;
        let list = match self.rt.list_by_label(LABEL_WORKLOAD).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "metadata rules: cannot list containers; unchanged");
                return;
            }
        };
        let mut allowed = Vec::new();
        for c in list {
            let opted_in =
                c.labels.get(LABEL_INSTANCE_METADATA).map(String::as_str) == Some("true");
            if !opted_in || c.state != RunState::Running || Some(c.id.as_str()) == exclude {
                continue;
            }
            if let Ok(Some(ip)) = self.rt.inspect(&c.id).await.map(|d| d.ip_address) {
                allowed.push(ip);
            }
        }
        allowed.sort();
        allowed.dedup();
        match g.apply(&allowed).await {
            Ok(()) => {
                if last.as_ref() != Some(&allowed) {
                    tracing::info!(allowed = ?allowed, "instance metadata rules updated");
                    *last = Some(allowed);
                }
            }
            Err(e) => tracing::error!(error = %e, "cannot update the instance metadata rules"),
        }
    }

    /// Apply each host volume's `owner` and `mode` from agent.toml, creating
    /// the directory if needed, so images that run as a non-root user can
    /// write to it. Only the directory itself changes, never its contents.
    /// Protected paths, symlinks and non-directories are refused.
    pub fn prepare_host_volumes(&self) -> Result<(), String> {
        for (name, hv) in &self.cfg.host_volumes {
            let err = |e: String| format!("host volume {name} ({}): {e}", hv.path.display());
            let owner = hv.owner_ids().map_err(err)?;
            let mode = hv.mode_bits().map_err(err)?;
            if owner.is_none() && mode.is_none() {
                continue;
            }
            if self.forbidden(&hv.path) {
                return Err(err("refusing to change a protected path".into()));
            }
            std::fs::create_dir_all(&hv.path).map_err(|e| err(e.to_string()))?;
            let meta = std::fs::symlink_metadata(&hv.path).map_err(|e| err(e.to_string()))?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(err("must be a directory, not a symlink".into()));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if let Some((uid, gid)) = owner {
                    std::os::unix::fs::chown(&hv.path, Some(uid), gid)
                        .map_err(|e| err(format!("chown: {e}")))?;
                }
                if let Some(bits) = mode {
                    std::fs::set_permissions(&hv.path, std::fs::Permissions::from_mode(bits))
                        .map_err(|e| err(format!("chmod: {e}")))?;
                }
            }
            tracing::info!(
                volume = %name,
                path = %hv.path.display(),
                owner = hv.owner.as_deref().unwrap_or("-"),
                mode = hv.mode.as_deref().unwrap_or("-"),
                "prepared host volume"
            );
        }
        Ok(())
    }

    fn forbidden(&self, path: &Path) -> bool {
        // Check both the configured and the resolved path, so symlinks cannot
        // be used to smuggle the socket in (and /var/run → /run style links match).
        let resolve = |p: &Path| {
            [
                p.to_path_buf(),
                std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()),
            ]
        };
        let mut protected: Vec<PathBuf> = resolve(&self.cfg.docker_socket).into();
        for f in FORBIDDEN_MOUNTS {
            protected.extend(resolve(Path::new(f)));
        }
        for p in &self.cfg.protected_paths {
            protected.extend(resolve(p));
        }
        resolve(path).iter().any(|cand| {
            protected
                .iter()
                .any(|p| p.starts_with(cand) || cand.starts_with(p))
        })
    }

    fn is_stopping(&self, wid: &str) -> bool {
        self.workloads
            .lock()
            .unwrap()
            .get(wid)
            .is_none_or(|l| l.stopping)
    }

    /// Stop and remove. Unknown workloads ack success (FR-AGE-04).
    pub async fn stop(self: &Arc<Self>, cmd: pb::StopWorkload) -> Result<(), String> {
        let wid = cmd.workload_id.clone();
        let target = {
            let mut map = self.workloads.lock().unwrap();
            match map.get_mut(&wid) {
                Some(l) => {
                    if l.stopping {
                        return Ok(()); // already in progress
                    }
                    l.stopping = true;
                    if l.state == WorkloadState::Starting && l.container_id.is_none() {
                        None // run_start finishes the stop
                    } else {
                        Some((l.container_id.clone(), cmd.kill_timeout_seconds))
                    }
                }
                None => Some((None, cmd.kill_timeout_seconds)),
            }
        };
        if let Some((cid, timeout)) = target {
            let me = self.clone();
            tokio::spawn(async move { me.finish_stop(&wid, cid, timeout).await });
        }
        Ok(())
    }

    /// Unmount the cloud disks no remaining workload uses, so the controller
    /// may detach them.
    async fn release_block_volumes(&self, names: Vec<String>) {
        let Some(block) = &self.cfg.block else { return };
        for name in names {
            let used = || {
                self.workloads
                    .lock()
                    .unwrap()
                    .values()
                    .any(|l| l.block_volumes.contains(&name))
            };
            if let Err(e) = block.release(&name, used).await {
                tracing::warn!(volume = %name, error = %e, "cannot unmount the block volume; it stays in use");
            }
        }
    }

    async fn finish_stop(&self, wid: &str, container_id: Option<String>, timeout: u32) {
        if self.is_kept(wid) {
            return; // already stopped, and kept for its logs
        }
        // A FAILED container is kept, stopped, so its logs show why it failed.
        // Not one that filled its disk: its writable layer is the problem.
        let keep = self.workloads.lock().unwrap().get(wid).and_then(|l| {
            (l.state == WorkloadState::Failed
                && l.container_id.is_some()
                && l.reason != "EPHEMERAL_DISK_EXCEEDED")
                .then(|| l.service_id.clone())
        });
        let id = container_id.unwrap_or_else(|| format!("vk-{wid}"));
        self.sync_metadata(Some(&id)).await;
        if let Err(e) = self.rt.stop(&id, timeout).await {
            tracing::warn!(workload = wid, error = %e, "stop failed; removing forcibly");
        }
        if let Some(service_id) = keep {
            self.keep_failed(wid, &service_id).await;
            let _ = std::fs::remove_dir_all(self.alloc_dir(wid));
            let _ = std::fs::remove_dir_all(self.volumes_dir(wid));
            self.remove_secret_files(wid);
            let _ = std::fs::remove_file(self.failed_marker(wid));
            let blocks = self
                .workloads
                .lock()
                .unwrap()
                .remove(wid)
                .map(|l| l.block_volumes);
            self.release_block_volumes(blocks.unwrap_or_default()).await;
            return;
        }
        if let Err(e) = self.rt.remove(&id).await {
            tracing::warn!(workload = wid, error = %e, "remove failed");
            // Keep the entry so the controller keeps seeing it and retries.
            if let Some(l) = self.workloads.lock().unwrap().get_mut(wid) {
                l.stopping = false;
            }
            return;
        }
        let _ = std::fs::remove_dir_all(self.alloc_dir(wid));
        let _ = std::fs::remove_dir_all(self.volumes_dir(wid));
        self.remove_secret_files(wid);
        let _ = std::fs::remove_file(self.failed_marker(wid));
        let blocks = self
            .workloads
            .lock()
            .unwrap()
            .remove(wid)
            .map(|l| l.block_volumes);
        self.release_block_volumes(blocks.unwrap_or_default()).await;
        tracing::info!(workload = wid, "workload stopped and removed");
    }

    // ------------------------------------------------------------------
    // Restart policy (FR-AGE-06)
    // ------------------------------------------------------------------

    fn handle_exit(self: &Arc<Self>, wid: &str, exit_code: i32) {
        let mut map = self.workloads.lock().unwrap();
        let Some(l) = map.get_mut(wid) else { return };
        if l.stopping || l.state != WorkloadState::Running {
            return;
        }
        l.exit_code = exit_code;
        let oom = std::mem::take(&mut l.oom);
        let now = Instant::now();
        let window = l.policy.interval;
        while l
            .recent_restarts
            .front()
            .is_some_and(|t| now.duration_since(*t) > window)
        {
            l.recent_restarts.pop_front();
        }
        let unhealthy = std::mem::take(&mut l.unhealthy_stop);
        if l.batch && exit_code == 0 && !oom && !unhealthy {
            l.state = WorkloadState::Completed;
            l.reason = "COMPLETED".into();
            l.health = pb::HealthState::Unspecified;
            tracing::info!(workload = wid, "batch workload completed");
            return;
        }
        let reason = if oom {
            "OOM_KILLED"
        } else if unhealthy {
            "UNHEALTHY"
        } else {
            "EXITED"
        };
        if Self::take_restart(l, now) {
            l.reason = format!("{reason}({exit_code})");
            tracing::info!(
                workload = wid,
                exit_code,
                reason,
                restart = l.restart_count,
                "container exited; restarting in place"
            );
            let delay = l.policy.delay;
            drop(map);
            self.restart_in_place(wid.to_string(), delay);
        } else {
            l.exit_code = exit_code;
            self.mark_failed(wid, l, reason);
        }
    }

    /// Use one of the policy's attempts for an in-place restart, if any are
    /// left in the window (which the caller has already trimmed).
    fn take_restart(l: &mut Local, now: Instant) -> bool {
        if (l.recent_restarts.len() as u32) >= l.policy.attempts {
            return false;
        }
        l.state = WorkloadState::Restarting;
        l.restart_count += 1;
        crate::metrics::LOCAL_RESTARTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        l.recent_restarts.push_back(now);
        true
    }

    /// Start the stopped container again after `delay`. A start that fails
    /// uses another attempt and tries again; the workload is FAILED
    /// (START_FAILED) only once the attempts are used up (finding F4).
    fn restart_in_place(self: &Arc<Self>, wid: String, delay: Duration) {
        let me = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            if me.is_stopping(&wid) {
                return;
            }
            let Some(cid) = me.container_of(&wid) else {
                if let Some(l) = me.workloads.lock().unwrap().get_mut(&wid) {
                    if l.state == WorkloadState::Restarting {
                        me.mark_failed(&wid, l, "START_FAILED");
                    }
                }
                return;
            };
            let result = me.start_container(&cid).await;
            let mut map = me.workloads.lock().unwrap();
            let Some(l) = map.get_mut(&wid) else { return };
            if l.state != WorkloadState::Restarting || l.stopping {
                return;
            }
            match result {
                Ok(()) => {
                    l.state = WorkloadState::Running;
                    l.cpu = CpuRate::default();
                    l.reset_check();
                }
                Err(e) => {
                    let now = Instant::now();
                    let window = l.policy.interval;
                    while l
                        .recent_restarts
                        .front()
                        .is_some_and(|t| now.duration_since(*t) > window)
                    {
                        l.recent_restarts.pop_front();
                    }
                    if Self::take_restart(l, now) {
                        l.reason = "START_FAILED".into();
                        tracing::warn!(
                            workload = %wid,
                            error = %e,
                            restart = l.restart_count,
                            "in-place restart failed; trying again"
                        );
                        let delay = l.policy.delay;
                        drop(map);
                        me.restart_in_place(wid, delay);
                    } else {
                        tracing::warn!(workload = %wid, error = %e, "in-place restart failed");
                        me.mark_failed(&wid, l, "START_FAILED");
                    }
                }
            }
        });
    }

    /// Consume runtime events forever, resubscribing if the runtime restarts.
    pub async fn run_events(self: Arc<Self>) {
        loop {
            let mut events = self.rt.events(LABEL_WORKLOAD);
            // Events may have been missed while unsubscribed.
            self.resync().await;
            while let Some(ev) = events.next().await {
                match ev {
                    Ok(RuntimeEvent::Oom { workload_id, .. }) => {
                        if let Some(l) = self.workloads.lock().unwrap().get_mut(&workload_id) {
                            l.oom = true;
                        }
                    }
                    Ok(RuntimeEvent::Died {
                        workload_id,
                        container_id,
                        exit_code,
                    }) => {
                        let ours = self.container_of(&workload_id).as_deref()
                            == Some(container_id.as_str());
                        if ours {
                            self.handle_exit(&workload_id, exit_code as i32);
                        }
                        self.sync_metadata(None).await;
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "runtime event stream failed");
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }

    /// Safety net for missed events: compare RUNNING entries with reality.
    async fn resync(self: &Arc<Self>) {
        self.sync_metadata(None).await;
        let Ok(list) = self.rt.list_by_label(LABEL_WORKLOAD).await else {
            return;
        };
        // Labelled containers we do not know (created behind our back, or left
        // over): adopt them so the inventory is complete and the controller
        // can decide their fate (FR-CON-03 orphans).
        let unknown = {
            let map = self.workloads.lock().unwrap();
            list.iter().any(|c| {
                c.labels
                    .get(LABEL_WORKLOAD)
                    .is_some_and(|w| !map.contains_key(w) && !self.is_kept(w))
            })
        };
        if unknown {
            match self.adopt().await {
                Ok(_) => tracing::info!("adopted unknown labelled containers"),
                Err(e) => tracing::warn!(error = %e, "adopting unknown containers failed"),
            }
        }
        let states: HashMap<String, RunState> = list.into_iter().map(|c| (c.id, c.state)).collect();
        let candidates: Vec<(String, String)> = self
            .workloads
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, l)| l.state == WorkloadState::Running && !l.stopping)
            .filter_map(|(w, l)| Some((w.clone(), l.container_id.clone()?)))
            .collect();
        for (wid, cid) in candidates {
            match states.get(&cid) {
                // A paused process has not exited: leave it to its health
                // check. Treating it as an exit restarted it in place, which
                // fails on a paused container and failed the workload.
                Some(RunState::Running) | Some(RunState::Restarting) | Some(RunState::Paused) => {}
                Some(_) => {
                    let code = self
                        .rt
                        .inspect(&cid)
                        .await
                        .map(|d| d.exit_code as i32)
                        .unwrap_or(-1);
                    self.handle_exit(&wid, code);
                }
                None => {
                    if let Some(l) = self.workloads.lock().unwrap().get_mut(&wid) {
                        if l.state == WorkloadState::Running && !l.stopping {
                            self.mark_failed(&wid, l, "CONTAINER_MISSING");
                        }
                    }
                }
            }
        }
    }

    /// Periodic resync, for runtimes whose event stream silently stalls.
    pub async fn run_resync(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        let mut n: u64 = 0;
        loop {
            tick.tick().await;
            self.resync().await;
            if n.is_multiple_of(30) {
                self.prune_kept().await; // every 5 minutes
            }
            n += 1;
        }
    }

    // ------------------------------------------------------------------
    // Ephemeral disk enforcement (FR-AGE-08)
    // ------------------------------------------------------------------

    pub async fn run_disk_checks(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(10));
        let mut n: u64 = 0;
        loop {
            tick.tick().await;
            let check_rw = n.is_multiple_of(6); // every 60 s
            n += 1;
            let running: Vec<(String, Option<String>)> = self
                .workloads
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, l)| l.state == WorkloadState::Running && !l.stopping)
                .map(|(w, l)| (w.clone(), l.container_id.clone()))
                .collect();
            for (wid, cid) in running {
                let alloc = dir_size(&self.alloc_dir(&wid)) + dir_size(&self.volumes_dir(&wid));
                let rw = match (&cid, check_rw) {
                    (Some(cid), true) => self.rt.writable_layer_size(cid).await.ok(),
                    _ => None,
                };
                let exceeded = {
                    let mut map = self.workloads.lock().unwrap();
                    let Some(l) = map.get_mut(&wid) else { continue };
                    l.alloc_bytes = alloc;
                    if let Some(rw) = rw {
                        l.rw_bytes = rw;
                    }
                    let over = l.alloc_bytes + l.rw_bytes > l.disk_limit
                        && l.state == WorkloadState::Running
                        && !l.stopping;
                    if over {
                        // FAILED first, so the resulting exit is not restarted.
                        self.mark_failed(&wid, l, "EPHEMERAL_DISK_EXCEEDED");
                    }
                    over.then(|| (l.container_id.clone(), l.kill_timeout))
                };
                if let Some((Some(cid), timeout)) = exceeded {
                    self.sync_metadata(Some(&cid)).await;
                    let _ = self.rt.stop(&cid, timeout).await;
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Reporting (FR-AGE-03)
    // ------------------------------------------------------------------

    /// Sample cgroup counters and return a status for every managed container.
    /// Managed containers by state, for metrics. Cheap: no cgroup reads.
    pub fn state_counts(&self) -> std::collections::BTreeMap<&'static str, u32> {
        let mut out: std::collections::BTreeMap<&'static str, u32> = [
            "starting",
            "running",
            "restarting",
            "stopped",
            "failed",
            "completed",
        ]
        .into_iter()
        .map(|s| (s, 0))
        .collect();
        for l in self.workloads.lock().unwrap().values() {
            let key = match l.state {
                WorkloadState::Starting => "starting",
                WorkloadState::Running => "running",
                WorkloadState::Restarting => "restarting",
                WorkloadState::Stopped => "stopped",
                WorkloadState::Failed => "failed",
                WorkloadState::Completed => "completed",
                WorkloadState::Unspecified => continue,
            };
            *out.entry(key).or_default() += 1;
        }
        out
    }

    /// Where and how to probe a workload: through its published port, at the
    /// port's bind address, or loopback when it binds every address.
    fn probe_for(
        &self,
        c: &pb::HealthCheck,
        ports: &[pb::PortMapping],
    ) -> Result<Probe, (String, String)> {
        let bad = |msg: String| ("CHECK_INVALID".to_string(), msg);
        let timing = |kind| Probe {
            kind,
            interval: Duration::from_secs(c.interval_seconds.max(1) as u64),
            timeout: Duration::from_secs(c.timeout_seconds.max(1) as u64),
            failures: c.failures.max(1),
            grace: Duration::from_secs(c.grace_seconds as u64),
        };
        if c.r#type == "exec" {
            if c.command.first().is_none_or(|p| p.is_empty()) {
                return Err(bad("an exec check needs a command".into()));
            }
            return Ok(timing(CheckKind::Exec {
                command: c.command.clone(),
            }));
        }
        let port = ports
            .iter()
            .find(|p| p.name == c.port_name)
            .ok_or_else(|| {
                bad(format!(
                    "check port {:?} is not a published port",
                    c.port_name
                ))
            })?;
        let ip: std::net::IpAddr = match self.host_ip_of(&port.host_ip) {
            "" | "0.0.0.0" => std::net::Ipv4Addr::LOCALHOST.into(),
            "::" => std::net::Ipv6Addr::LOCALHOST.into(),
            "advertise" => self
                .cfg
                .advertise_ip
                .parse()
                .map_err(|_| bad("the advertise address is unknown".into()))?,
            other => other
                .parse()
                .map_err(|_| bad(format!("bad host_ip {other:?}")))?,
        };
        let target = std::net::SocketAddr::new(ip, port.host_port as u16);
        Ok(timing(if c.r#type == "http" {
            CheckKind::Http {
                target,
                path: if c.path.is_empty() {
                    "/".into()
                } else {
                    c.path.clone()
                },
            }
        } else {
            CheckKind::Tcp { target }
        }))
    }

    // ------------------------------------------------------------------
    // Health checks
    // ------------------------------------------------------------------

    /// Probe due workloads every second, forever.
    pub async fn run_health_checks(self: Arc<Self>) {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            self.check_due();
        }
    }

    /// Start the probes that are due; each reports back on its own.
    fn check_due(self: &Arc<Self>) {
        let now = Instant::now();
        let mut due = Vec::new();
        {
            let mut map = self.workloads.lock().unwrap();
            for (wid, l) in map.iter_mut() {
                let Some(p) = &l.check else { continue };
                if l.state != WorkloadState::Running
                    || l.stopping
                    || l.probing
                    || now < l.next_check
                {
                    continue;
                }
                l.probing = true;
                l.next_check = now + p.interval;
                due.push((wid.clone(), l.check_gen, p.clone(), l.container_id.clone()));
            }
        }
        for (wid, gen, probe, cid) in due {
            let me = self.clone();
            tokio::spawn(async move {
                let result = match &probe.kind {
                    CheckKind::Exec { command } => me.exec_probe(cid, command, probe.timeout).await,
                    _ => probe.run().await,
                };
                me.probe_result(&wid, gen, result);
            });
        }
    }

    /// An exec check: the command in the container, healthy on exit 0. A
    /// paused container fails it (Docker refuses to exec into one), and a
    /// hung process times it out.
    async fn exec_probe(
        &self,
        cid: Option<String>,
        command: &[String],
        timeout: Duration,
    ) -> Result<(), String> {
        let cid = cid.ok_or("no container")?;
        match tokio::time::timeout(timeout, self.rt.exec(&cid, command)).await {
            Err(_) => Err(format!("timed out after {}s", timeout.as_secs())),
            Ok(Err(e)) => Err(format!("exec: {e}")),
            Ok(Ok(0)) => Ok(()),
            Ok(Ok(code)) => Err(format!("exited {code}")),
        }
    }

    fn probe_result(self: &Arc<Self>, wid: &str, gen: u64, result: Result<(), String>) {
        let mut map = self.workloads.lock().unwrap();
        let Some(l) = map.get_mut(wid) else { return };
        if l.check_gen != gen {
            return; // from before a restart
        }
        l.probing = false;
        if l.state != WorkloadState::Running || l.stopping {
            return;
        }
        let Some(p) = l.check.clone() else { return };
        match result {
            Ok(()) => {
                if l.health != pb::HealthState::Healthy {
                    tracing::info!(workload = wid, "health check passing");
                }
                l.health = pb::HealthState::Healthy;
                l.check_failures = 0;
                l.ever_healthy = true;
            }
            Err(e) => {
                if !l.ever_healthy && l.run_since.elapsed() < p.grace {
                    return; // still starting up
                }
                l.check_failures += 1;
                tracing::debug!(workload = wid, error = %e, failures = l.check_failures, "health check failed");
                if l.check_failures >= p.failures && l.health != pb::HealthState::Unhealthy {
                    l.health = pb::HealthState::Unhealthy;
                    l.unhealthy_stop = true;
                    tracing::warn!(
                        workload = wid,
                        error = %e,
                        failures = l.check_failures,
                        "health check failed repeatedly; restarting the container"
                    );
                    // The exit that follows goes through the restart policy.
                    if let Some(cid) = l.container_id.clone() {
                        let timeout = l.kill_timeout;
                        let me = self.clone();
                        tokio::spawn(async move {
                            let _ = me.rt.stop(&cid, timeout).await;
                        });
                    }
                }
            }
        }
    }

    /// Block volumes a workload on this node still uses: every one the
    /// agent still tracks, until its container is gone.
    pub fn block_volumes_in_use(&self) -> Vec<String> {
        let map = self.workloads.lock().unwrap();
        let mut names: Vec<String> = map
            .values()
            .flat_map(|l| l.block_volumes.iter().cloned())
            .collect();
        drop(map);
        // Mounted counts as in use: never detached under a filesystem.
        if let Some(b) = &self.cfg.block {
            names.extend(b.mounted());
        }
        names.sort();
        names.dedup();
        names
    }

    pub fn report(&self) -> Vec<pb::WorkloadStatus> {
        let now = Instant::now();
        let mut map = self.workloads.lock().unwrap();
        let mut out = Vec::with_capacity(map.len());
        for (wid, l) in map.iter_mut() {
            if let (Some(cid), WorkloadState::Running) = (&l.container_id, l.state) {
                if let Some((usage, mem)) = read_container(&self.rt.cgroup_paths(cid)) {
                    l.cpu_millicores = l.cpu.update(now, usage);
                    l.memory_bytes = mem;
                }
            } else {
                l.cpu_millicores = 0;
            }
            out.push(pb::WorkloadStatus {
                workload_id: wid.clone(),
                service_id: l.service_id.clone(),
                service_version: l.service_version,
                container_id: l.container_id.clone().unwrap_or_default(),
                state: l.state as i32,
                reason: l.reason.clone(),
                exit_code: l.exit_code,
                restart_count: l.restart_count,
                cpu_usage_millicores: l.cpu_millicores,
                memory_used_bytes: l.memory_bytes,
                disk_used_bytes: l.alloc_bytes + l.rw_bytes,
                health: l.health as i32,
            });
        }
        out
    }
}

/// `/alloc` must be writable whatever user the image runs as, so the
/// directory is world-writable with the sticky bit, like `/tmp`. It is only
/// mounted into its own container, and the parent `alloc/` stays `root 0711`,
/// so other host users cannot list it.
fn make_alloc_writable(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o1777))?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn parse_policy(s: &str) -> Policy {
    let mut it = s.split('/').map(|p| p.parse::<u64>().ok());
    match (
        it.next().flatten(),
        it.next().flatten(),
        it.next().flatten(),
    ) {
        (Some(a), Some(i), Some(d)) => Policy {
            attempts: a as u32,
            interval: Duration::from_secs(i),
            delay: Duration::from_secs(d),
        },
        _ => Policy {
            attempts: 3,
            interval: Duration::from_secs(300),
            delay: Duration::from_secs(5),
        },
    }
}

#[cfg(test)]
mod tests;

fn block_names(cmd: &pb::StartWorkload) -> Vec<String> {
    cmd.volumes
        .iter()
        .filter(|v| v.r#type == "block")
        .map(|v| v.source.clone())
        .collect()
}
