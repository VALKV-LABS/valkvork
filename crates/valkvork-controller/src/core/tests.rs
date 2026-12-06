//! Behaviour tests for the core, driven without any network.

use super::*;
use pb::WorkloadState;
use std::time::Duration;
use valkvork_common::models::{ChangeKind, NodeStatus, RolloutStatus, ServiceStatus};

type Rx = mpsc::Receiver<Result<pb::ControllerMessage, tonic::Status>>;

const TOKEN: &str = "join-token";

fn cfg() -> ControllerConfig {
    ControllerConfig {
        recovery_grace_period_seconds: 0,
        ..Default::default()
    }
}

fn core() -> Core {
    Core::new(cfg(), Db::open_in_memory().unwrap(), TOKEN.into()).unwrap()
}

fn manifest(id: &str, image: &str, replicas: u32, extra: &str) -> String {
    format!(
        "[service]\nid = \"{id}\"\nimage = \"{image}\"\nreplicas = {replicas}\n\n[resources]\ncpu = 0.5\nmemory = \"256MiB\"\n{extra}"
    )
}

struct Agent {
    id: String,
    conn: u64,
    rx: Rx,
}

impl Agent {
    /// Drain everything the controller sent on this stream.
    fn take(&mut self) -> Vec<pb::controller_message::Msg> {
        let mut out = vec![];
        while let Ok(m) = self.rx.try_recv() {
            out.extend(m.unwrap().msg);
        }
        out
    }

    fn starts(&mut self) -> Vec<pb::StartWorkload> {
        self.take()
            .into_iter()
            .filter_map(|m| match m {
                pb::controller_message::Msg::StartWorkload(s) => Some(s),
                _ => None,
            })
            .collect()
    }
}

fn stops(msgs: &[pb::controller_message::Msg]) -> Vec<String> {
    msgs.iter()
        .filter_map(|m| match m {
            pb::controller_message::Msg::StopWorkload(s) => Some(s.workload_id.clone()),
            _ => None,
        })
        .collect()
}

/// Agents support every feature, except nodes whose id starts with "old",
/// which behave like an agent from before the features existed.
fn features_for(id: &str) -> Vec<String> {
    if id.starts_with("old") {
        vec![]
    } else {
        valkvork_common::models::AGENT_FEATURES
            .iter()
            .map(|f| f.to_string())
            .chain(["block_volumes".to_string()])
            .collect()
    }
}

/// A node's zone: the part of its id after a '.' ("a.z2" is in z2), else
/// zone-a.
fn zone_for(id: &str) -> String {
    id.split_once('.')
        .map(|(_, z)| z.to_string())
        .unwrap_or_else(|| "zone-a".into())
}

static CONN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn register_with(
    c: &mut Core,
    id: &str,
    class: &str,
    token: &str,
    inventory: Vec<pb::WorkloadStatus>,
) -> Agent {
    register_full(c, id, class, token, inventory, vec![])
}

fn register_full(
    c: &mut Core,
    id: &str,
    class: &str,
    token: &str,
    inventory: Vec<pb::WorkloadStatus>,
    host_volumes: Vec<String>,
) -> Agent {
    let (tx, rx) = mpsc::channel(1024);
    let conn = CONN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let register = pb::Register {
        node_id: id.into(),
        join_token: token.into(),
        hostname: format!("host-{id}"),
        ip_address: "10.0.0.1".into(),
        node_class: class.into(),
        agent_version: "0.1.0".into(),
        allocatable_cpu_millicores: 2000,
        allocatable_memory_bytes: 4 << 30,
        host_volumes,
        inventory,
        runtime: "docker/27.3.1".into(),
        provider: "aws".into(),
        region: "region-1".into(),
        zone: zone_for(id),
        fault_domain: String::new(),
        instance_id: format!("i-{id}"),
        max_block_volumes: 20,
        block_volumes: vec![],
        features: features_for(id),
    };
    c.handle(CoreMsg::AgentConnected {
        register,
        conn_id: conn,
        tx,
        client_cert: None,
    });
    c.finish().unwrap();
    Agent {
        id: id.into(),
        conn,
        rx,
    }
}

fn register(c: &mut Core, id: &str) -> Agent {
    let mut a = register_with(c, id, "general", TOKEN, vec![]);
    let first = a.take();
    assert!(
        matches!(first.first(), Some(pb::controller_message::Msg::RegisterAck(ack)) if ack.accepted)
    );
    a
}

fn status(wid: &str, state: WorkloadState) -> pb::WorkloadStatus {
    pb::WorkloadStatus {
        workload_id: wid.into(),
        state: state as i32,
        container_id: format!("c-{wid}"),
        ..Default::default()
    }
}

fn heartbeat(c: &mut Core, a: &Agent, workloads: Vec<pb::WorkloadStatus>) {
    let hb = pb::Heartbeat {
        seq: 1,
        workloads,
        ..Default::default()
    };
    c.handle(CoreMsg::AgentMsg {
        node_id: a.id.clone(),
        conn_id: a.conn,
        msg: pb::agent_message::Msg::Heartbeat(hb),
    });
    c.finish().unwrap();
}

fn apply(c: &mut Core, m: &str) -> ApplyOutcome {
    let out = c.apply(m, false, "test").unwrap();
    c.reconcile();
    c.finish().unwrap();
    out
}

fn by_status(c: &Core, svc: &str, s: WorkloadStatus) -> Vec<Workload> {
    let mut v: Vec<_> = c
        .workloads
        .values()
        .filter(|w| w.service_id == svc && w.status == s)
        .cloned()
        .collect();
    v.sort_by_key(|w| w.created_at);
    v
}

/// Report every ASSIGNED workload on `a` as RUNNING, started long enough ago
/// to satisfy `min_healthy_time`.
fn run_all(c: &mut Core, a: &Agent) {
    let on_node: Vec<_> = c
        .workloads
        .values()
        .filter(|w| {
            w.node_id.as_deref() == Some(&a.id)
                && matches!(w.status, WorkloadStatus::Assigned | WorkloadStatus::Running)
        })
        .map(|w| status(&w.workload_id, WorkloadState::Running))
        .collect();
    heartbeat(c, a, on_node);
    for w in c.workloads.values_mut() {
        if w.status == WorkloadStatus::Running {
            w.started_at = Some(now_ms() - 60_000);
        }
    }
}

#[test]
fn rejects_bad_join_token() {
    let mut c = core();
    let mut a = register_with(&mut c, "n1", "general", "wrong", vec![]);
    match a.take().as_slice() {
        [pb::controller_message::Msg::RegisterAck(ack)] => assert!(!ack.accepted),
        other => panic!("unexpected {other:?}"),
    }
    assert!(c.nodes.is_empty());
}

#[test]
fn at01_apply_twice_is_unchanged() {
    let mut c = core();
    let mut a = register(&mut c, "n1");
    let m = manifest("web", "nginx:1.27", 1, "");
    assert_eq!(apply(&mut c, &m).change, ChangeKind::Created);
    assert_eq!(a.starts().len(), 1);
    let events = c.db.count_rows("cluster_events");

    let again = apply(&mut c, &m);
    assert_eq!(again.change, ChangeKind::Unchanged);
    assert!(a.take().is_empty(), "no commands on unchanged apply");
    assert_eq!(
        c.db.count_rows("cluster_events"),
        events,
        "no writes on unchanged apply"
    );
}

#[test]
fn at02_scale_up_spreads_and_runs() {
    let mut c = core();
    let mut agents: Vec<_> = ["n1", "n2", "n3"]
        .iter()
        .map(|n| register(&mut c, n))
        .collect();
    apply(&mut c, &manifest("web", "nginx:1.27", 1, ""));
    let out = apply(&mut c, &manifest("web", "nginx:1.27", 3, ""));
    assert_eq!(out.change, ChangeKind::ScaleOnly);
    assert_eq!(out.version, 1, "scale-only never bumps the version");

    let per_node: Vec<usize> = agents.iter_mut().map(|a| a.starts().len()).collect();
    assert_eq!(per_node, vec![1, 1, 1], "spread across nodes");
    for a in &agents {
        run_all(&mut c, a);
    }
    assert_eq!(by_status(&c, "web", WorkloadStatus::Running).len(), 3);
}

#[test]
fn manual_scale_is_restored_by_next_apply() {
    let mut c = core();
    let _a = register(&mut c, "n1");
    let m = manifest("web", "nginx:1.27", 2, "");
    apply(&mut c, &m);
    c.scale_service_for_test("web", 1);
    let out = c.apply(&m, true, "test").unwrap();
    assert_eq!(out.change, ChangeKind::ScaleOnly, "plan shows drift");
    apply(&mut c, &m);
    assert_eq!(c.services["web"].target_replicas, 2);
}

#[test]
fn autoscaled_apply_never_resets_target() {
    let mut c = core();
    let _a = register(&mut c, "n1");
    let auto = "[autoscale]\nmin_replicas = 2\nmax_replicas = 6\ntarget_cpu_percent = 50\n";
    apply(&mut c, &manifest("web", "nginx:1.27", 3, auto));
    c.services.get_mut("web").unwrap().target_replicas = 5; // autoscaler moved it
    apply(&mut c, &manifest("web", "nginx:1.27", 3, auto));
    assert_eq!(c.services["web"].target_replicas, 5);
    let narrower = "[autoscale]\nmin_replicas = 2\nmax_replicas = 4\ntarget_cpu_percent = 50\n";
    apply(&mut c, &manifest("web", "nginx:1.27", 3, narrower));
    assert_eq!(
        c.services["web"].target_replicas, 4,
        "clamped into [min, max]"
    );
}

#[test]
fn validation_errors_write_nothing() {
    let mut c = core();
    let err = c
        .apply(&manifest("Bad_Id", "nginx:1", 1, ""), false, "t")
        .unwrap_err();
    match err {
        ValkvorkError::Validation(v) => assert_eq!(v[0].code.to_string(), "INVALID_SERVICE_ID"),
        e => panic!("{e}"),
    }
    c.finish().unwrap();
    assert_eq!(c.db.count_rows("services"), 0);
}

