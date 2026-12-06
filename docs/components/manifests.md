# Component: Manifests

## High-Level Function

A manifest is a TOML file that declares one service: what to run, how many, with what resources, where, and how to update and restart it (spec §6). Parsing, validation and the canonical form are in `crates/valkvork-common/src/validation.rs` and `models.rs`. The CLI validates locally before sending; the controller validates again and is the authority.

## Format

```toml
[service]
id           = "frontend-web"                        # required; DNS label, immutable
image        = "docker.io/library/nginx:1.27.2-alpine-slim"   # required; OCI reference, digest allowed
replicas     = 3                                     # required; >= 0
# type       = "batch"                               # "service" (default) or "batch": runs to completion
kill_timeout = "10s"                                 # SIGTERM → SIGKILL grace period
# entrypoint = ["docker-entrypoint.sh"]              # replaces the image's ENTRYPOINT
# command    = ["postgres", "-c", "wal_level=logical"]   # replaces the image's CMD, keeps its entrypoint

[resources]
cpu    = 0.5          # required; cores, rounded up to the nearest millicore
memory = "512MiB"     # required; >= 4MiB; IEC units KiB, MiB, GiB, TiB
disk   = "1GiB"       # ephemeral alloc directory limit

[constraints]
required_class = "general"     # only nodes whose agent.toml node_class matches
# spread_by      = "zone"      # "zone", "fault_domain" or "node"; see scheduler.md
# max_per_zone   = 1           # the most replicas in one zone (fault domain, node, per spread_by);
                               # more stay PENDING instead of doubling up
# required_zones = ["us-east-1a", "us-east-1b"]   # only nodes in these zones

[env]
LOG_LEVEL = "info"             # plaintext: not for secrets

[secrets]                      # environment variables resolved by the agent at container start
DB_PASSWORD = "ssm:/valkv/prod/workloads/DB_PASSWORD"   # SSM Parameter Store, decrypted
API_TOKEN   = "file:/etc/valkvork.d/workload-secrets/api-token"   # a file in agent.toml secrets.file_dirs

[[ports]]
name           = "http"
container_port = 80
host_port      = 8080          # static host port: one replica per node
# host_ip      = "advertise"   # bind address: an IP, or "advertise" for the node's address.
                               # Unset: the agent's default_host_ip ("advertise" unless changed)

[[volumes]]
type      = "host"             # "host" (a node's directory), "ephemeral" (the workload's own)
                               # or "block" (a cloud disk: name, size, class; see block-volumes.md)
source    = "pgdata"           # a [host_volumes.<name>] entry in agent.toml
target    = "/var/lib/postgresql/data"
read_only = false
# single_writer = false        # default true for writable volumes: one live workload at a time,
                               # stop-first updates. false = shared (several workloads may use it)

[autoscale]                    # presence enables autoscaling
min_replicas       = 3
max_replicas       = 10
target_cpu_percent = 75

[check]                        # optional health check
type     = "http"              # "tcp" (connects), "http" (GET; healthy on 2xx and 3xx) or "exec"
port     = "http"              # a [[ports]] name; tcp and http only
path     = "/healthz"          # http only; default "/"
# command = ["pg_isready", "-U", "valkv"]  # exec only: run in the container, healthy on exit 0
interval = "10s"
timeout  = "2s"
failures = 3                   # consecutive failures before the container is restarted
grace    = "0s"                # after a start, failures before the first success don't count for this long

[update]
max_parallel     = 1           # rolling update and drain concurrency
# max_parallel_zones = 1       # move workloads out of at most this many zones at once
min_healthy_time = "10s"       # how long a new workload must run (or, with [check], pass it)
                               # before its predecessor stops

[restart]
attempts = 3                   # local restarts allowed ...
interval = "5m"                # ... within this window
delay    = "5s"                # wait before each restart

[security]                     # container hardening; every setting off by default
read_only_root    = true       # read-only root filesystem (volumes, /alloc and tmpfs stay writable)
no_new_privileges = true       # setuid binaries can't raise privileges
cap_drop          = ["ALL"]    # Linux capabilities to drop; "ALL" for every one
cap_add           = []         # capabilities to give back, e.g. ["NET_BIND_SERVICE"]
tmpfs             = ["/tmp"]   # in-memory writable paths; options after a colon: "/tmp:size=64m"

[logging]                      # the container's Docker log driver; unset: the node's default
driver  = "awslogs"
options = { awslogs-group = "/valkv/dev", awslogs-stream = "${service.id}-${node.id}", mode = "non-blocking" }
```

