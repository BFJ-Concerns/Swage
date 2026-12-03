# Resources for the first paired gateway

The installer and the isolated source launcher both supply
[FirstRunResources](../src/first_run.rs) to the placement supervisor. The
person selects a data root and bind. The launcher supplies authority from
outside that root. Starting in the foreground changes who waits for the
gateway, with the same resource handoff as a background start.

| Input to the supervisor | Source and lifetime |
| --- | --- |
| Registered tool worker | The provisioner resolves the operator and worker IDs, stages the runtime, registers grantable exports and prepares the default Open uplink. It keeps their owners alive through the last placement. |
| Reserved TCP listener | The socket owner binds once with port sharing off and retains the original across gateway stops, crashes and upgrades. The supervisor receives a duplicate. The private registration identifies the concrete client origin served on that listener, including for a wildcard LAN bind. |
| Open policy directory | The launcher opens the operator-owned 0700 policy directory in the canonical data root's installation slot under the private state home. It pins that directory before starting the child. |

The supervisor calls `serve_generation` with its child's PID and the two
private Unix listeners for origin handoff and placement. The existing peer
and pidfd checks bind the descriptors and placement leases to that gateway.
Pairing opens only after the gateway adopts the listener, verifies placement
and opens private policy. The CLI issues codes over the private bootstrap
socket. Paths, ports and PIDs in grantable data cannot select where a client
sends operator proof.

## Standard installer

On a clean host, `just install` takes the operator's trusted build with the
frontend embedded. The privileged installer derives the operator from the
invoking login, resolves or creates the dedicated `swage-tool` account
with its own group and no supplementary groups, and stages the build in both
the protected service location and the read-only worker runtime. Populate
the runtime from trusted distribution files, including the shell, Git,
Python, loader, libraries, CA roots and reachable DNS configuration. Keep
build scripts and package-manager hooks under the building user's identity.

The installer provisions the private operator slot and managed data export,
detects the outbound interface and allocates unused placement subnets. It
prepares forwarding, routing and control-address exclusions for Open
placements. Once the runtime, mounts and units are ready, it atomically
publishes the generated `Installation` at `/etc/swage/placement.toml`
under root custody and activates the socket. The default bind is loopback.
A private-network installation uses the bind the person selected. Reinstallation reuses
the protected registration, data, policy and reservation.
[Installed layout and socket activation](first-run.md)

## Worked isolated source start

On a Linux host without a system installation, build with the frontend embedded.
The host needs Python 3.12 or newer, FUSE, OverlayFS in a user namespace,
iproute2, nftables, slirp4netns and the `newuidmap` and `newgidmap` helpers.
The operator's login needs delegated subordinate UIDs and GIDs. The source
data root needs a filesystem that can back a rootless overlay.

```sh
set -eu
umask 077
just build-dev-embedded
trial=$(mktemp -d "${XDG_RUNTIME_DIR:?}/sw.XXXXXX")
export SWAGE_HOME="$trial/data" XDG_STATE_HOME="$trial/state"
target/debug/swage gateway start --port 0
target/debug/swage gateway pair
```

Open the printed `http://<reservation>.localhost:<port>` address and enter
the pairing code. The keeper reserves both loopbacks and remembers its
own credential across gateway restarts. Use the same browser profile after
a keeper replacement and open the newly printed address to pair again.

- **Identity.** The keeper reserves subordinate UID and GID pairs for its
  namespace supervisor and tool workers. The gateway keeps the login's
  identity and verifies its supervisor as root inside that namespace. Each
  worker enters the projected mount view and its own PID, IPC and network
  namespaces. The worker drops supplementary groups and capabilities and
  sets no-new-privileges before exec.
- **Runtime and storage.** The keeper stages the executable and distribution
  runtime outside the data root. The supervisor overlays the data volume in
  its mount namespace and presents mediated grants into each worker view.
  The underlying data survives a restart. Pairing, policy, control sockets
  and browser profiles stay outside every export. Use a
  [custom managed export](first-run.md#custom-exports-and-network) for a
  project outside the source data root.
- **Network.** The gateway keeps host networking for local providers. For
  Open workers, the supervisor configures a private slirp4netns uplink with
  host loopback disabled and filters access to host interface addresses. The
  worker connects only through its private network. Restricted and proxy
  policies keep their existing placement semantics.
- **Lifecycle.** Foreground and detached starts attach to the same keeper.
  `gateway restart` replaces the gateway while keeping its origin. A normal
  `gateway stop` leaves that reservation alive. `gateway stop --force`
  retires the source keeper and its pairing. A later start owns a fresh
  hostname and proof, including when the port is reused.

Both paths project only the session's effective grants. A whole-data-root
grant includes ordinary data and the database. A sandbox relaxation changes
per-turn confinement within those grants. In both cases the worker identity,
protected runtime, private policy and pairing store, mediated exports and
control-network exclusions still apply, including through filesystem aliases.
Only the person's authenticated gateway controls can change a relaxation or
preset.

If preparation fails, report the missing resource before serving the UI or
opening bootstrap. Release partial allocations and preserve any existing
installation and reservation on retry. An invalid installed registration
ends the installed start.