#[test]
fn unplaceable_workload_stays_pending_with_reason() {
    let mut c = core();
    let _a = register(&mut c, "n1");
    let out = apply(
        &mut c,
        &manifest(
            "web",
            "nginx:1",
            1,
            "[constraints]\nrequired_class = \"gpu\"\n",
        ),
    );
    assert!(out.warnings.iter().any(|w| w.contains("UNSATISFIABLE_NOW")));
    let p = by_status(&c, "web", WorkloadStatus::Pending);
    assert_eq!(p.len(), 1);
    assert!(
        p[0].status_reason
            .as_deref()
            .unwrap()
            .starts_with("NO_NODE"),
        "{:?}",
        p[0].status_reason
    );
}

/// Flow 3 / AT-05: node lost → replacement elsewhere → old copy stopped on
/// reconnect, ending with exactly the target count.
#[test]
fn lost_node_is_replaced_and_old_copy_stopped_on_reconnect() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    let mut b = register(&mut c, "b");
    // Fill b's memory so the first placement lands on a.
    c.nodes.get_mut("b").unwrap().node.allocatable_memory_bytes = 1 << 20;
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    assert_eq!(a.starts().len(), 1);
    run_all(&mut c, &a);
    let old = by_status(&c, "web", WorkloadStatus::Running)[0]
        .workload_id
        .clone();
    c.nodes.get_mut("b").unwrap().node.allocatable_memory_bytes = 4 << 30;

    // a goes silent.
    c.nodes.get_mut("a").unwrap().last_seen = Instant::now() - Duration::from_secs(11);
    c.check_health();
    c.finish().unwrap();
    assert_eq!(c.nodes["a"].node.status, NodeStatus::Unhealthy);
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Lost);
    let starts = b.starts();
    assert_eq!(starts.len(), 1, "replacement dispatched to b");
    let new = starts[0].workload_id.clone();
    assert_eq!(
        c.workloads[&new].replaces_workload_id.as_deref(),
        Some(old.as_str())
    );
    run_all(&mut c, &b);

    // a comes back still running the old copy.
    let mut a2 = register_with(
        &mut c,
        "a",
        "general",
        TOKEN,
        vec![status(&old, WorkloadState::Running)],
    );
    let msgs = a2.take();
    assert!(
        matches!(msgs[0], pb::controller_message::Msg::RegisterAck(_)),
        "ack first"
    );
    assert_eq!(stops(&msgs), vec![old.clone()]);
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Stopping);
    heartbeat(&mut c, &a2, vec![]);
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Stopped);
    assert_eq!(
        c.workloads.values().filter(|w| w.is_live()).count(),
        1,
        "replicas exact"
    );
    drop(a);
}

/// FR-CON-03: if the replacement never got placed, re-adopt the lost copy.
#[test]
fn lost_copy_is_readopted_when_replacement_pending() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    a.starts();
    run_all(&mut c, &a);
    let old = by_status(&c, "web", WorkloadStatus::Running)[0]
        .workload_id
        .clone();

    c.nodes.get_mut("a").unwrap().last_seen = Instant::now() - Duration::from_secs(11);
    c.check_health();
    c.finish().unwrap();
    assert_eq!(
        by_status(&c, "web", WorkloadStatus::Pending).len(),
        1,
        "no node for the replacement"
    );

    let mut a2 = register_with(
        &mut c,
        "a",
        "general",
        TOKEN,
        vec![status(&old, WorkloadState::Running)],
    );
    assert!(stops(&a2.take()).is_empty());
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Running);
    assert!(
        by_status(&c, "web", WorkloadStatus::Pending).is_empty(),
        "pending replacement deleted"
    );
    assert_eq!(c.workloads.values().filter(|w| w.is_live()).count(), 1);
}

#[test]
fn orphans_are_left_alone_during_grace_then_stopped() {
    let mut c = Core::new(
        ControllerConfig {
            recovery_grace_period_seconds: 30,
            ..Default::default()
        },
        Db::open_in_memory().unwrap(),
        TOKEN.into(),
    )
    .unwrap();
    let mut a = register_with(
        &mut c,
        "a",
        "general",
        TOKEN,
        vec![status("ghost", WorkloadState::Running)],
    );
    assert!(stops(&a.take()).is_empty(), "no orphan stop during grace");
    c.grace_until = Instant::now();
    heartbeat(&mut c, &a, vec![status("ghost", WorkloadState::Running)]);
    assert_eq!(stops(&a.take()), vec!["ghost".to_string()]);
}

#[test]
fn grace_period_suppresses_unhealthy_marking() {
    let mut c = Core::new(
        ControllerConfig {
            recovery_grace_period_seconds: 30,
            ..Default::default()
        },
        Db::open_in_memory().unwrap(),
        TOKEN.into(),
    )
    .unwrap();
    let _a = register(&mut c, "a");
    c.nodes.get_mut("a").unwrap().last_seen = Instant::now() - Duration::from_secs(60);
    c.check_health();
    assert_eq!(c.nodes["a"].node.status, NodeStatus::Healthy);
}

/// FR-CON-07 / AT-09: one at a time, new before old, never below target.
#[test]
fn rolling_update_replaces_one_at_a_time() {
    let mut c = core();
    let mut agents: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|n| register(&mut c, n))
        .collect();
    apply(&mut c, &manifest("web", "nginx:1", 2, ""));
    for a in agents.iter_mut() {
        a.take();
    }
    for a in &agents {
        run_all(&mut c, a);
    }

    let out = apply(&mut c, &manifest("web", "nginx:2", 2, ""));
    assert_eq!((out.change, out.version), (ChangeKind::Replacing, 2));
    assert_eq!(c.services["web"].rollout_status, RolloutStatus::InProgress);

    let mut rounds = 0;
    loop {
        let running = by_status(&c, "web", WorkloadStatus::Running);
        assert!(running.len() >= 2, "never below target");
        let new_live = c
            .workloads
            .values()
            .filter(|w| {
                w.service_version == 2 && w.is_live() && w.status != WorkloadStatus::Running
            })
            .count();
        assert!(new_live <= 1, "max_parallel = 1");
        if running.iter().all(|w| w.service_version == 2) && running.len() == 2 {
            break;
        }
        for a in &agents {
            run_all(&mut c, a);
            // Stopped containers disappear from the next heartbeat.
            let gone: Vec<_> = by_status(&c, "web", WorkloadStatus::Stopping)
                .into_iter()
                .filter(|w| w.node_id.as_deref() == Some(&a.id))
                .collect();
            if !gone.is_empty() {
                run_all(&mut c, a);
            }
        }
        c.reconcile();
        c.finish().unwrap();
        rounds += 1;
        assert!(rounds < 10, "rollout did not converge");
    }
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(c.services["web"].rollout_status, RolloutStatus::None);
}

#[test]
fn failed_new_workload_halts_rollout() {
    let mut c = core();
    let mut agents: Vec<_> = ["a", "b"].iter().map(|n| register(&mut c, n)).collect();
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    for a in &agents {
        run_all(&mut c, a);
    }
    apply(&mut c, &manifest("web", "nginx:bad", 1, ""));
    let new = c
        .workloads
        .values()
        .find(|w| w.service_version == 2)
        .unwrap()
        .clone();
    let node = agents
        .iter()
        .position(|a| Some(&a.id) == new.node_id.as_ref())
        .unwrap();
    let mut st = status(&new.workload_id, WorkloadState::Failed);
    st.reason = "IMAGE_PULL_FAILED".into();
    heartbeat(&mut c, &agents[node], vec![st]);
    assert_eq!(c.services["web"].rollout_status, RolloutStatus::Halted);
    assert_eq!(
        by_status(&c, "web", WorkloadStatus::Running).len(),
        1,
        "old keeps running"
    );
    assert_eq!(
        by_status(&c, "web", WorkloadStatus::Running)[0].service_version,
        1
    );
    // Halted: no further replacement attempts.
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(
        c.workloads
            .values()
            .filter(|w| w.service_version == 2 && w.is_live())
            .count(),
        0
    );
    let _ = agents[0].take();
}

#[test]
fn drain_migrates_before_stopping() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    let mut b = register(&mut c, "b");
    c.nodes.get_mut("b").unwrap().node.draining = true;
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    run_all(&mut c, &a);
    let old = by_status(&c, "web", WorkloadStatus::Running)[0]
        .workload_id
        .clone();
    c.nodes.get_mut("b").unwrap().node.draining = false;
    a.take();

    c.set_draining_for_test("a", true);
    assert_eq!(b.starts().len(), 1, "replacement started on b first");
    assert_eq!(
        c.workloads[&old].status,
        WorkloadStatus::Running,
        "old not stopped yet"
    );
    run_all(&mut c, &b);
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(stops(&a.take()), vec![old.clone()]);
}

#[test]
fn undrain_cancels_inflight_migration() {
    let mut c = core();
    let a = register(&mut c, "a");
    let _b = register(&mut c, "b");
    c.nodes.get_mut("b").unwrap().node.draining = true;
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    run_all(&mut c, &a);
    c.nodes.get_mut("b").unwrap().node.draining = false;

    c.set_draining_for_test("a", true);
    assert_eq!(
        c.workloads.values().filter(|w| w.is_live()).count(),
        2,
        "replacement in flight"
    );
    c.set_draining_for_test("a", false);
    let live: Vec<_> = c.workloads.values().filter(|w| w.is_live()).collect();
    assert_eq!(live.len(), 1, "replacement cancelled, original kept");
    assert_eq!(live[0].node_id.as_deref(), Some("a"));
}

#[test]
fn delete_stops_everything_then_removes_service() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    apply(&mut c, &manifest("web", "nginx:1", 2, ""));
    a.take();
    run_all(&mut c, &a);
    c.handle(CoreMsg::Admin(AdminOp::Delete {
        service_id: "web".into(),
        actor: "t".into(),
        reply: oneshot::channel().0,
    }));
    c.finish().unwrap();
    assert_eq!(stops(&a.take()).len(), 2);
    assert_eq!(c.services["web"].status, ServiceStatus::Deleting);
    heartbeat(&mut c, &a, vec![]);
    assert!(!c.services.contains_key("web"));
    assert_eq!(c.db.count_rows("services"), 0);
    assert_eq!(c.db.count_rows("workloads"), 0);
}

#[test]
fn scale_down_prefers_pending() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    // Room for exactly two.
    c.nodes
        .get_mut("a")
        .unwrap()
        .node
        .allocatable_cpu_millicores = 1000;
    apply(&mut c, &manifest("web", "nginx:1", 3, ""));
    a.take();
    run_all(&mut c, &a);
    assert_eq!(by_status(&c, "web", WorkloadStatus::Pending).len(), 1);
    apply(&mut c, &manifest("web", "nginx:1", 2, ""));
    assert!(stops(&a.take()).is_empty(), "the pending one goes first");
    assert_eq!(by_status(&c, "web", WorkloadStatus::Running).len(), 2);
}

