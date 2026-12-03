# Projecting a tool placement

## Installation

`swage-placement-supervisor.socket` owns the listening address.
`swage-placement-supervisor.service` reads the root-owned
`/etc/swage/placement.toml` and starts the gateway with the operator's UID
and primary GID. The gateway uses the installation's data and runtime
directories. The manifest selects the runtime, registered exports and
network resources available to the separate `swage-tool` account.

```toml
operator_uid = 1000
operator_gid = 1000
operator_home = "/home/operator"
data_directory = "/home/operator/.swage"
runtime_directory = "/run/user/1000"
tool_uid = 62001
tool_gid = 62001
tool_runtime = "/usr/lib/swage/worker"
control_aliases = ["198.51.100.10"]

[[exports]]
visible = "/srv/project"
backing = "/run/swage-launch/exports/project"
access = "write"

[uplink]
interface = "eth0"

[[uplink.subnets]]
ipv4 = "192.0.2.0"
ipv6 = "fd42:5::"
```

Supply the UID and GID of the installed `swage-tool` account. Each uplink
subnet entry reserves one concurrent placement. Configure control aliases
with the routed IP addresses for the installation's control endpoints.
Provide the installed worker binary, its dependencies and resolver in
the root-controlled runtime. Keep gateway, CLI and browser custody files
outside the registered exports.

## Private gateway policy

An installation can set `operator_state_home` to an existing canonical
state directory. The supervisor provisions the installation's policy
directory in it and hands an open directory descriptor to the gateway
with the reserved listener. The gateway applies that store's security
overrides and uses its private database for preset confirmations. Once the
worker unit and the directory handoff are verified, the gateway serves pairing
codes over the installation's private Unix socket. Use the same state home
for the installation's local CLI. Run `swage gateway pair` there to obtain a
one-time code for the browser or another client.

The state directory and the managed export trees must be disjoint.
Direct exports use a different backing filesystem from the state
directory. The supervisor checks the existing ancestors and the mode
and ownership of the installation directories before giving the
gateway the descriptor.

## Codex runtime

An installation with private operator state can also install
`swage-codex-app-server@.service` with a separate unprivileged `swage-codex`
account. Register the trusted distribution in the supervisor's configuration.
The manifest lists the SHA-256 digest of each executable, helper and library
the release needs. Use the applicable lower-case digests from the installed
release.

```toml
[codex]
directory = "/opt/swage/codex"
service_uid = 62002
service_gid = 62002

[codex.sha256]
"bin/codex" = "<digest>"
"bin/codex-exec-server" = "<digest>"
"bin/codex-code-mode-host" = "<digest>"
```

The supervisor verifies a private copy and mounts it read-only. It gives the
App Server its own namespace and id-maps the installation's persistent
`codex-state` directory into it. Account and model-list requests use this
service. Each turn and its retries bind a separate leased workspace
executor, using a bearer on a relay in the App Server's private loopback.
Installations without that runtime report Codex as unavailable. Provider
configuration cannot launch a host command on a supervised gateway.

## Placement request

The gateway sends a [PlacementRequest](../../swage-protocol/src/sandbox/placement.rs)
on a fresh, private connection to the root supervisor. Only the gateway
generation the supervisor launched can acquire a placement. This request places
a tool IPC worker with recorded network access.

```json
{
  "worker": "tool",
  "working_directory": "/srv/project",
  "grants": [{"path": "/srv/project", "access": "write"}],
  "network": "proxy",
  "settings": {
    "shell_timeout_secs": 12,
    "max_output_bytes": 4096,
    "tool_output_directory": null
  }
}
```

The supervisor builds `root`, `net` and the worker endpoint under its own
`/run/swage-launch/<uuid>`. It selects the unit, tool UID and root-owned
runtime from installation state. The tool UID differs from root, the gateway
and the operator and runs without capabilities or operator groups. It sends the placed reply and the listening
descriptors only after the view is complete and the worker started. The open
control connection owns the lease, including while waiting for worker Ready.
A cancelled acquire closes that same connection. On release, stop and reap
the whole worker cgroup before dismantling its resources. Keep each partial
acquisition on the same cleanup path. The ID identifies the placement in
the record; it grants no right to join or release one.

## Supplying this worker's settings and egress

At acquire, the gateway constructs `WorkerSettings::from_turn` with the
effective tool configuration and the projected output directory for this
turn. An output directory must already be writable in the view. The
gateway keeps its session policy, provider configuration and credentials.