| Key | Default |
|---|---|
| `service.kill_timeout` | `"10s"` |
| `service.entrypoint`, `service.command` | the image's `ENTRYPOINT` and `CMD` |
| `ports.host_ip` | the agent's `default_host_ip`: `"advertise"`, the node's address, unless agent.toml changes it |
| `resources.disk` | `"1GiB"` |
| `constraints.required_class` | none: any node |
| `constraints.spread_by` | `"zone"`: spread across zones where nodes report them, then across nodes |
| `constraints.max_per_zone`, `constraints.required_zones` | no cap; any zone |
| `check.path`, `check.interval`, `check.timeout`, `check.failures`, `check.grace` | `"/"` (http), `"10s"`, `"2s"`, `3`, `"0s"` |
| `update.max_parallel`, `update.min_healthy_time` | `1`, `"10s"` |
| `update.max_parallel_zones` | no limit |
| `restart.attempts`, `restart.interval`, `restart.delay` | `3`, `"5m"`, `"5s"` |
| `security.*` | Docker's defaults: writable root, its default capabilities, no `no-new-privileges`, no tmpfs. `instance_metadata = false`: no access to the metadata service where the agent blocks it |
| `logging` | the node's Docker default (the golden image sets `local`, 50 MB × 3) |

Durations are `<n>s`, `<n>m`, `<n>h`, or a bare number of seconds. Sizes are an integer with an IEC unit, or a bare number of bytes. `examples/` has ready-to-apply manifests.

`command` and `entrypoint` follow Docker Compose: `command` replaces the image's default arguments (`CMD`) and keeps its `ENTRYPOINT`, which is what most images, such as `postgres`, expect. Set `entrypoint` only to replace the program itself.

`host_ip = "advertise"` publishes the port on the address the agent reports to the controller (agent.toml `advertise_ip`, or the address it reaches the controller from), so on instances with public IPs a port is reachable on the private network only. It is the default: a port without `host_ip` uses agent.toml `default_host_ip`, which is `"advertise"` unless the node changes it. `host_ip = "0.0.0.0"` publishes on every address, including `127.0.0.1` and a public IP. `host_ip = "127.0.0.1"` keeps a port on the node itself. A port's host address does not change the scheduler's view: a `host_port` is still taken on the node whatever address it binds.

### Health Checks

With `[check]`, the agent checks the workload every `interval`, and each check has `timeout` to finish:

- `tcp` and `http` probe one of its published ports, at that port's bind address: `127.0.0.1` when it binds every address, the node's address for `host_ip = "advertise"`. A `tcp` check passes when it can connect; an `http` check sends `GET path` and passes on a 2xx or 3xx status.
- `exec` runs `command` inside the container, as `docker exec` does, and passes when it exits 0. It needs no port. The command is not run through a shell; use `["sh", "-c", "..."]` for one. It runs as the image's user, with the container's environment.

- A workload is `STARTING` until its first passing probe, then `HEALTHY`. After a (re)start, failures before the first success don't count during `grace`.
- After `failures` consecutive failures it is `UNHEALTHY`: the agent stops the container, and the restart policy restarts it, with reason `UNHEALTHY`, or marks it FAILED when the policy is used up. The controller logs an event.
- **Rollouts and drains wait for health.** A replacement counts once it has been `HEALTHY` for `min_healthy_time`, not merely running.
- Health shows in `valkvork status` and `valkvork workloads` (`HEALTH`), the UI, and the metric `valkvork_workload_health`.