#[test]
fn start_timeout_fails_and_backs_off() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    let wid = a.starts()[0].workload_id.clone();
    c.assigned_at
        .insert(wid.clone(), Instant::now() - Duration::from_secs(301));
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(c.workloads[&wid].status, WorkloadStatus::Failed);
    assert_eq!(
        c.workloads[&wid].status_reason.as_deref(),
        Some("START_TIMEOUT")
    );
    assert_eq!(stops(&a.take()), vec![wid], "container cleaned up");
    assert!(
        c.replacement_blocked("web"),
        "5 s backoff before the replacement"
    );
    assert_eq!(c.workloads.values().filter(|w| w.is_live()).count(), 0);
}

#[test]
fn repeated_failures_degrade_service() {
    let mut c = core();
    let _a = register(&mut c, "a");
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    for _ in 0..5 {
        c.record_failure("web", 1);
    }
    assert_eq!(c.services["web"].status, ServiceStatus::Degraded);
    c.clear_failures("web");
    assert_eq!(c.services["web"].status, ServiceStatus::Active);
}

#[test]
fn state_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.db");
    let wid = {
        let mut c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
        let mut a = register(&mut c, "a");
        apply(&mut c, &manifest("web", "nginx:1", 1, ""));
        let wid = a.starts()[0].workload_id.clone();
        run_all(&mut c, &a);
        wid
    };
    let c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
    assert_eq!(c.services["web"].target_replicas, 1);
    assert_eq!(c.workloads[&wid].status, WorkloadStatus::Running);
    assert_eq!(c.nodes["a"].node.status, NodeStatus::Healthy);
}

#[test]
fn rejected_start_is_rescheduled() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    let s = a.starts().remove(0);
    let res = pb::CommandResult {
        command_id: s.command_id,
        workload_id: s.workload_id.clone(),
        accepted: false,
        error: "RUNTIME_UNAVAILABLE".into(),
    };
    c.handle(CoreMsg::AgentMsg {
        node_id: "a".into(),
        conn_id: a.conn,
        msg: pb::agent_message::Msg::CommandResult(res),
    });
    c.finish().unwrap();
    // Unbound, then immediately re-placed (only one node) and re-sent.
    assert_eq!(c.workloads[&s.workload_id].status, WorkloadStatus::Assigned);
    assert_eq!(a.starts().len(), 1);
}

#[test]
fn autoscaler_scales_up_after_sustained_load() {
    let mut c = core();
    let a = register(&mut c, "a");
    let auto = "[autoscale]\nmin_replicas = 1\nmax_replicas = 4\ntarget_cpu_percent = 50\n";
    apply(&mut c, &manifest("web", "nginx:1", 1, auto));
    run_all(&mut c, &a);
    let wid = by_status(&c, "web", WorkloadStatus::Running)[0]
        .workload_id
        .clone();
    // 450m of a 500m limit = 90 % against a 50 % target.
    c.cpu_samples
        .insert(wid, [(Instant::now(), 450)].into_iter().collect());
    assert!((c.service_utilisation("web").unwrap() - 90.0).abs() < 0.01);

    c.autoscale();
    assert_eq!(
        c.services["web"].target_replicas, 1,
        "needs 2 minutes above the line"
    );
    c.svc_rt.get_mut("web").unwrap().above_since = Some(Instant::now() - Duration::from_secs(121));
    c.autoscale();
    c.finish().unwrap();
    assert_eq!(c.services["web"].target_replicas, 2, "ceil(1 × 90 / 50)");
    assert_eq!(c.db.count_rows("scaling_events"), 1);

    // Cooldown: no second action.
    c.svc_rt.get_mut("web").unwrap().above_since = Some(Instant::now() - Duration::from_secs(121));
    c.autoscale();
    assert_eq!(c.services["web"].target_replicas, 2);
}

impl Core {
    fn scale_service_for_test(&mut self, id: &str, n: u32) {
        let (tx, _rx) = oneshot::channel();
        self.handle(CoreMsg::Admin(AdminOp::Scale {
            service_id: id.into(),
            replicas: n,
            actor: "t".into(),
            reply: tx,
        }));
        self.finish().unwrap();
    }

    fn remove_node_for_test(&mut self, node: &str) -> Result<u32, ValkvorkError> {
        let (tx, mut rx) = oneshot::channel();
        self.handle(CoreMsg::Admin(AdminOp::RemoveNode {
            node_id: node.into(),
            actor: "t".into(),
            reply: tx,
        }));
        self.finish().unwrap();
        rx.try_recv().unwrap()
    }

    fn set_draining_for_test(&mut self, node: &str, draining: bool) {
        let (tx, _rx) = oneshot::channel();
        self.handle(CoreMsg::Admin(AdminOp::SetDraining {
            node_id: node.into(),
            draining,
            actor: "t".into(),
            reply: tx,
        }));
        self.finish().unwrap();
    }
}

#[test]
fn metrics_expose_the_nfr07_set() {
    let mut c = core();
    let a = register(&mut c, "a");
    apply(
        &mut c,
        &manifest(
            "web",
            "nginx:1",
            2,
            "[constraints]\nrequired_class = \"gpu\"\n",
        ),
    );
    apply(&mut c, &manifest("api", "nginx:1", 1, ""));
    run_all(&mut c, &a);
    let text = c.render_metrics();
    for name in [
        "valkvork_nodes{status=\"HEALTHY\",class=\"general\"} 1",
        "valkvork_workloads{status=\"RUNNING\"} 1",
        "valkvork_pending_unplaced_workloads{class=\"gpu\"} 2",
        "valkvork_pending_unplaced_workloads{class=\"general\"} 0",
        "valkvork_allocated_ratio{class=\"general\",resource=\"cpu\"} 0.25",
        "valkvork_scaling_actions_total",
        "valkvork_schedule_duration_seconds_count",
        "valkvork_schedule_duration_seconds_bucket{le=\"+Inf\"}",
        "valkvork_agent_registrations_total 1",
        "valkvork_controller_recovery_grace 0",
    ] {
        assert!(text.contains(name), "missing {name} in:\n{text}");
    }
    // Every sample line belongs to a declared metric family.
    for l in text.lines().filter(|l| !l.starts_with('#')) {
        let family = l.split(['{', ' ']).next().unwrap();
        let base = family
            .trim_end_matches("_bucket")
            .trim_end_matches("_sum")
            .trim_end_matches("_count");
        assert!(
            text.contains(&format!("# TYPE {base} "))
                || text.contains(&format!("# TYPE {family} ")),
            "{l}"
        );
    }
}

#[test]
fn metric_labels_are_escaped() {
    let mut o = String::new();
    super::observe::line(&mut o, "m", &[("a", "x\"y\\z\n")], 1.0);
    assert_eq!(o, "m{a=\"x\\\"y\\\\z\\n\"} 1\n");
}

#[test]
fn chart_series_keep_sixty_minutes() {
    let mut c = core();
    let _a = register(&mut c, "a");
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    for _ in 0..65 {
        c.sample_series();
    }
    assert_eq!(c.service_series("web").len(), 60);
    let o = c.overview();
    assert_eq!(o.classes[0].series.len(), 60);
    assert_eq!(o.classes[0].class, "general");
}

#[test]
fn removing_a_dead_node_stops_its_lost_workloads() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.db");
    let (old, new) = {
        let mut c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
        let mut a = register(&mut c, "a");
        let mut b = register(&mut c, "b");
        c.nodes.get_mut("b").unwrap().node.allocatable_memory_bytes = 1 << 20;
        apply(&mut c, &manifest("web", "nginx:1", 1, ""));
        let old = a.starts()[0].workload_id.clone();
        run_all(&mut c, &a);
        c.nodes.get_mut("b").unwrap().node.allocatable_memory_bytes = 4 << 30;

        c.nodes.get_mut("a").unwrap().last_seen = Instant::now() - Duration::from_secs(11);
        c.check_health();
        c.finish().unwrap();
        let new = b.starts()[0].workload_id.clone();
        run_all(&mut c, &b);
        assert_eq!(c.workloads[&old].status, WorkloadStatus::Lost);

        assert_eq!(c.remove_node_for_test("a").unwrap(), 1);
        assert!(!c.nodes.contains_key("a"));
        let w = &c.workloads[&old];
        assert_eq!(w.status, WorkloadStatus::Stopped);
        assert_eq!(w.status_reason.as_deref(), Some("NODE_REMOVED"));
        assert_eq!(w.node_id, None);
        assert_eq!(c.workloads[&new].status, WorkloadStatus::Running);
        assert!(c.events.is_empty(), "audit event committed");
        drop(a);
        (old, new)
    };

    // Durable: the node row is gone and the history row lost its node.
    let mut c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
    assert!(!c.nodes.contains_key("a"));
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Stopped);
    assert_eq!(c.workloads[&old].node_id, None);
    assert_eq!(c.workloads[&new].status, WorkloadStatus::Running);

    // The VM comes back after all: it joins as a new node and its stale
    // copy is stopped.
    let mut a2 = register_with(
        &mut c,
        "a",
        "general",
        TOKEN,
        vec![status(&old, WorkloadState::Running)],
    );
    assert_eq!(stops(&a2.take()), vec![old.clone()]);
    assert_eq!(c.nodes["a"].node.status, NodeStatus::Healthy);
}

#[test]
fn removing_a_healthy_node_is_refused() {
    let mut c = core();
    let _a = register(&mut c, "a");
    let err = c.remove_node_for_test("a").unwrap_err();
    assert!(matches!(err, ValkvorkError::FailedPrecondition(_)), "{err}");
    assert!(c.nodes.contains_key("a"));
    assert!(matches!(
        c.remove_node_for_test("missing"),
        Err(ValkvorkError::NotFound(_))
    ));
}

// ----------------------------------------------------------------------
// Single-writer volumes: stop-first updates and drains
// ----------------------------------------------------------------------

const PGDATA: &str = "[[volumes]]\ntype = \"host\"\nsource = \"pgdata\"\ntarget = \"/data\"\n";

fn register_pg(c: &mut Core, id: &str) -> Agent {
    let mut a = register_full(c, id, "general", TOKEN, vec![], vec!["pgdata".into()]);
    a.take();
    a
}

