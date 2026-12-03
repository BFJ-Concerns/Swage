# From a Linux source install to the paired gateway

The installed gateway has one root-owned placement manifest and one system
socket unit. The manifest selects the operator, data root and worker resources.
The active socket selects the bind address. The CLI prefix selects where the
person finds the command. The service always executes the installed binary.

## What the installer publishes

The release step in `just install` (or `just install-lan` for a private
network) builds the binary with the frontend embedded. Run Cargo and npm
under the operator account. The privileged step creates the worker account, runtime, data volume and
network configuration before it enables the socket.

```sh
just install
"$HOME/.local/bin/swage" gateway start
```

The default data root is `~/.swage` and the state home is `~/.local/state`.
For a fresh instance in another location, set `SWAGE_HOME` and, if needed,
`XDG_STATE_HOME` when running `just install`. The data root must be empty at
first installation. Project volumes are configured separately. The default
installation provides a managed scratch workspace for each general session.

| Resource | Custody and contents |
| --- | --- |
| `/usr/bin/swage` and the system units | A trusted build and its embedded UI, the placement supervisor service and socket, and the worker unit. Root controls these files, their ancestors and unit overrides. The person's CLI and browser profile also stay outside tool write reach. |
| `/etc/swage/placement.toml` | Root-owned, readable by the operator, with no secrets. Record the actual operator UID, primary GID, canonical data directory and explicit state home. The CLI reads this same file. |
| Worker account and runtime | The installer creates the unprivileged `swage-tool` account once and stages the worker executable, distribution tools, libraries and resolver in a root-owned runtime. It selects the default IPv4 uplink and a pool of unused private placement subnets. |
| Data and operator state | The installer creates a sparse ext4 volume under `/var/lib/swage/private` and a system mount dependency. The supervisor opens private policy under `swage/operator` in the operator's state home. |
| Reserved origin | Install the loopback socket as shipped. For an explicit LAN installation replace its single `ListenStream` via a root-owned drop-in (clear the list first). Keep `ReusePort=no`. Pair clients only at origins the installation controls for the lifetime of those pairings. |

The host needs the worker unit's systemd isolation directives (257 or later),
FUSE for managed exports, mount and namespace support, iproute2 and nftables.
Stage files under protected parents. Build from source and UI inputs held by
the person, including on reinstall. Publish the complete manifest atomically
after accounts, mounts, runtime and units are ready. Reload the system manager
and enable and start `swage-placement-supervisor.socket` last. A retry reuses
the same identities, exports and private state. Take LAN settings from the
operator’s installation choices. Data-root defaults cannot widen the bind.
A failed reservation reports the bind error and leaves bootstrap closed. Ordinary gateway stop,
restart and binary replacement retain the socket.

## Custom exports and network

To supply your own layout and register project volumes, pass a manifest
explicitly. This example uses operator UID/GID 1000. Prepare empty
mountpoints for the data root and projects.
Each backing directory lives on its own filesystem under a root-owned 0700
parent. Its contents belong to the operator. The supervisor mounts the
operator views and projects individual grants from them, including session
scratch within the data root. File-backed volumes on a
fresh single-disk host can supply these filesystems. Make the backing mounts
and runtime directory available before activation, including after reboot.

```toml
operator_uid = 1000
operator_gid = 1000
operator_home = "/home/river"
operator_state_home = "/home/river/.local/state"
data_directory = "/home/river/.swage"
runtime_directory = "/run/user/1000"
tool_uid = 62001
tool_gid = 62001
tool_runtime = "/usr/lib/swage/worker"

exports = []

[[managed_exports]]
visible = "/home/river/.swage"
backing = "/var/lib/swage/private/data"

[[managed_exports]]
visible = "/home/river/projects"
backing = "/var/lib/swage/private/projects"
operator_only = []

[uplink]
interface = "eth0"

[[uplink.subnets]]
ipv4 = "192.0.2.0"
```

Resolve account IDs, uplink and unused subnets on the installation host.
When the driven browser is installed, register its root-owned executable in
the manifest’s `chromium.default` slot and give it a separate profile.
Supply forwarding, DNS and one subnet per concurrent open-network placement.
Keep both backing volumes disjoint from operator state and installed programs.
The worker has no raw path to either volume. A registered export sets the
maximum available access. A session still needs its own grant. Granting the
whole data root exposes ordinary data there, including its database. Policy,
remembered affirmative answers, pairing credentials, profiles and control
sockets stay in protected storage. Relaxing the per-turn sandbox keeps the
separate tool UID, projected files and private network for local execution.
[Worker placement](placement.md) · [Mixed project trees](mixed-tree.md)

For a custom layout, run `just install manifest="$PWD/placement.toml"` as
the operator. Add `manifest="$PWD/placement.toml"` to `just install-lan`
for a private-network installation with the same layout. Later installs
reuse `/etc/swage/placement.toml` unless you supply a manifest.

Before publishing a custom manifest, match the account in the unit with the manifest's UID
and GID, and prepare a worker runtime compatible with the installed build.
For example, use a minimal root of the same distribution under
`/usr/lib/swage/worker`, with `/usr/bin/env`, a shell, Git, Python and their
libraries. Provide `/etc/resolv.conf` inside it with DNS reachable from the
tool uplink. The installer publishes the Swage executable in this root's
`usr/bin` and in `/usr/bin` on the host. The runtime and those directories must
be root-owned. Provision an optional separate `swage-codex` account only for
a manifest that configures the protected Codex runtime.

## Starting either way

The installed CLI calls `placement_supervisor::launch::InstalledGateway::select`
before loading service defaults, recovering a PID or probing an address. Supply
`SWAGE_HOME` only when explicitly selected. An explicit root and bind must
match the installation. Report a missing provision or inactive socket with
the installation step needed to correct it. A failed installed start ends
there.

| Command | Action after selection |
| --- | --- |
| `swage gateway start` | Connect to the selected socket address to activate the service. Wait for this installation's gateway to be ready, print its address, then return. |
| `swage gateway start --foreground` | Activate and wait through the same path. Follow this service invocation's output and exit status. On interrupt, request graceful shutdown of the attached generation. |

In this example both commands reach `http://127.0.0.1:3000`. The system
manager passes its listener to the root supervisor. The supervisor starts
the installed binary as UID 1000 and hands its listener and pinned policy
directory to that gateway generation. Once the worker setup is verified and
private policy is open, the gateway binds the protected bootstrap socket.
For readiness, wait for that socket under the selected state home and data
root and for health at the selected address. Service failure or timeout ends
the wait. Keep startup probes credential-free.

`swage gateway pair` uses the selected installation's private socket to issue
a one-time code. The browser redeems it at the reserved origin serving the
embedded UI. The CLI redeems it at that same origin and keeps its pairing in
private state. Grantable runtime metadata, an alternate dev frontend and a
public health reply cannot select a destination for operator proof.