A `tcp` check only proves the port accepts connections: the kernel accepts them for a listening socket even while the process is frozen or hung, so it detects a process that exited or stopped listening, not one that stopped answering. Use `http` where the service has an endpoint, or `exec` with the service's own client, such as `pg_isready` for Postgres. An `exec` check also fails on a frozen (`docker pause`d) container, which Docker refuses to exec into, and times out on a hung process. It needs an agent with the `exec_checks` feature.

### Volumes

| `type` | What it is | Placement | Lifetime |
|---|---|---|---|
| `host` | A directory the node declares in agent.toml (`[host_volumes.<name>]`) | Only nodes that declare `source`. Writable ones are single-writer by default: one live workload, stop-first updates | The node's: survives the workload |
| `ephemeral` | An empty directory of the workload's own, `<data_dir>/volumes/<workload_id>/<source>` | Any node; never shared, so no single-writer rule | The workload's: kept across in-place restarts, deleted when the workload stops |

An ephemeral volume counts against `[resources] disk` together with `/alloc`, and starts empty: the image's files at `target` are not copied in, unlike a Docker named volume. `source` is its name (lowercase letters, digits, `-`, `_`); `read_only` and `single_writer` don't apply. It needs an agent with the `ephemeral_volumes` feature. No volume may be mounted at `/alloc`, which is always the workload's scratch directory. See `examples/ephemeral-volume.toml`.

### Container Hardening

`[security]` maps to Docker's `HostConfig`:

| Key | Docker | Notes |
|---|---|---|
| `read_only_root` | `ReadonlyRootfs` | Volumes, `/alloc` and `tmpfs` paths stay writable. Images that write elsewhere (a temp directory, a pid file in `/run`) need a `tmpfs` for it |
| `no_new_privileges` | `SecurityOpt: no-new-privileges:true` | setuid binaries and file capabilities can't raise the process's privileges |
| `cap_drop`, `cap_add` | `CapDrop`, `CapAdd` | Capability names as in capabilities(7), with or without `CAP_`, any case; stored upper case without the prefix. `ALL` only in `cap_drop`. `cap_drop = ["ALL"]` with a short `cap_add` is the usual form |
| `tmpfs` | `Tmpfs` | An absolute path, optionally followed by `:` and mount options (`size=64m,mode=1777`). Memory in a tmpfs counts against the container's `memory` limit |
| `instance_metadata` | (agent iptables rule) | `true` lets the container reach the cloud metadata service, 169.254.169.254, and so use the node's instance role. Agents block it by default (agent.toml `[instance_metadata] block`); see [security.md](security.md#instance-metadata). Set it only for workloads that call AWS with the node's role |
| `pids_limit` | `PidsLimit` | The most processes and threads the container may have at once, 16 to 4194304. A fork bomb or a thread leak then fails inside the container instead of exhausting the node. Unset: the agent's `default_pids_limit` (4096 unless agent.toml changes it). Threads count: size it for a JVM or a database with many connections. Needs an agent with the `pids_limit` feature |

Health checks of type `exec` run with the same restrictions. A workload with hardening settings needs an agent with the `security` feature; `instance_metadata` alone does not, since an agent without it does not block the service either; `pids_limit` needs the `pids_limit` feature instead. With every setting off, the block is the same as leaving it out (no new hash).

Validation (`INVALID_SECURITY_SPEC`) rejects an unknown capability, `ALL` in `cap_add`, a capability in both lists, and a `tmpfs` path that is relative, repeated, under `/alloc` or a volume's `target`. See `examples/hardened.toml`.

### Kernel Parameters

`[sysctls]` sets kernel parameters of the container's own network namespace (Docker's `--sysctl`, `HostConfig.Sysctls`), one `"name" = "value"` line each:

