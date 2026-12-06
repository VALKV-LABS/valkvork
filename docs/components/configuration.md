# Component: Configuration

## High-Level Function

Each daemon reads one TOML file, given with `--config` (or `VALKVORK_CONTROLLER_CONFIG` / `VALKVORK_AGENT_CONFIG`), defaulting to `/etc/valkvork/controller.toml` and `/etc/valkvork/agent.toml`. Every key has a default, so a short file works, and **unknown keys are rejected** so typos fail at startup. Both binaries accept `--check-config`, which loads the file, resolves token and TLS files, prints `configuration OK` and exits with 0, or exits with 1 and the error. The types are in `crates/valkvork-common/src/config.rs`. The file is read once at startup; restart the daemon to apply changes.

## Controller

```toml
# Listeners
agent_listen_addr   = "0.0.0.0:50051"    # agent streams; reachable from worker subnets only
admin_listen_addr   = "0.0.0.0:50052"    # admin API and web UI; operators and CI only
metrics_listen_addr = "0.0.0.0:9400"     # Prometheus; omit to disable

# TLS for both gRPC listeners. Set both or neither; neither = plaintext (development only).
tls_cert_file = "/etc/valkvork/controller.pem"
tls_key_file  = "/etc/valkvork/controller.key"   # PKCS#8 PEM

database_path = "/var/lib/valkvork/db/valkvork.db"   # block storage only, never NFS/EFS

# Secrets: the *_file form wins when both are set.
join_token_file  = "/etc/valkvork/join-token"
# join_token     = "..."
admin_token_file = "/etc/valkvork/admin-token"   # >= 32 random bytes
# admin_token    = "..."

# Timing (spec defaults)
node_unhealthy_timeout_seconds   = 10    # silence before a node is UNHEALTHY
recovery_grace_period_seconds    = 30    # after start: no UNHEALTHY marking, replacements or orphan stops
heartbeat_interval_ms            = 2000  # told to agents in RegisterAck
command_timeout_seconds          = 30    # re-send an unacknowledged command once
start_timeout_seconds            = 300   # ASSIGNED → FAILED START_TIMEOUT
reconcile_interval_seconds       = 5
heartbeat_flush_interval_seconds = 30

[autoscaler]
enabled                     = true
evaluation_interval_seconds = 10
window_seconds              = 60     # CPU averaging window
sustain_seconds             = 120    # how long a breach must last
cooldown_seconds            = 180

[ui]
enabled             = true
session_ttl_seconds = 43200          # 12 h

# Per-node client certificates on the agent listener (FR-SEC-02). Needs TLS.
[node_certificates]
mode          = "issue"   # off | issue | require; see security.md#node-certificates
lifetime_days = 30        # agents renew at two thirds of it

# Cloud block volumes (docs/block-volumes.md). Unset driver: workloads with
# block volumes fail with VOLUME_ATTACH_FAILED.
[block_volumes]
driver = "aws-ebs"                         # "aws-ebs", or "local" (development and tests)
cell   = "aws-us-west-1-valkvork"          # aws-ebs: tagged valkvork:cell on every volume (IAM scopes to it)
# region       = "us-west-1"               # aws-ebs: default the instance's (metadata service)
# ec2_endpoint = "https://ec2.us-west-1.amazonaws.com"   # aws-ebs: another EC2 endpoint
# local_root   = "/var/lib/valkvork/blockvols"           # local: volumes are directories here, the same path on every node
```

Keep `recovery_grace_period_seconds` above the agents' maximum reconnect delay (18 s), and `node_unhealthy_timeout_seconds` at several heartbeat intervals.

## Agent