/// Report the agent's containers: RUNNING for live ones, none for stopping
/// ones (their containers are gone).
fn report(c: &mut Core, a: &Agent) {
    let on_node: Vec<_> = c
        .workloads
        .values()
        .filter(|w| {
            w.node_id.as_deref() == Some(&a.id)
                && matches!(w.status, WorkloadStatus::Assigned | WorkloadStatus::Running)
        })
        .map(|w| status(&w.workload_id, WorkloadState::Running))
        .collect();
    heartbeat(c, a, on_node);
    for w in c.workloads.values_mut() {
        if w.status == WorkloadStatus::Running && w.started_at.is_some() {
            w.started_at = Some(now_ms() - 60_000);
        }
    }
}

#[test]
fn single_writer_rolling_update_stops_old_before_starting_new() {
    let mut c = core();
    let mut a = register_pg(&mut c, "a");
    apply(&mut c, &manifest("pg", "postgres:16", 1, PGDATA));
    let old = a.starts()[0].workload_id.clone();
    report(&mut c, &a);

    let plan = c
        .apply(&manifest("pg", "postgres:17", 1, PGDATA), true, "test")
        .unwrap();
    assert_eq!(
        (plan.to_place, plan.placeable),
        (1, 1),
        "old one is stopped first"
    );
    let out = apply(&mut c, &manifest("pg", "postgres:17", 1, PGDATA));
    assert_eq!(out.change, ChangeKind::Replacing);
    // Old first: a stop goes out, no start, and the replacement waits.
    let msgs = a.take();
    assert_eq!(stops(&msgs), vec![old.clone()]);
    assert!(!msgs
        .iter()
        .any(|m| matches!(m, pb::controller_message::Msg::StartWorkload(_))));
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Stopping);
    assert_eq!(
        c.workloads[&old].status_reason.as_deref(),
        Some("ROLLED_OUT")
    );
    let new = by_status(&c, "pg", WorkloadStatus::Pending);
    assert_eq!(new.len(), 1);
    assert_eq!(new[0].replaces_workload_id.as_deref(), Some(old.as_str()));
    assert!(new[0]
        .status_reason
        .as_deref()
        .unwrap()
        .contains("single-writer host volume pgdata in use"));
    assert_eq!(c.services["pg"].rollout_status, RolloutStatus::InProgress);

    // The old container is gone: the replacement starts on the same node.
    report(&mut c, &a);
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Stopped);
    let starts = a.starts();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].workload_id, new[0].workload_id);
    assert!(starts[0].image.ends_with("postgres:17"));
    assert_eq!(c.services["pg"].rollout_status, RolloutStatus::InProgress);

    report(&mut c, &a);
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(c.services["pg"].rollout_status, RolloutStatus::None);
    assert_eq!(c.workloads.values().filter(|w| w.is_live()).count(), 1);
}

#[test]
fn single_writer_drain_keeps_workload_when_it_cannot_move() {
    let mut c = core();
    let mut a = register_pg(&mut c, "a");
    let _b = register(&mut c, "b"); // no pgdata
    apply(&mut c, &manifest("pg", "postgres:16", 1, PGDATA));
    let old = a.starts()[0].workload_id.clone();
    report(&mut c, &a);

    c.set_draining_for_test("a", true);
    c.reconcile();
    c.finish().unwrap();
    assert!(
        stops(&a.take()).is_empty(),
        "never stopped with nowhere to go"
    );
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Running);
    assert_eq!(c.workloads.values().filter(|w| w.is_live()).count(), 1);
    let blocked = c.db_events_for_test(&old);
    assert_eq!(blocked, 1, "reported once, not every pass");
}

#[test]
fn single_writer_drain_moves_when_another_node_has_the_volume() {
    let mut c = core();
    let mut a = register_pg(&mut c, "a");
    let mut b = register_pg(&mut c, "b");
    c.nodes.get_mut("b").unwrap().node.allocatable_memory_bytes = 1 << 20;
    apply(&mut c, &manifest("pg", "postgres:16", 1, PGDATA));
    let old = a.starts()[0].workload_id.clone();
    report(&mut c, &a);
    c.nodes.get_mut("b").unwrap().node.allocatable_memory_bytes = 4 << 30;

    c.set_draining_for_test("a", true);
    assert_eq!(stops(&a.take()), vec![old.clone()]);
    assert_eq!(c.workloads[&old].status_reason.as_deref(), Some("DRAINED"));
    // b's pgdata is a different directory, so the replacement need not wait.
    let starts = b.starts();
    assert_eq!(starts.len(), 1);
    report(&mut c, &b);
    report(&mut c, &a);
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Stopped);
    assert_eq!(c.workloads.values().filter(|w| w.is_live()).count(), 1);
}

#[test]
fn single_writer_volume_is_not_shared_by_replicas() {
    let mut c = core();
    let mut a = register_pg(&mut c, "a");
    apply(&mut c, &manifest("pg", "postgres:16", 2, PGDATA));
    assert_eq!(a.starts().len(), 1);
    let pending = by_status(&c, "pg", WorkloadStatus::Pending);
    assert_eq!(pending.len(), 1);
    assert!(pending[0]
        .status_reason
        .as_deref()
        .unwrap()
        .contains("pgdata in use"));

    // Declared shared: both replicas run.
    let shared = format!("{PGDATA}single_writer = false\n");
    apply(&mut c, &manifest("pg", "postgres:16", 2, &shared));
    report(&mut c, &a);
    report(&mut c, &a);
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(by_status(&c, "pg", WorkloadStatus::Running).len(), 2);
}

impl Core {
    /// Committed cluster events about one subject.
    fn db_events_for_test(&self, subject: &str) -> usize {
        self.db.count_events_for_test(subject)
    }
}

/// With a health check, a rolling update keeps the old workload until the new
/// one has passed its check for min_healthy_time, not just started.
#[test]
fn rollout_waits_for_the_health_check() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    let mut b = register(&mut c, "b");
    let extra = "[[ports]]\nname = \"http\"\ncontainer_port = 80\nhost_port = 8080\n\n\
                 [check]\ntype = \"http\"\nport = \"http\"\npath = \"/healthz\"\n";
    apply(&mut c, &manifest("web", "nginx:1", 1, extra));
    a.take();
    b.take();
    run_all(&mut c, &a);
    run_all(&mut c, &b);
    let old = by_status(&c, "web", WorkloadStatus::Running)[0]
        .workload_id
        .clone();

    apply(&mut c, &manifest("web", "nginx:2", 1, extra));
    let starts: Vec<_> = a.starts().into_iter().chain(b.starts()).collect();
    assert_eq!(starts.len(), 1);
    let check = starts[0]
        .check
        .as_ref()
        .expect("the start carries the check");
    assert_eq!(
        (
            check.r#type.as_str(),
            check.port_name.as_str(),
            check.path.as_str()
        ),
        ("http", "http", "/healthz")
    );
    let new = starts[0].workload_id.clone();
    // host_port 8080 is static, so the new workload is on the other node.
    let agent = if c.workloads[&new].node_id.as_deref() == Some("a") {
        &a
    } else {
        &b
    };

    let mut st = status(&new, WorkloadState::Running);
    st.health = pb::HealthState::Starting as i32;
    heartbeat(&mut c, agent, vec![st.clone()]);
    c.workloads.get_mut(&new).unwrap().started_at = Some(now_ms() - 60_000);
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(
        c.workloads[&old].status,
        WorkloadStatus::Running,
        "running but not yet healthy"
    );
    assert_eq!(c.workloads[&new].health, crate::model::Health::Starting);

    st.health = pb::HealthState::Healthy as i32;
    heartbeat(&mut c, agent, vec![st]);
    assert!(c.workloads[&new].healthy_since.is_some());
    c.workloads.get_mut(&new).unwrap().healthy_since = Some(now_ms() - 60_000);
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(
        c.workloads[&old].status,
        WorkloadStatus::Stopping,
        "healthy long enough"
    );
}

/// A workload using secrets is never placed on an agent that does not
/// support them; it waits with a reason, and plain services still run there.
#[test]
fn features_need_an_agent_that_supports_them() {
    let mut c = core();
    let mut old = register(&mut c, "old-1");
    apply(
        &mut c,
        &manifest("pg", "postgres:16", 1, "[secrets]\nPW = \"ssm:/x\"\n"),
    );
    apply(&mut c, &manifest("plain", "nginx:1", 1, ""));
    let pending = by_status(&c, "pg", WorkloadStatus::Pending);
    assert_eq!(pending.len(), 1, "not placed on the old agent");
    let reason = pending[0].status_reason.clone().unwrap_or_default();
    assert!(reason.contains("agent lacks secrets"), "{reason}");
    assert_eq!(by_status(&c, "plain", WorkloadStatus::Assigned).len(), 1);
    old.take();

    // A current agent joins: the workload goes there.
    // (register_with keeps the messages register() would drain.)
    let mut new = register_with(&mut c, "new-1", "general", TOKEN, vec![]);
    c.reconcile();
    c.finish().unwrap();
    let starts = new.starts();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].service_id, "pg");
}

fn batch_manifest(id: &str, replicas: u32) -> String {
    format!(
        "[service]\nid = \"{id}\"\ntype = \"batch\"\nimage = \"postgres:16\"\nreplicas = {replicas}\n\n[resources]\ncpu = 0.1\nmemory = \"64MiB\"\n"
    )
}

/// A batch workload that exits 0 is COMPLETED and never replaced. Applying
/// the same manifest again while it runs changes nothing; after it finished,
/// it runs again as a new version.
#[test]
fn batch_completes_once_and_reruns_on_apply() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    apply(&mut c, &batch_manifest("init", 1));
    let starts = a.starts();
    assert_eq!(starts.len(), 1);
    assert!(starts[0].batch, "the agent is told it is a batch workload");
    let wid = starts[0].workload_id.clone();

    // Re-applying mid-run: unchanged.
    let again = apply(&mut c, &batch_manifest("init", 1));
    assert_eq!(again.change, ChangeKind::Unchanged);

    // It finishes without ever being reported RUNNING (a fast job).
    heartbeat(&mut c, &a, vec![status(&wid, WorkloadState::Completed)]);
    assert_eq!(c.workloads[&wid].status, WorkloadStatus::Completed);
    assert!(stops(&a.take()).contains(&wid), "its container is removed");
    c.reconcile();
    c.finish().unwrap();
    assert!(a.starts().is_empty(), "a completed run is not replaced");
    heartbeat(&mut c, &a, vec![]);
    assert_eq!(c.workloads[&wid].status, WorkloadStatus::Completed);

    // Applying it again now runs it again.
    let rerun = apply(&mut c, &batch_manifest("init", 1));
    assert_eq!((rerun.change, rerun.version), (ChangeKind::Rerun, 2));
    let starts = a.starts();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].service_version, 2);
}