```toml
[sysctls]
"net.ipv4.tcp_retries2"   = "6"   # an open connection to a peer that went silent fails in about 25 s, not 15 minutes
"net.ipv4.tcp_syn_retries" = "3"  # a new connection to one fails in about 15 s, not 2 minutes
```

Only `net.*` names: those are per container, so they change nothing for the node or its other containers; other kernel parameters are the node's, and set in its image. A value is a number or a word, or a few separated by single spaces (`"4096 87380 6291456"`); at most 32 per service. A workload with `[sysctls]` needs an agent with the `sysctls` feature (an older agent would start it without them, so the scheduler places it only where they apply). A change is a replacing change. Validation: `INVALID_SYSCTL_SPEC`.

### Logging

`[logging]` sets the container's Docker log driver (`HostConfig.LogConfig`): `driver` is any driver the node's Docker has (`local`, `json-file`, `journald`, `awslogs`, `fluentd`, a plugin, or `none`), and `options` its `--log-opt` settings, as strings. Unset, the node's daemon default applies.

Option values can contain `${node.NAME}` (as in `[env]`), `${service.id}` and `${workload.id}`; the agent substitutes them when it creates the container. `${secret:…}` is refused: log options are visible in `docker inspect`.

```toml
[logging]
driver  = "awslogs"
options = { awslogs-group = "/valkv/<cell>", awslogs-region = "us-west-1", awslogs-stream = "${service.id}-${node.id}", mode = "non-blocking", max-buffer-size = "4m" }
```

- **Use `mode = "non-blocking"` for drivers that send over the network.** In Docker's default `blocking` mode a write to stdout waits for the driver, so an unreachable destination (a CloudWatch outage) stalls the service. Non-blocking mode buffers up to `max-buffer-size` and drops lines beyond it. Validation warns when `awslogs`, `fluentd`, `gcplogs`, `gelf`, `logentries`, `splunk` or `syslog` is used without it.
- **`awslogs` sends with the node's instance role**, which needs `logs:CreateLogStream` and `logs:PutLogEvents` on the group (and `logs:CreateLogGroup` with `awslogs-create-group`).
- `docker logs` keeps working with remote drivers, through Docker's local cache (dual logging, on by default), including for a kept FAILED container.

Validation (`INVALID_LOGGING_SPEC`) checks the driver's name, the option names, and the references in values. See `examples/cloudwatch-logs.toml`. Such a workload needs an agent with the `logging` feature. A changed `[security]` or `[logging]` is a replacing change.

### Batch Jobs

`type = "batch"` runs each of `replicas` workloads to completion, for one-off work such as creating databases or running migrations.

- **Exit 0 is `COMPLETED`.** The workload is terminal and never replaced, and its container is removed. The service keeps its completed runs in `valkvork workloads` (pruned like stopped ones).
- **Any other exit** is restarted in place under `[restart]`, as for a service. When that is used up, the workload is `FAILED` and the controller starts a new one under the failure backoff (5 s, doubling to 5 min), so a job that waits for something keeps being retried.
- **Applying it again runs it again.** Once a run has finished, an unchanged manifest is the change `rerun`: a new version with new workloads. While a run is in progress, an unchanged apply changes nothing.
- **A changed manifest supersedes a run in progress:** its workloads are stopped (`SUPERSEDED`) and the new version's start.
- No `[check]` and no `[autoscale]`. A batch job needs an agent with the `batch` feature.
- **Its status shows the run**, not `ACTIVE`: `RUNNING` while a workload is live, `RETRYING` after a failed run while the next one waits out the backoff, `COMPLETED` once every run of the current version exited 0. `DEGRADED` and `DELETING` show as for a service. `valkvork status` and the UI count runs (`1/1 done`) instead of running replicas.

Nothing waits for a batch job: a service that needs its result must cope until it has run (retry at start, or fail and be restarted).

### Secrets

`[secrets]` maps environment variable names to references. The controller stores, returns and shows only the references, never the values: `valkvork status`, the UI, events and the database contain the reference. The agent resolves each one just before it creates the container and passes the value as an environment variable:

| Scheme | Resolved by | Needs |
|---|---|---|
| `ssm:<name>` | `aws ssm get-parameter --with-decryption`, run by the agent with the node's instance role, in the instance's region (agent.toml `secrets.aws_region` overrides it) | The role may read the parameter |
| `file:<path>` | Reading the file on the node; one trailing newline is dropped | The file is inside a directory in agent.toml `secrets.file_dirs`. Off by default |

If a reference cannot be resolved, the workload fails before anything is pulled or created, with `SECRET_UNRESOLVED: <NAME> (<reference>): <cause>` in its status and the event log. The cause never contains a value. The service's failure backoff then applies, as for a failed image pull. With agent.toml `secrets.cache` (on by default), a start first falls back to the last value this agent resolved for the same reference, held in memory only, so an unreachable secrets store does not stop a container the node has started before.

**Secrets as files.** An entry can instead be a table with `file = true`. The agent then writes the value to `/run/secrets/<NAME>` in the container, and not into its environment:

```toml
[secrets]
DB_PASSWORD = { ref = "ssm:/valkv/dev/workloads/DB_PASSWORD", file = true, owner = "70:70", mode = "0400" }
API_KEY     = { ref = "ssm:/valkv/dev/workloads/API_KEY", file = true }   # root:root 0444
SMTP_PASS   = "ssm:/valkv/dev/workloads/SMTP_PASS"                        # an environment variable
```

| Key | Default | |
|---|---|---|
| `ref` | (required) | An `ssm:` or `file:` reference, as above |
| `file` | `false` | `true` delivers a file; `false` is the same as a plain reference string |
| `owner` | root | Numeric `uid` or `uid:gid` owning the file: the image's user, so only it can read the file |
| `mode` | `0400` with an owner, else `0444` | Octal permission bits |

- **Where it lives.** On an in-memory filesystem the agent mounts at `<data_dir>/secrets`, one directory per workload, bind-mounted read-only at `/run/secrets`. The value is never part of the container's definition (`docker inspect`, Docker's `config.v2.json` on the data volume), never in the process environment (`/proc/<pid>/environ`, child processes, crash dumps that print the environment), and never on a disk. Root on the node can still read it, as it can any secret a workload uses.
- **Rotation.** The agent resolves file secrets again every `secrets.refresh_seconds` (300) and replaces a file whose value changed, atomically, without restarting the container. An application that reads the file when it needs the value sees the new one. A failure keeps the current file. Environment secrets still change only when the container is replaced.
- **Lifetime.** The files are created before the container and deleted with the workload.
- `${secret:NAME}` cannot name a file secret: that would put the value back in the environment. Use the file, or make it an environment secret.
- A workload with file secrets needs an agent with the `secret_files` feature. Validation (`INVALID_SECRET_REF` at `secrets.<NAME>`) rejects a non-numeric owner, bad mode bits, and `owner` or `mode` without `file = true`.

**Node values.** An `[env]` value can contain `${node.NAME}`, which the agent replaces with its own node's value at container start, for a replica that must say where it is reachable or needs an identity that survives redeploys:

| `${node.…}` | Value |
|---|---|
| `advertise_ip` | The node's address (agent.toml `advertise_ip`, else the one facing the controller) |
| `id` | The agent's node id: a UUID derived from `/etc/machine-id`, stable for the instance |
| `class` | The node's class |
| `hostname` | The node's hostname |
| `provider` | `aws` or `none` (agent.toml `provider`, else `aws` when the EC2 metadata service answers) |
| `region` | The node's region, e.g. `us-east-1` |
| `zone` | The node's availability zone (AWS), e.g. `us-east-1b` |
| `fault_domain` | The node's fault domain (OCI); empty where the provider has none |

```toml
[env]
INGRESS_API_URL = "http://${node.advertise_ip}:4000/ingress"
SQLDB_NODE_ID   = "${node.id}"
```