```toml
controller_endpoint = "https://controlplane.valkvork.internal:50051"   # https verifies with ca_file
ca_file             = "/etc/valkvork/ca.pem"
# tls_domain        = "controlplane.valkvork.internal"   # expected certificate name, if not the endpoint host
join_token_file     = "/etc/valkvork/join-token"

node_class          = "general"              # matched by manifests' required_class
data_dir            = "/var/lib/valkvork"    # node_id, alloc dirs, failed markers
runtime             = "docker"               # the only driver in this release
docker_socket       = "/var/run/docker.sock"
registry_auth_file  = "/etc/valkvork/registry-auth.json"   # optional, Docker config.json format
# advertise_ip      = "10.0.1.23"            # default: the local address routed to the controller
metrics_listen_addr = "127.0.0.1:9401"       # must be loopback; omit to disable
# provider          = "aws"                  # "aws" or "none" (agent.toml values only). Default: aws
                                             # when the EC2 metadata service answers, else none
# region            = "us-west-1"            # default: the metadata service's
# zone              = "us-west-1a"           # default: the metadata service's; spreads replicas,
                                             # places block volumes, ${node.zone}
# fault_domain      = "FAULT-DOMAIN-1"       # OCI; default: empty
# instance_id       = "i-0123456789abcdef0"  # default: the metadata service's
default_pids_limit  = 4096                   # processes and threads per container, unless the manifest
                                             # sets [security] pids_limit; 0 for no limit
default_host_ip     = "advertise"            # ports whose manifest sets no host_ip: "advertise" (the
                                             # node's address), "0.0.0.0" (every address) or an IP

[reserved]                 # kept back from scheduling for the OS, dockerd and the agent
cpu    = 0.25
memory = "384MiB"

[secrets]                  # how manifests' [secrets] references are resolved
aws_cli         = "aws"    # runs `aws ssm get-parameter` for ssm: references, with the instance role
# aws_region    = "us-west-1"   # default: the instance's region (EC2 metadata), else the CLI's default
file_dirs       = []       # directories file: references may read; empty disables file: references
timeout_seconds = 15       # per reference
files_tmpfs     = true     # file secrets on an in-memory filesystem at <data_dir>/secrets; false: on disk (development)
refresh_seconds = 300      # resolve file secrets again and rewrite changed ones; 0 never
cache           = true     # reuse the last value resolved for a reference when resolving fails at a start (memory only)

[discovery]                # service discovery DNS; see discovery.md
enabled     = false        # true: answer <service>.<domain> on listen_ip:53 and use it as containers' nameserver
domain      = "svc.valkvork.internal"
# listen_ip = "172.17.0.1" # default: the Docker bridge gateway (this node and its containers only)
# upstream  = ["10.12.0.2:53"]   # resolvers for other names; default: /etc/resolv.conf's nameservers
ttl_seconds = 5

[block_volumes]            # cloud disks on this node (docs/block-volumes.md)
enabled = false            # true: run workloads with block volumes (the block_volumes feature)
fs      = "ext4"           # filesystem for blank EBS volumes; mounted under <data_dir>/block/<name>
max     = 20               # attachment slots; Nitro allows ~28 attachments including network interfaces and root

[instance_metadata]        # containers' access to 169.254.169.254; see security.md#instance-metadata
block    = true            # reject it from the Docker bridge, except for manifests with
                           # [security] instance_metadata = true. Needs iptables and Docker's DOCKER-USER chain
iptables = "iptables"      # must drive the same backend as Docker (iptables-nft on Ubuntu 22.04)
bridge   = "docker0"

[host_volumes.pgdata]      # one table per volume manifests can mount by name
path      = "/data/pgdata"
read_only = false
# owner   = "101:101"      # optional numeric uid or uid:gid, applied at startup
# mode    = "0750"         # optional octal permission bits, applied at startup
```

When `owner` or `mode` is set, the agent creates the directory if it is missing and applies them at every startup, so an image that runs as a non-root user can write to the volume. Only the directory itself changes, never the files in it. Both must be numeric (`owner = "nginx"` is rejected, since names differ between the host and the image), and `--check-config` validates them. The agent refuses to change a symlink, a non-directory, or a protected path such as Docker's data directory.

`file:` references are off unless `secrets.file_dirs` lists directories: the agent runs as root, so a manifest could otherwise read any file on the node, such as the controller's TLS key. A file must resolve, after symlinks, to a path inside one of them. `--check-config` requires them to be absolute.

`data_dir` must be visible to the Docker daemon at the same path, because the agent bind-mounts alloc directories from it. On a normal Linux host it is. With Docker in a VM (Colima, Docker Desktop), use a path under your home directory, which those share.

## Environment

| Variable | Used by | Does |
|---|---|---|
| `RUST_LOG` | both daemons | Log level and filters (default `info`); logs are JSON lines on stdout |
| `VALKVORK_CONTROLLER_CONFIG`, `VALKVORK_AGENT_CONFIG` | daemons | Config path, instead of `--config` |
| `VALKVORK_ADDR`, `VALKVORK_ADMIN_TOKEN`, `VALKVORK_CA_FILE` | CLI | See [cli.md](cli.md) |

## On the Golden Image

The image's bootstrap renders both files from SSM Parameter Store at every boot, under `/etc/valkvork.d/`, and validates them with `--check-config` before use. See [deployment.md](../deployment.md#golden-image).