For the request above, `request.worker_startup()` yields the settings and
one bridge, `egress_proxy`. Before launching the unit, the supervisor writes
that value as JSON at `WorkerStartup::PATH` in the private root, readable by
the worker. The file and its parent are root-owned and read-only to the
worker. The placement's network has only private loopback. The supervisor
binds a Unix stream listener beside `worker.sock` at `egress.sock`,
sets its group to the tool group and its mode to 0660, and mounts that
socket alone at
`PrivateBridge::EgressProxy.worker_path()` inside the view.

The unit starts the installed `swage --leased-tool-worker` in `/work`.
It reads the startup record before Ready. The native file tools take the
record's typed grants after the gateway checks location and attachment
authority. Here shell commands get 12
seconds, shell and file output are capped at 4096 bytes, and the shell's
HTTP proxy points to the worker's loopback bridge.

On the authenticated lease connection, the supervisor sends `Placed`,
the call listener, then the egress listener. Each descriptor occupies one
SCM_RIGHTS message with the existing listener marker. Both ends derive the
sequence from the same request. Open and None send only the call listener.
The gateway takes all descriptors with MSG_CMSG_CLOEXEC under the acquire
deadline before waiting for Ready. The second descriptor starts the
gateway’s egress service.

```rust
let egress = EgressService::for_placement(
    descriptor::receive(&supervisor).await?,
    &placement.directory(),
    turn_egress,
    control_aliases,
)?;
```

Here `turn_egress` is the gateway's `EgressSetup` for the requesting
session and turn. The service checks the listener's kind and placement
pathname. A command connects to loopback, the bridge forwards to
`/run/swage/egress.sock`, and the gateway proxy decides and records the
destination before forwarding. Operator control destinations must be
excluded at the proxy's outbound connection as well as in the worker's
network. Keep the service guard with the lease through each call. A
refusal, incomplete handoff, failed Ready or loss of the lease closes the
descriptors and drops the guard, stopping the listener and its tunnels.

## A Python process on the same lease

For `{"python":{"runtime":null}}` as the placement's `worker`, the fixed
unit entry point reads `WorkerStartup.program` inside the completed view.
As the tool account it selects the installation's default interpreter,
supplies the shipped `resources/worker.py` bootstrap on stdin and sets
`SWAGE_PYTHON_WORKER_SOCKET=/run/swage/worker.sock`. An explicit runtime
selects an interpreter or bundle in the installation's read-only runtime.
An unavailable selection fails the acquire. Interpreter probes also run
inside the placement. The program that connects is the process whose
termination the supervisor reports. The supervisor tracks that process
through handoff and supplies its PID in `Placed`. The gateway matches it
against the kernel credentials on the call socket before reading Ready.

The gateway's [Python adapter](../../swage-python/src/worker_host/leased.rs)
takes the accepted call socket through its ordinary Ready exchange. The
driver owns the returned handle while executing Python. Its lease identifies
the placement and the kernel-reported peer PID for the record. Dropping the
driver releases the placement even in the middle of a call. To stop it and
observe the outcome, consume the lease with `cancel()`.

The supervisor watches the program and the lease concurrently. Either
program exit or gateway write-side EOF starts cgroup cleanup. Once the
cgroup is empty and the placement resources are released, the supervisor
writes the program's exit report (for example `{"exited":{"code":0}}`)
on the control connection and closes it. A lost connection without a
complete report leaves the exit status unknown.

The unit retains its status until stopped. The supervisor holds a pidfd
for its main process and reads that process's exit from the service
manager before retiring the unit. Each program takes over the launcher
through exec, so the call peer and the reported PID identify the same
process.

A plugin placement selects an installed name and revision. The unit runs
the pinned manifest's command and arguments inside the view and supplies
the same socket under `SWAGE_PLUGIN_SOCKET`. Its session driver keeps the
lease alongside its existing request router. Reuse requires the same
session, revision and effective placement policy. Session stop or a change
of boundary releases the lease.

## A writable project with operator storage mounted inside it

In this layout the host presents a project volume at `/srv/project` and a
separate operator filesystem at `/srv/project/operator`. The supervisor
retains a private mount of the project volume at a root-controlled export
point. Only grantable data live on that volume. Its root is owned by
`root:1000`, mode `3770` (setgid and sticky). The directory underneath the
operator mount is empty, owned by root and mode `000`. Ordinary files on the
project volume belong to the operator, UID and GID 1000.