/// A failed batch workload is replaced under the failure backoff; a new
/// version supersedes a run still in progress.
#[test]
fn failed_batch_is_retried_and_new_version_supersedes() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    apply(&mut c, &batch_manifest("init", 1));
    let first = a.starts()[0].workload_id.clone();
    heartbeat(&mut c, &a, vec![status(&first, WorkloadState::Failed)]);
    assert_eq!(c.workloads[&first].status, WorkloadStatus::Failed);
    a.take();
    // Past the backoff, a new run is created.
    c.svc_rt.get_mut("init").unwrap().last_failure =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
    c.reconcile();
    c.finish().unwrap();
    let second = a.starts();
    assert_eq!(second.len(), 1);
    let second = second[0].workload_id.clone();
    assert_ne!(second, first);
    heartbeat(&mut c, &a, vec![status(&second, WorkloadState::Running)]);

    // A changed manifest while it runs: the old run is stopped, a new one starts.
    let changed = batch_manifest("init", 1).replace("postgres:16", "postgres:17");
    let out = apply(&mut c, &changed);
    assert_eq!(out.change, ChangeKind::Replacing);
    let msgs = a.take();
    assert!(stops(&msgs).contains(&second));
    assert_eq!(
        c.workloads[&second].status_reason.as_deref(),
        Some("SUPERSEDED")
    );
    let new: Vec<_> = msgs
        .into_iter()
        .filter_map(|m| match m {
            pb::controller_message::Msg::StartWorkload(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!((new.len(), new[0].service_version), (1, 2));
}

/// A database from before COMPLETED existed is migrated with its workloads.
#[test]
fn migration_adds_completed_status() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.db");
    let wid = {
        let mut c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
        let mut a = register(&mut c, "a");
        apply(&mut c, &batch_manifest("init", 1));
        let wid = a.starts()[0].workload_id.clone();
        heartbeat(&mut c, &a, vec![status(&wid, WorkloadState::Completed)]);
        wid
    };
    let c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
    assert_eq!(c.workloads[&wid].status, WorkloadStatus::Completed);
}

/// A batch service shows where its run is, not ACTIVE: RUNNING, RETRYING
/// after a failure, then COMPLETED. A plain service still shows ACTIVE.
#[test]
fn batch_service_status_follows_its_run() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    apply(&mut c, &batch_manifest("init", 1));
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    let shown = |c: &Core, id: &str| c.display_status(&c.services[id]);
    assert_eq!(shown(&c, "web"), "ACTIVE");
    assert_eq!(shown(&c, "init"), "RUNNING");

    let first = a
        .starts()
        .into_iter()
        .find(|s| s.service_id == "init")
        .unwrap()
        .workload_id;
    heartbeat(&mut c, &a, vec![status(&first, WorkloadState::Failed)]);
    assert_eq!(
        shown(&c, "init"),
        "RETRYING",
        "failed; the next run is backing off"
    );

    c.svc_rt.get_mut("init").unwrap().last_failure =
        Some(std::time::Instant::now() - std::time::Duration::from_secs(60));
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(shown(&c, "init"), "RUNNING");
    let second = a
        .starts()
        .into_iter()
        .find(|s| s.service_id == "init")
        .unwrap()
        .workload_id;
    heartbeat(&mut c, &a, vec![status(&second, WorkloadState::Completed)]);
    assert_eq!(shown(&c, "init"), "COMPLETED");
}

/// A rolling update whose new workload can only go where the old one is (a
/// static host port on the only node of its class) stops the old one first
/// instead of waiting for ever.
#[test]
fn rolling_update_with_static_port_on_one_node_stops_first() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    let extra = "[[ports]]\nname = \"http\"\ncontainer_port = 80\nhost_port = 3100\n";
    apply(&mut c, &manifest("portal", "img:1", 1, extra));
    a.take();
    run_all(&mut c, &a);
    let old = by_status(&c, "portal", WorkloadStatus::Running)[0]
        .workload_id
        .clone();

    apply(&mut c, &manifest("portal", "img:2", 1, extra));
    c.reconcile();
    c.finish().unwrap();
    let msgs = a.take();
    assert!(
        stops(&msgs).contains(&old),
        "the old workload is stopped first"
    );
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Stopping);
    // Once its container is gone the port is free and the new one is placed.
    heartbeat(&mut c, &a, vec![]);
    assert_eq!(c.workloads[&old].status, WorkloadStatus::Stopped);
    let starts = a.starts();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0].image, "img:2");
}

/// With a second node free, the rolling update still starts the new
/// workload first.
#[test]
fn rolling_update_with_room_elsewhere_starts_new_first() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    let mut b = register(&mut c, "b");
    let extra = "[[ports]]\nname = \"http\"\ncontainer_port = 80\nhost_port = 3100\n";
    apply(&mut c, &manifest("portal", "img:1", 1, extra));
    a.take();
    b.take();
    run_all(&mut c, &a);
    run_all(&mut c, &b);
    let old = by_status(&c, "portal", WorkloadStatus::Running)[0]
        .workload_id
        .clone();
    apply(&mut c, &manifest("portal", "img:2", 1, extra));
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(
        c.workloads[&old].status,
        WorkloadStatus::Running,
        "kept until the new one is healthy"
    );
}

fn endpoint_msgs(a: &mut Agent) -> Vec<BTreeMap<String, Vec<String>>> {
    a.take()
        .into_iter()
        .filter_map(|m| match m {
            pb::controller_message::Msg::Endpoints(e) => Some(
                e.services
                    .into_iter()
                    .map(|s| (s.service_id, s.addresses))
                    .collect(),
            ),
            _ => None,
        })
        .collect()
}

fn set_of(pairs: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.iter().map(|s| s.to_string()).collect()))
        .collect()
}

/// Service discovery: agents get each service's healthy node addresses,
/// after their RegisterAck, again only when the set changes, and agents
/// without the feature get nothing.
#[test]
fn endpoints_follow_healthy_workloads() {
    let mut c = core();
    let mut a = register_with(&mut c, "a", "general", TOKEN, vec![]);
    let first = a.take();
    assert!(matches!(
        first.as_slice(),
        [
            pb::controller_message::Msg::RegisterAck(_),
            pb::controller_message::Msg::Endpoints(_)
        ]
    ));
    let mut b = register(&mut c, "b");
    let mut old = register(&mut c, "old1");
    c.nodes.get_mut("b").unwrap().node.ip_address = "10.0.0.2".into();
    endpoint_msgs(&mut b);

    let checked = "[[ports]]\nname = \"http\"\ncontainer_port = 80\nhost_port = 8080\n\n\
                   [check]\ntype = \"http\"\nport = \"http\"\n";
    apply(&mut c, &manifest("web", "nginx:1", 2, checked));
    apply(
        &mut c,
        &manifest("job", "busybox:1", 1, "")
            .replace("replicas = 1", "replicas = 1\ntype = \"batch\""),
    );
    // Listed with no addresses until healthy; the batch job not at all.
    assert_eq!(endpoint_msgs(&mut a), [set_of(&[("web", &[])])]);
    // old1 lacks the health_checks feature, so "web" runs on a and b.
    for agent in [&a, &b] {
        run_all(&mut c, agent);
    }
    assert!(
        endpoint_msgs(&mut a).is_empty(),
        "running but not yet healthy"
    );

    let on = |c: &Core, node: &str| {
        c.workloads
            .values()
            .find(|w| w.service_id == "web" && w.node_id.as_deref() == Some(node))
            .unwrap()
            .workload_id
            .clone()
    };
    let healthy = |wid: String| {
        let mut st = status(&wid, WorkloadState::Running);
        st.health = pb::HealthState::Healthy as i32;
        st
    };
    let (wa, wb) = (on(&c, "a"), on(&c, "b"));
    heartbeat(&mut c, &a, vec![healthy(wa.clone())]);
    assert_eq!(endpoint_msgs(&mut a), [set_of(&[("web", &["10.0.0.1"])])]);
    heartbeat(&mut c, &b, vec![healthy(wb.clone())]);
    let both = set_of(&[("web", &["10.0.0.1", "10.0.0.2"])]);
    assert_eq!(endpoint_msgs(&mut a), std::slice::from_ref(&both));
    assert_eq!(
        endpoint_msgs(&mut b).last(),
        Some(&both),
        "b got every change too"
    );
    // Nothing changed: nothing sent.
    heartbeat(&mut c, &a, vec![healthy(wa.clone())]);
    assert!(endpoint_msgs(&mut a).is_empty());
    assert!(
        endpoint_msgs(&mut old).is_empty(),
        "no feature, no Endpoints"
    );

    // An unhealthy workload, or one on an unhealthy node, drops out.
    let mut st = status(&wa, WorkloadState::Running);
    st.health = pb::HealthState::Unhealthy as i32;
    heartbeat(&mut c, &a, vec![st]);
    assert_eq!(endpoint_msgs(&mut b), [set_of(&[("web", &["10.0.0.2"])])]);
    c.nodes.get_mut("b").unwrap().node.status = NodeStatus::Unhealthy;
    c.finish().unwrap();
    assert_eq!(endpoint_msgs(&mut a).last(), Some(&set_of(&[("web", &[])])));

    // A service without a check counts once RUNNING. A reconnecting agent
    // gets the current set after its ack.
    apply(&mut c, &manifest("api", "api:1", 1, ""));
    let api_node = c
        .workloads
        .values()
        .find(|w| w.service_id == "api")
        .and_then(|w| w.node_id.clone())
        .unwrap();
    let agent = if api_node == "a" { &a } else { &old };
    run_all(&mut c, agent);
    let mut a2 = register_with(&mut c, "a", "general", TOKEN, vec![]);
    let msgs = endpoint_msgs(&mut a2);
    let last = msgs.last().unwrap();
    assert_eq!(last["api"], ["10.0.0.1"]);
    assert!(last.contains_key("web") && !last.contains_key("job"));
}