Validation (VE-01, `INVALID_RESOURCE_SPEC` at `env.<KEY>`) rejects an unknown name or an unclosed reference. Such a workload needs an agent with the `node_values` feature; one using `provider`, `region`, `zone` or `fault_domain`, in `[env]` or a `[logging]` option, also needs `node_topology`. `region` and `zone` come from the metadata service or agent.toml; a node that knows neither fails the start with `NODE_VALUE_UNAVAILABLE` rather than give the workload an empty value. A workload that only needs to know where it runs no longer needs `[security] instance_metadata = true` to read it from the metadata service.

**A secret inside a value.** An `[env]` value can contain `${secret:NAME}`, where `NAME` is a key of `[secrets]`. The agent substitutes the resolved value at container start, so a connection URL can embed a password:

```toml
[secrets]
POSTGRES_PASSWORD = "ssm:/valkv/<cell>/workloads/POSTGRES_PASSWORD"

[env]
DATABASE_URL = "postgresql://valkv:${secret:POSTGRES_PASSWORD}@postgres.valkvork.internal:5432/app"
```

The controller stores and shows the value as written, with the reference, never the secret. `NAME` is also set as its own variable, as every `[secrets]` entry is. `${secret:` always starts a reference; there is no escape. The secret is inserted as is, so it must be valid where it is used (the goldenimage generates alphanumeric values).

A changed reference is a replacing change. A changed **value** is read when a container is next created, so rotate a value by updating the parameter, then replacing the workloads (re-apply with any replacing change, or `valkvork scale` down and up). Restarts under the restart policy reuse the container, and with it the old value.

Values reach Docker as ordinary environment variables, so root on the node can read them with `docker inspect`, and the process can read its own `/proc/<pid>/environ`. Every container on a node can also use the node's instance role, and so read any parameter that role can (see [security.md](security.md#secrets-in-manifests)).

`cpu` is both the scheduler's reservation and a hard limit: `cpu = 0.5` reserves 500 millicores on a node and caps the container at half a core's worth of CPU time across all cores. `memory` likewise is reserved, and the container is OOM-killed above it, with no swap.

## Validation

Validation runs before any database write. A failure writes nothing, returns gRPC `INVALID_ARGUMENT` listing every error with a machine-readable code and the TOML field path, and makes the CLI exit with code 2 (spec §6.2).

| Rule | Checks | Code |
|---|---|---|
| VE-01 | `cpu > 0`, `memory ≥ 4MiB`, `disk > 0`, `replicas ≥ 0`, valid durations and sizes, `max_parallel ≥ 1`, `entrypoint` and `command` not empty when given; `service.type` is `service` or `batch`, and a batch job has no `[check]` or `[autoscale]` | `INVALID_RESOURCE_SPEC` |
| VE-02 | `image` is a valid OCI reference (`[registry[:port]/]path[:tag][@sha256:digest]`). A missing tag becomes `:latest` with a **warning** | `INVALID_IMAGE_REF` |
| VE-03 | `service.id` matches `^[a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?$` | `INVALID_SERVICE_ID` |
| VE-04 | `1 ≤ min_replicas ≤ max_replicas`, `0 < target_cpu_percent < 100` | `INVALID_AUTOSCALE_SPEC` |
| VE-05 | Ports in 1–65535; `host_port` unique within the manifest; `host_port < 1024` is a **warning**; `host_ip` is an IP address or `"advertise"` | `INVALID_PORT_SPEC` |
| VE-06 | No unknown keys or tables (`deny_unknown_fields`). The path names the table, e.g. `service.replica` or `ports.hostport` | `UNKNOWN_FIELD` |
| VE-07 | Each volume has a known `type` (`host` or `ephemeral`), a source, an absolute `target` that is unique and not `/alloc`. An ephemeral volume's source is a name, and it takes no `read_only` or `single_writer` | `INVALID_VOLUME_SPEC` |
| VE-09 | `check.type` is `tcp`, `http` or `exec`; `check.port` names a `[[ports]]` entry, for `tcp` and `http` only; `path` only for `http`, starting with `/`; `command` only for `exec`, and not empty; `failures` 1–1000 | `INVALID_CHECK_SPEC` |
| VE-10 | `[security]`: capabilities are Linux capability names, `ALL` only in `cap_drop`, none in both lists; `tmpfs` paths absolute, unique, not `/alloc` or a volume `target`, options not empty after a `:` | `INVALID_SECURITY_SPEC` |
| VE-11 | `[logging]`: `driver` is a driver or plugin name, option names are plain, values reference only `${node.NAME}`, `${service.id}` and `${workload.id}`; no options for `none`. A network driver without `mode = "non-blocking"` is a **warning** | `INVALID_LOGGING_SPEC` |
| VE-12 | `[sysctls]`: names `net.*`, values a number or a word (or a few, single spaces), at most 32 | `INVALID_SYSCTL_SPEC` |
| VE-08 | Each secret's name is an environment variable name not also in `[env]`, and its reference is `ssm:<parameter name>` or `file:<absolute path>`. Every `${secret:NAME}` in an `[env]` value is closed and names a `[secrets]` key | `INVALID_SECRET_REF` |
| VW-01 | **Warning** at apply or plan: no current healthy node of the class could fit one replica, or none has the host volumes | `UNSATISFIABLE_NOW` |