After resolving the request with the operator's access, match the pinned
directory to the registered project root by filesystem and inode identity.
An alias of the operator volume has no export. The two volumes cannot share
a hard link. The backing mount has private propagation, so the host's mounts
never propagate to it. FD 4 holds the resolved request directory. Both
mountpoints are empty directories in the supervisor's private staging tree.
The worker starts with this tree as its root.

```sh
set -eu
exec 3</run/swage-launch/exports/project
test /proc/self/fd/4 -ef /proc/self/fd/3
mount --internal-only --no-canonicalize --no-mtab --bind \
    --map-users 0:0:1 --map-users 1000:62001:1 \
    --map-groups 0:0:1 --map-groups 1000:62001:1 \
    -o rw,nosuid,nodev /proc/self/fd/3 "$placement/root/srv/project"
exec 3<&- 4<&-
mount --rbind "$placement/root/srv/project" "$placement/root/work"
```

Place grants at their absolute paths in the worker tree so git and other
consumers can resolve their references. A read-only child of a writable
grant stays read-only through every alias. Assemble the protected runtime,
exclusions and nested grants before aliasing the finished directory at `/work`.

The ID map lets tool account 62001 edit an operator-owned `0600` file and
create files as 1000 on disk. Root ownership of the sticky parent and
reserved entry prevents the tool from replacing `operator`. Symlinks resolve
inside the worker root. The host operator mount is absent even from a
recursive walk. A read grant uses the same map with `ro`. Keep the protected
runtime, configuration, profiles and control endpoints out of every export.

The separate volume is what makes a whole-directory bind valid in this
example. For a mixed host tree, construct the shared ancestors in the view
and project only eligible pinned children. Creating or renaming entries in
a writable mixed parent needs mediated directory operations that reserve the
protected names and their ancestors. If the backend cannot represent the
requested rights and exclusions together, refuse the placement. A pathname
check followed by a bind of the host directory loses that distinction.

## A private network with outbound routing

This worked Open placement uses a veth pair, a private loopback and source
NAT. In this example the host routes ordinary traffic through `uplink` and
all operator control listeners terminate on the host. Installation supplies
forwarding for each available address family and permits this traffic in
the host firewall. The lease allocator reserves the interface names, table
name and unused point-to-point subnets (example values below). Prepare the
rules before either end of the link comes up.

```sh
set -eu
install -m 0600 /dev/null "$placement/net"
ip netns add sg42
ip link add sg42h type veth peer name eth0 netns sg42
mount --bind /run/netns/sg42 "$placement/net"

nft -f - <<RULES
table inet swage42 {
    chain host_input {
        type filter hook input priority filter; policy accept;
        iifname "sg42h" icmpv6 type { nd-neighbor-solicit, nd-neighbor-advert } accept
        iifname "sg42h" drop
    }
    chain transit {
        type filter hook forward priority filter; policy accept;
        iifname "sg42h" ip saddr != 192.0.2.2 drop
        iifname "sg42h" ip6 saddr != fd42:5::2 drop
        iifname "sg42h" oifname != "$uplink" drop
        oifname "sg42h" ct state { established, related } accept
        oifname "sg42h" drop
    }
    chain translate {
        type nat hook postrouting priority srcnat; policy accept;
        iifname "sg42h" oifname "$uplink" masquerade
    }
}
RULES

ip addr add 192.0.2.1/30 dev sg42h
ip -6 addr add fd42:5::1/126 dev sg42h nodad
ip -n sg42 addr add 192.0.2.2/30 dev eth0
ip -n sg42 -6 addr add fd42:5::2/126 dev eth0 nodad
ip link set sg42h up
ip -n sg42 link set lo up
ip -n sg42 link set eth0 up
ip -n sg42 route add default via 192.0.2.1
ip -n sg42 -6 route add default via fd42:5::1
```

Supply the uplink's reachable DNS resolver in the worker's `/etc/resolv.conf`.
The tool can fetch from a forge or registry and receive replies. Binding a
port affects its own namespace. The input filter drops connections to host
listeners. The tool's loopback reaches its own services. If a control endpoint
is forwarded or reachable through an external alias, exclude its routed
destination in the forward chain as well. The grant-specific git
credential bridge remains a private Unix endpoint.

None uses just the private loopback. Proxy adds the gateway's private egress
bridge to that view. Neither needs the veth. On release remove the host
veth before its filter, unmount the namespace pin, delete the namespace
name and release the addresses. An interrupted setup retains its filters
until the link is gone.