/// During the recovery grace period no set is sent: health is not reported
/// yet, and agents keep their last set instead of an empty one.
#[test]
fn no_endpoints_during_grace() {
    let mut c = Core::new(
        ControllerConfig {
            recovery_grace_period_seconds: 60,
            ..Default::default()
        },
        Db::open_in_memory().unwrap(),
        TOKEN.into(),
    )
    .unwrap();
    let mut a = register_with(&mut c, "a", "general", TOKEN, vec![]);
    assert!(endpoint_msgs(&mut a).is_empty());
    // Once the grace period is over, the agent that registered gets it.
    c.grace_until = Instant::now();
    c.finish().unwrap();
    assert_eq!(endpoint_msgs(&mut a).len(), 1);
}

// ============================================================================
// Per-node client certificates (FR-SEC-02)
// ============================================================================

mod node_certificates {
    use super::*;
    use valkvork_common::config::NodeCertificateMode;
    use valkvork_common::node_cert::{new_key_and_csr, parse_pem};

    fn core_with(mode: NodeCertificateMode) -> Core {
        let mut cfg = cfg();
        cfg.node_certificates.mode = mode;
        let mut c = Core::new(cfg, Db::open_in_memory().unwrap(), TOKEN.into()).unwrap();
        c.enable_node_certificates().unwrap();
        c
    }

    /// Register with an optional client certificate; returns the agent and
    /// its RegisterAck.
    fn connect(
        c: &mut Core,
        id: &str,
        token: &str,
        cert: Option<CertInfo>,
    ) -> (Agent, pb::RegisterAck) {
        let (tx, rx) = mpsc::channel(1024);
        let conn = CONN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let register = pb::Register {
            node_id: id.into(),
            join_token: token.into(),
            hostname: format!("host-{id}"),
            ip_address: "10.0.0.1".into(),
            node_class: "general".into(),
            agent_version: "0.1.0".into(),
            allocatable_cpu_millicores: 2000,
            allocatable_memory_bytes: 4 << 30,
            runtime: "docker/27.3.1".into(),
            features: features_for(id),
            ..Default::default()
        };
        c.handle(CoreMsg::AgentConnected {
            register,
            conn_id: conn,
            tx,
            client_cert: cert,
        });
        c.finish().unwrap();
        let mut a = Agent {
            id: id.into(),
            conn,
            rx,
        };
        let ack = match a.take().into_iter().next() {
            Some(pb::controller_message::Msg::RegisterAck(ack)) => ack,
            other => panic!("expected RegisterAck, got {other:?}"),
        };
        (a, ack)
    }

    fn request_cert(c: &mut Core, a: &mut Agent) -> pb::NodeCertificate {
        let (_key, csr) = new_key_and_csr(&a.id).unwrap();
        c.handle(CoreMsg::AgentMsg {
            node_id: a.id.clone(),
            conn_id: a.conn,
            msg: pb::agent_message::Msg::CertificateRequest(pb::CertificateRequest {
                csr_pem: csr,
            }),
        });
        c.finish().unwrap();
        a.take()
            .into_iter()
            .find_map(|m| match m {
                pb::controller_message::Msg::NodeCertificate(n) => Some(n),
                _ => None,
            })
            .expect("a NodeCertificate answer")
    }

    fn enrol(c: &mut Core, id: &str) -> CertInfo {
        let (mut a, ack) = connect(c, id, TOKEN, None);
        assert!(ack.accepted && ack.issues_certificates);
        let n = request_cert(c, &mut a);
        assert!(n.error.is_empty(), "{}", n.error);
        parse_pem(&n.certificate_pem).unwrap()
    }

    #[test]
    fn issue_mode_enrols_with_the_token_and_accepts_the_certificate() {
        let mut c = core_with(NodeCertificateMode::Issue);
        let cert = enrol(&mut c, "a");
        assert_eq!(cert.common_name, "a");
        assert_eq!(c.db.load_node_certs().unwrap()["a"].serial, cert.serial);

        // The certificate alone is enough: no token.
        let (_a, ack) = connect(&mut c, "a", "", Some(cert.clone()));
        assert!(ack.accepted);
        // The token alone still works in issue mode.
        let (_a, ack) = connect(&mut c, "a", TOKEN, None);
        assert!(ack.accepted);
        // Another node's certificate is not this node's.
        let (_b, ack) = connect(&mut c, "b", "", Some(cert));
        assert!(!ack.accepted);
    }

    #[test]
    fn require_mode_needs_the_certificate_once_one_was_issued() {
        let mut c = core_with(NodeCertificateMode::Require);
        let first = enrol(&mut c, "a");
        let (_a, ack) = connect(&mut c, "a", TOKEN, None);
        assert!(
            !ack.accepted,
            "the token no longer stands in for the certificate"
        );
        assert!(ack.reject_reason.contains("certificate"));
        let (mut a, ack) = connect(&mut c, "a", "", Some(first.clone()));
        assert!(ack.accepted);

        // Renewal: the new and the previous serial work, an older one not.
        let second = parse_pem(&request_cert(&mut c, &mut a).certificate_pem).unwrap();
        assert!(connect(&mut c, "a", "", Some(second.clone())).1.accepted);
        assert!(connect(&mut c, "a", "", Some(first.clone())).1.accepted);
        let (mut a, _) = connect(&mut c, "a", "", Some(second.clone()));
        let _third = request_cert(&mut c, &mut a);
        assert!(!connect(&mut c, "a", "", Some(first)).1.accepted);
        assert!(connect(&mut c, "a", "", Some(second)).1.accepted);
    }

    #[test]
    fn removing_a_node_revokes_its_certificate() {
        let mut c = core_with(NodeCertificateMode::Require);
        let cert = enrol(&mut c, "a");
        c.nodes.get_mut("a").unwrap().last_seen = Instant::now() - Duration::from_secs(11);
        c.check_health();
        c.finish().unwrap();
        c.remove_node_for_test("a").unwrap();
        assert!(c.db.load_node_certs().unwrap().is_empty());

        let (_a, ack) = connect(&mut c, "a", "", Some(cert));
        assert!(!ack.accepted, "a removed node's certificate is refused");
        // It can enrol again as a new node with the join token.
        assert!(connect(&mut c, "a", TOKEN, None).1.accepted);
    }

    #[test]
    fn off_mode_issues_nothing() {
        let mut c = core_with(NodeCertificateMode::Off);
        let (mut a, ack) = connect(&mut c, "a", TOKEN, None);
        assert!(ack.accepted && !ack.issues_certificates);
        assert!(!request_cert(&mut c, &mut a).error.is_empty());
    }

    #[test]
    fn the_node_ca_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.db");
        let mut c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
        let ca = c.enable_node_certificates().unwrap();
        let cert = enrol(&mut c, "a");
        drop(c);
        let mut c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
        assert_eq!(c.enable_node_certificates().unwrap(), ca);
        assert!(connect(&mut c, "a", "", Some(cert)).1.accepted);
    }
}