Example:

```
$ valkvork plan -f bad.toml
validation failed:
  UNKNOWN_FIELD at service.replica: unknown field `replica`, expected one of `id`, `image`, `replicas`, `kill_timeout`
```

### About `:latest`

`:latest` is allowed; the warning is about updates. Re-applying an identical manifest changes nothing, so it never pulls a newer image. New containers of a `:latest` service always pull, so replicas started at different times can run different builds. Pin a tag or a digest for anything you want to roll out and roll back predictably.

## Canonical Form and Hash

A valid manifest becomes a `ServiceSpec`: fixed field order, env in sorted order, CPU in millicores, sizes in bytes, durations in seconds, defaults filled in, and a missing tag made explicit as `:latest`. The controller stores it as `spec_json`, and `spec_hash` is the SHA-256 of that JSON. Two manifests that differ only in formatting, comments or key order have the same hash.

## Change Classification

Applying to an existing service compares the stored spec with the new one (FR-MAN-02):

| Change | When | Effect |
|---|---|---|
| `created` | No such service | Version 1; `target_replicas` = `replicas`, clamped to `[min, max]` with autoscaling |
| `unchanged` | Same hash, and target equals `replicas` (or the service is autoscaled) | Nothing written, nothing sent (AT-01) |
| `scale-only` | Only `replicas` differs, or a manual scale drifted from the manifest | `target_replicas` updated; version unchanged |
| `policy-only` | `[autoscale]` or `[update]` differs | Stored; running workloads untouched; version unchanged |
| `replacing` | Anything else: image, resources, env, ports, volumes, restart policy, kill timeout, class | `version` + 1 and a rolling update |
| `rerun` | A batch job whose run has finished, applied unchanged | `version` + 1: it runs again |

Without `[autoscale]`, an apply restores the manifest's `replicas` after a manual `valkvork scale`, and `plan` shows that drift. With `[autoscale]`, `replicas` is only the initial count: later applies clamp the current target into `[min, max]` but never reset it (FR-MAN-04).

An apply also clears a halted rollout and a DEGRADED status, so it can retry or supersede them.

## Plan

`valkvork plan -f` runs the same parse, validation and classification, plus a placement check against current capacity, and writes nothing (FR-MAN-03):

```
$ valkvork plan -f examples/api.toml
~ service "api"   version 1 → 2   [rolling update, max_parallel=1]
    env: {"RELEASE": "v1"} → {"RELEASE": "v2"}
    replicas: 2 (unchanged)
  placement: 2/2 workloads placeable
```

For a replacing change, the placement check counts every live workload, since each gets a replacement; for a scale-up, only the new ones.