/// An accepted stop is not sent again while the container takes its kill
/// timeout to go, by reconcile or by heartbeats that still report it; only
/// once it outlasts the kill timeout plus STOP_GRACE, or the agent
/// re-registers.
#[test]
fn accepted_stop_is_not_resent_while_the_container_stops() {
    let mut c = core();
    let mut a = register(&mut c, "a");
    apply(&mut c, &manifest("web", "nginx:1", 1, ""));
    a.take();
    run_all(&mut c, &a);
    let wid = c.workloads.keys().next().unwrap().clone();
    c.scale_service_for_test("web", 0);
    let sent: Vec<_> = a
        .take()
        .into_iter()
        .filter_map(|m| match m {
            pb::controller_message::Msg::StopWorkload(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(sent.len(), 1);
    c.handle(CoreMsg::AgentMsg {
        node_id: a.id.clone(),
        conn_id: a.conn,
        msg: pb::agent_message::Msg::CommandResult(pb::CommandResult {
            command_id: sent[0].command_id.clone(),
            workload_id: wid.clone(),
            accepted: true,
            error: String::new(),
        }),
    });
    c.finish().unwrap();

    // Still stopping: reported RUNNING for a few heartbeats, reconciled.
    for _ in 0..5 {
        heartbeat(&mut c, &a, vec![status(&wid, WorkloadState::Running)]);
        c.reconcile();
        c.finish().unwrap();
    }
    assert!(
        stops(&a.take()).is_empty(),
        "an accepted stop was sent again"
    );

    // Outlasting kill timeout + grace: sent again.
    c.acked_stops.get_mut(&wid).unwrap().1 =
        Instant::now() - Duration::from_secs(10) - STOP_GRACE - Duration::from_secs(1);
    c.reconcile();
    c.finish().unwrap();
    assert_eq!(stops(&a.take()), vec![wid.clone()]);

    // Gone from the heartbeat: STOPPED, and nothing left behind.
    heartbeat(&mut c, &a, vec![]);
    assert_eq!(c.workloads[&wid].status, WorkloadStatus::Stopped);
    c.reconcile();
    assert!(c.acked_stops.is_empty());
}

// ============================================================================
// Block volumes, stage 1: topology and the model (docs/block-volumes.md)
// ============================================================================

#[test]
fn nodes_keep_their_topology_and_volumes_survive_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("v.db");
    let mut c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
    register(&mut c, "a");
    let now = now_ms();
    let vol = crate::model::Volume {
        name: "orders-db".into(),
        size_bytes: 100 << 30,
        class: "gp3".into(),
        iops: Some(6000),
        throughput_mibps: None,
        driver: "local".into(),
        cloud_id: Some("vol-local-orders-db".into()),
        zone: Some("zone-a".into()),
        state: crate::model::VolumeState::Attached,
        node_id: Some("a".into()),
        error: None,
        created_by: "orders".into(),
        created_at: now,
        updated_at: now,
    };
    c.db.save_volume(&vol).unwrap();
    drop(c);
    let c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
    let n = &c.nodes["a"].node;
    assert_eq!(
        (n.zone.as_str(), n.instance_id.as_str(), n.max_block_volumes),
        ("zone-a", "i-a", 20)
    );
    assert_eq!(c.volumes["orders-db"], vol);
    // The snapshot gives the volume its zone and the node's slot.
    let snap = c.snapshot();
    assert_eq!(snap.block_zones["orders-db"], "zone-a");
    assert!(snap.nodes["a"].block_volumes.contains("orders-db"));
}

/// No agent advertises block_volumes yet (stage 1), so such a workload stays
/// PENDING with a reason that says why.
#[test]
fn block_volume_workloads_wait_for_an_agent_that_supports_them() {
    let mut c = core();
    let _a = register(&mut c, "old-a");
    apply(
        &mut c,
        &manifest(
            "orders",
            "postgres:16",
            1,
            "\n[[volumes]]\ntype = \"block\"\nname = \"orders-db\"\nsize = \"10GiB\"\ntarget = \"/data\"\n",
        ),
    );
    let w = by_status(&c, "orders", WorkloadStatus::Pending);
    assert_eq!(w.len(), 1);
    let why = w[0].status_reason.clone().unwrap_or_default();
    assert!(why.contains("agent lacks block_volumes"), "{why}");
}

// ============================================================================
// Block volumes, stage 2: the volume manager's protocol, start gating, fencing
// ============================================================================

mod block_volumes {
    use super::*;
    use crate::model::VolumeState;
    use crate::volumes::{LocalDriver, VolumeIntent, VolumeOp, VolumeOutcome};
    use std::sync::Arc;
    use tokio::sync::mpsc::UnboundedReceiver;

    const DB: &str = "\n[[volumes]]\ntype = \"block\"\nname = \"orders-db\"\nsize = \"10GiB\"\ntarget = \"/data\"\n";

    struct Rig {
        c: Core,
        intents: UnboundedReceiver<VolumeIntent>,
        _dir: tempfile::TempDir,
    }

    fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let mut c = core();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        c.enable_volumes(Arc::new(LocalDriver::new(dir.path()).unwrap()), tx);
        Rig {
            c,
            intents: rx,
            _dir: dir,
        }
    }

    impl Rig {
        fn intent(&mut self) -> VolumeIntent {
            self.intents.try_recv().expect("an intent")
        }
        fn no_intent(&mut self) {
            assert!(self.intents.try_recv().is_err(), "no intent expected");
        }
        fn result(&mut self, r: crate::volumes::VolumeReply) {
            self.c.handle(CoreMsg::VolumeResult {
                name: "orders-db".into(),
                result: r,
            });
            self.c.finish().unwrap();
        }
        fn volume(&self) -> crate::model::Volume {
            self.c.volumes["orders-db"].clone()
        }
        /// Create, then attach to `node`, as the manager would.
        fn create_and_attach(&mut self, node: &str) {
            assert!(matches!(self.intent().op, VolumeOp::Create { .. }));
            self.result(Ok(VolumeOutcome::Created {
                cloud_id: "vol-1".into(),
                zone: "zone-a".into(),
            }));
            match self.intent().op {
                VolumeOp::Attach {
                    cloud_id,
                    instance_id,
                } => {
                    assert_eq!(
                        (cloud_id.as_str(), instance_id),
                        ("vol-1", format!("i-{node}"))
                    );
                }
                op => panic!("expected attach, got {op:?}"),
            }
            self.result(Ok(VolumeOutcome::Attached));
        }
    }

    fn starts(msgs: &[pb::controller_message::Msg]) -> Vec<pb::StartWorkload> {
        msgs.iter()
            .filter_map(|m| match m {
                pb::controller_message::Msg::StartWorkload(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_start_waits_until_the_volume_is_created_and_attached() {
        let mut r = rig();
        let mut a = register(&mut r.c, "a");
        apply(&mut r.c, &manifest("orders", "postgres:16", 1, DB));
        assert!(
            starts(&a.take()).is_empty(),
            "no start before the volume is attached"
        );
        assert_eq!(r.volume().state, VolumeState::Creating);
        assert_eq!(r.volume().zone.as_deref(), Some("zone-a"));
        r.create_and_attach("a");
        assert_eq!(r.volume().state, VolumeState::Attached);
        assert_eq!(r.volume().node_id.as_deref(), Some("a"));
        let s = starts(&a.take());
        assert_eq!(s.len(), 1);
        let m = s[0].volumes.iter().find(|v| v.r#type == "block").unwrap();
        assert_eq!(
            (m.source.as_str(), m.cloud_id.as_str()),
            ("orders-db", "vol-1")
        );
        assert!(m.local_path.ends_with("vol-1/data"), "{}", m.local_path);
        // Persisted.
        assert_eq!(
            r.c.db.load_volumes().unwrap()[0].state,
            VolumeState::Attached
        );
    }

    #[test]
    fn a_failed_node_is_fenced_before_the_volume_moves() {
        let mut r = rig();
        let mut a = register(&mut r.c, "a");
        apply(&mut r.c, &manifest("orders", "postgres:16", 1, DB));
        r.create_and_attach("a");
        a.take();
        run_all(&mut r.c, &a);
        let mut b = register(&mut r.c, "b");

        // a goes silent: its workload is LOST and replaced on b.
        r.c.nodes.get_mut("a").unwrap().last_seen = Instant::now() - Duration::from_secs(11);
        r.c.check_health();
        r.c.reconcile();
        r.c.finish().unwrap();
        match r.intent().op {
            VolumeOp::Fence {
                cloud_id,
                instance_id,
            } => {
                assert_eq!((cloud_id.as_str(), instance_id.as_str()), ("vol-1", "i-a"));
            }
            op => panic!("expected fence, got {op:?}"),
        }
        assert_eq!(r.volume().state, VolumeState::Fencing);
        assert!(
            starts(&b.take()).is_empty(),
            "never started before the fence"
        );

        // A failed fence keeps it on a, and nothing attaches to b.
        r.result(Err("ec2 unavailable".into()));
        assert_eq!(r.volume().state, VolumeState::Attached);
        assert_eq!(r.volume().node_id.as_deref(), Some("a"));
        // Not at once: after VOLUME_RETRY, the next pass tries again.
        r.c.reconcile();
        r.c.finish().unwrap();
        r.no_intent();
        r.c.volume_retry_at
            .insert("orders-db".into(), Instant::now());
        r.c.reconcile();
        r.c.finish().unwrap();
        assert!(matches!(r.intent().op, VolumeOp::Fence { .. }));
        r.result(Ok(VolumeOutcome::Detached));
        assert!(
            matches!(r.intent().op, VolumeOp::Attach { instance_id, .. } if instance_id == "i-b")
        );
        r.result(Ok(VolumeOutcome::Attached));
        assert_eq!(starts(&b.take()).len(), 1);
        assert_eq!(r.volume().node_id.as_deref(), Some("b"));
    }

    #[test]
    fn a_healthy_node_keeps_the_volume_until_it_has_unmounted_it() {
        let mut r = rig();
        let mut a = register(&mut r.c, "a");
        apply(&mut r.c, &manifest("orders", "postgres:16", 1, DB));
        r.create_and_attach("a");
        a.take();
        run_all(&mut r.c, &a);
        let mut b = register(&mut r.c, "b");
        let old = r.c.workloads.keys().next().unwrap().clone();

        // Drain a: stop-first, so the old workload stops, then the new one
        // is placed on b; a still reports the volume in use.
        r.c.set_draining_for_test("a", true);
        r.c.reconcile();
        r.c.finish().unwrap();
        let hb = |c: &mut Core, a: &Agent, in_use: Vec<String>| {
            c.handle(CoreMsg::AgentMsg {
                node_id: a.id.clone(),
                conn_id: a.conn,
                msg: pb::agent_message::Msg::Heartbeat(pb::Heartbeat {
                    seq: 1,
                    block_volumes: in_use,
                    ..Default::default()
                }),
            });
            c.finish().unwrap();
        };
        hb(&mut r.c, &a, vec!["orders-db".into()]);
        assert_eq!(r.c.workloads[&old].status, WorkloadStatus::Stopped);
        r.c.reconcile();
        r.c.finish().unwrap();
        r.no_intent();
        assert_eq!(r.volume().node_id.as_deref(), Some("a"));
        // Unmounted: a normal detach, then attach to b and start there.
        hb(&mut r.c, &a, vec![]);
        r.c.reconcile();
        r.c.finish().unwrap();
        assert!(
            matches!(r.intent().op, VolumeOp::Detach { instance_id, .. } if instance_id == "i-a")
        );
        r.result(Ok(VolumeOutcome::Detached));
        assert!(
            matches!(r.intent().op, VolumeOp::Attach { instance_id, .. } if instance_id == "i-b")
        );
        r.result(Ok(VolumeOutcome::Attached));
        assert_eq!(starts(&b.take()).len(), 1);
    }

    #[test]
    fn a_failed_attach_fails_the_workload_and_frees_the_volume() {
        let mut r = rig();
        let _a = register(&mut r.c, "a");
        apply(&mut r.c, &manifest("orders", "postgres:16", 1, DB));
        assert!(matches!(r.intent().op, VolumeOp::Create { .. }));
        r.result(Ok(VolumeOutcome::Created {
            cloud_id: "vol-1".into(),
            zone: "zone-a".into(),
        }));
        r.intent();
        r.result(Err("VolumeLimitExceeded".into()));
        let w = r.c.workloads.values().next().unwrap();
        assert_eq!(w.status, WorkloadStatus::Failed);
        let why = w.status_reason.clone().unwrap();
        assert!(
            why.starts_with(
                "VOLUME_ATTACH_FAILED: attaching block volume orders-db: VolumeLimitExceeded"
            ),
            "{why}"
        );
        let v = r.volume();
        assert_eq!((v.state, v.node_id.clone()), (VolumeState::Available, None));
    }

    #[test]
    fn a_failed_create_leaves_no_volume() {
        let mut r = rig();
        let _a = register(&mut r.c, "a");
        apply(&mut r.c, &manifest("orders", "postgres:16", 1, DB));
        r.intent();
        r.result(Err("quota".into()));
        assert!(r.c.volumes.is_empty());
        assert!(r.c.db.load_volumes().unwrap().is_empty());
        let w = r.c.workloads.values().next().unwrap();
        assert_eq!(w.status, WorkloadStatus::Failed);
        assert!(w
            .status_reason
            .as_deref()
            .unwrap()
            .contains("creating block volume orders-db: quota"));
    }

    #[test]
    fn without_a_driver_the_workload_fails_with_the_reason() {
        let mut c = core();
        let _a = register(&mut c, "a");
        apply(&mut c, &manifest("orders", "postgres:16", 1, DB));
        let w = c.workloads.values().next().unwrap();
        assert_eq!(w.status, WorkloadStatus::Failed);
        assert!(w
            .status_reason
            .as_deref()
            .unwrap()
            .contains("no [block_volumes] driver"));
    }

    fn delete(c: &mut Core) -> Result<String, ValkvorkError> {
        let (tx, mut rx) = oneshot::channel();
        c.handle(CoreMsg::Admin(AdminOp::DeleteVolume {
            name: "orders-db".into(),
            actor: "t".into(),
            reply: tx,
        }));
        c.finish().unwrap();
        rx.try_recv().unwrap()
    }

    #[test]
    fn delete_waits_for_its_services_and_its_mount() {
        let mut r = rig();
        let mut a = register(&mut r.c, "a");
        apply(&mut r.c, &manifest("orders", "postgres:16", 1, DB));
        r.create_and_attach("a");
        a.take();
        run_all(&mut r.c, &a);
        let e = delete(&mut r.c).unwrap_err().to_string();
        assert!(e.contains("named by service orders"), "{e}");

        // Delete the service; its agent still has the volume mounted.
        r.c.handle(CoreMsg::Admin(AdminOp::Delete {
            service_id: "orders".into(),
            actor: "t".into(),
            reply: oneshot::channel().0,
        }));
        r.c.finish().unwrap();
        let hb = |c: &mut Core, a: &Agent, in_use: Vec<String>| {
            c.handle(CoreMsg::AgentMsg {
                node_id: a.id.clone(),
                conn_id: a.conn,
                msg: pb::agent_message::Msg::Heartbeat(pb::Heartbeat {
                    seq: 1,
                    block_volumes: in_use,
                    ..Default::default()
                }),
            });
            c.finish().unwrap();
        };
        hb(&mut r.c, &a, vec!["orders-db".into()]);
        assert!(!r.c.services.contains_key("orders"));
        let e = delete(&mut r.c).unwrap_err().to_string();
        assert!(e.contains("still mounted on host-a"), "{e}");

        // Unmounted: deleting detaches it from a first, unforced.
        hb(&mut r.c, &a, vec![]);
        assert_eq!(delete(&mut r.c).unwrap(), "DELETING");
        assert_eq!(delete(&mut r.c).unwrap(), "DELETING", "idempotent");
        match r.intent().op {
            VolumeOp::Delete {
                cloud_id,
                instance_id,
                force,
            } => {
                assert_eq!(
                    (cloud_id.as_str(), instance_id.as_str(), force),
                    ("vol-1", "i-a", false)
                );
            }
            op => panic!("expected delete, got {op:?}"),
        }
        // A failure keeps it, attached, with the cause.
        r.result(Err("VolumeInUse".into()));
        let v = r.volume();
        assert_eq!(v.state, VolumeState::Attached);
        assert!(v.error.as_deref().unwrap().contains("VolumeInUse"));
        delete(&mut r.c).unwrap();
        r.intent();
        r.result(Ok(VolumeOutcome::Deleted));
        assert!(r.c.volumes.is_empty());
        assert!(r.c.db.load_volumes().unwrap().is_empty());

        let m = r.c.render_metrics();
        assert!(
            m.contains("valkvork_block_volumes{state=\"ATTACHED\"} 0"),
            "{m}"
        );
        assert!(m.contains("valkvork_volume_operations_total{op=\"delete\",result=\"ok\"} 1"));
        assert!(m.contains("valkvork_volume_operations_total{op=\"delete\",result=\"error\"} 1"));
        assert!(m.contains("valkvork_volume_operations_total{op=\"attach\",result=\"ok\"} 1"));
    }

    #[test]
    fn listing_shows_state_node_and_users() {
        let mut r = rig();
        let _a = register(&mut r.c, "a");
        apply(&mut r.c, &manifest("orders", "postgres:16", 1, DB));
        r.create_and_attach("a");
        let vs = r.c.volume_summaries();
        assert_eq!(vs.len(), 1);
        let v = &vs[0];
        assert_eq!(
            (v.state.as_str(), v.hostname.as_str(), v.cloud_id.as_str()),
            ("ATTACHED", "host-a", "vol-1")
        );
        assert_eq!(v.used_by, ["orders"]);
        assert_eq!((v.size_bytes, v.zone.as_str()), (10 << 30, "zone-a"));
    }

    #[test]
    fn a_restart_resumes_an_unfinished_operation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.db");
        let mut c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        c.enable_volumes(
            Arc::new(LocalDriver::new(dir.path().join("vols")).unwrap()),
            tx,
        );
        register(&mut c, "a");
        apply(&mut c, &manifest("orders", "postgres:16", 1, DB));
        drop(c);
        let mut c = Core::new(cfg(), Db::open(&path).unwrap(), TOKEN.into()).unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        c.enable_volumes(
            Arc::new(LocalDriver::new(dir.path().join("vols")).unwrap()),
            tx,
        );
        let i = rx.try_recv().expect("the create is sent again");
        assert_eq!(i.name, "orders-db");
        assert!(matches!(i.op, VolumeOp::Create { ref zone, .. } if zone == "zone-a"));
    }
}

// ----------------------------------------------------------------------
// Zones (issue #30). Node ids name their zone: "a.z1" is in z1.
// ----------------------------------------------------------------------

fn zone_of_workload(w: &Workload) -> String {
    zone_for(w.node_id.as_deref().unwrap())
}

fn live_zones(c: &Core, svc: &str) -> Vec<String> {
    let mut z: Vec<String> = c
        .workloads
        .values()
        .filter(|w| w.service_id == svc && w.is_live() && w.node_id.is_some())
        .map(zone_of_workload)
        .collect();
    z.sort();
    z
}

/// Acceptance: three replicas over three zones, one per zone; with a zone
/// down the third stays PENDING with a reason instead of doubling up.
#[test]
fn zones_one_replica_per_zone_and_pending_when_a_zone_is_down() {
    let mut c = core();
    let agents: Vec<_> = ["a.z1", "a2.z1", "b.z2", "c.z3"]
        .iter()
        .map(|n| register(&mut c, n))
        .collect();
    let m = manifest(
        "kv",
        "kv:1",
        3,
        "[constraints]\nspread_by = \"zone\"\nmax_per_zone = 1\n",
    );
    apply(&mut c, &m);
    for a in &agents {
        run_all(&mut c, a);
    }
    assert_eq!(live_zones(&c, "kv"), vec!["z1", "z2", "z3"]);

    // Every node of z1 goes silent.
    for id in ["a.z1", "a2.z1"] {
        c.nodes.get_mut(id).unwrap().last_seen = Instant::now() - Duration::from_secs(11);
    }
    c.check_health();
    c.reconcile();
    c.finish().unwrap();
    let pending = by_status(&c, "kv", WorkloadStatus::Pending);
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].status_reason.as_deref(),
        Some("NO_NODE: zone at max_per_zone 1 on 2, unhealthy or draining: 2")
    );
    assert_eq!(by_status(&c, "kv", WorkloadStatus::Running).len(), 2);
}

/// Without a cap the replacement doubles up in another zone, and an event
/// says which zone it passed over.
#[test]
fn zones_fall_back_with_an_event() {
    let mut c = core();
    let agents: Vec<_> = ["a.z1", "b.z2", "c.z3"]
        .iter()
        .map(|n| register(&mut c, n))
        .collect();
    apply(&mut c, &manifest("kv", "kv:1", 3, ""));
    for a in &agents {
        run_all(&mut c, a);
    }
    assert_eq!(live_zones(&c, "kv"), vec!["z1", "z2", "z3"]);
    c.nodes.get_mut("a.z1").unwrap().last_seen = Instant::now() - Duration::from_secs(11);
    c.check_health();
    c.reconcile();
    c.finish().unwrap();
    assert!(by_status(&c, "kv", WorkloadStatus::Pending).is_empty());
    let events = c.db.event_messages_for_test();
    assert!(
        events
            .iter()
            .any(|e| e.contains("zone z1 has fewer of its replicas")),
        "{events:?}"
    );
}

/// Scaling down takes replicas from the zone with the most first, even
/// when another zone's node is more allocated.
#[test]
fn zones_scale_down_evens_out_zones() {
    let mut c = core();
    let agents: Vec<_> = ["a.z1", "b.z1", "c.z2"]
        .iter()
        .map(|n| register(&mut c, n))
        .collect();
    apply(&mut c, &manifest("kv", "kv:1", 3, ""));
    for a in &agents {
        run_all(&mut c, a);
    }
    assert_eq!(live_zones(&c, "kv"), vec!["z1", "z1", "z2"]);
    // c is the most allocated node, which alone would pick its replica.
    c.nodes
        .get_mut("c.z2")
        .unwrap()
        .node
        .allocatable_memory_bytes = 512 << 20;
    apply(&mut c, &manifest("kv", "kv:1", 2, ""));
    assert_eq!(live_zones(&c, "kv"), vec!["z1", "z2"]);
}

/// `max_parallel_zones = 1`: a rolling update moves workloads out of one
/// zone at a time, whatever max_parallel allows.
#[test]
fn zones_rolling_update_one_zone_at_a_time() {
    let mut c = core();
    let agents: Vec<_> = ["a.z1", "b.z1", "c.z2", "d.z2"]
        .iter()
        .map(|n| register(&mut c, n))
        .collect();
    let m = |image: &str| {
        manifest(
            "kv",
            image,
            4,
            "[update]\nmax_parallel = 4\nmax_parallel_zones = 1\n",
        )
    };
    apply(&mut c, &m("kv:1"));
    for a in &agents {
        run_all(&mut c, a);
    }
    assert_eq!(live_zones(&c, "kv"), vec!["z1", "z1", "z2", "z2"]);
    apply(&mut c, &m("kv:2"));
    let moving: Vec<String> = c
        .workloads
        .values()
        .filter(|w| w.service_version == 2 && w.is_live())
        .map(|w| {
            let old = &c.workloads[w.replaces_workload_id.as_deref().unwrap()];
            zone_of_workload(old)
        })
        .collect();
    assert_eq!(moving.len(), 2, "both workloads of one zone: {moving:?}");
    assert_eq!(moving[0], moving[1]);

    // Without the limit all four move at once.
    let mut c = core();
    let agents: Vec<_> = ["a.z1", "b.z1", "c.z2", "d.z2"]
        .iter()
        .map(|n| register(&mut c, n))
        .collect();
    let m = |image: &str| manifest("kv", image, 4, "[update]\nmax_parallel = 4\n");
    apply(&mut c, &m("kv:1"));
    for a in &agents {
        run_all(&mut c, a);
    }
    apply(&mut c, &m("kv:2"));
    let new = c
        .workloads
        .values()
        .filter(|w| w.service_version == 2 && w.is_live())
        .count();
    assert_eq!(new, 4);
}
