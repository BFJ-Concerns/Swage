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

On a Linux host with no Swage installation, use a source build made before
granting a worker access to the checkout. This example uses a throwaway login
runtime directory, an empty data root and a separate private state home.

```sh
set -eu
umask 077
just build-dev-embedded
trial=$(mktemp -d "${XDG_RUNTIME_DIR:?}/sw.XXXXXX")
export SWAGE_HOME="$trial/data" XDG_STATE_HOME="$trial/state"
mkdir "$SWAGE_HOME" "$XDG_STATE_HOME"
install -m 0500 target/debug/swage "$trial/swage"
"$trial/swage" gateway start --host 127.0.0.1 --port 0
"$trial/swage" gateway pair
```

Open the printed loopback address in a fresh operator browser profile for
this run and redeem the code there. The launcher prepares these resources
without writing system units or creating a host account.

- **Identity.** Use a private Linux user namespace with mappings installed by
  `newuidmap` and `newgidmap`. For example, for login 1000:1000 and a
  delegated range beginning at 200000 for both IDs, map namespace 1000 to
  host 1000 for the gateway, 0 to 200000 for the supervisor and 62001 to
  200001 for tools. Allocate the subordinate identities exclusively while
  in use. The gateway authenticates its supervisor as root in this namespace.
  The supervisor starts workers from the staged runtime in private mount,
  PID, IPC and network namespaces and reaps the entire placement on lease
  loss. Empty capability and supplementary group sets and no-new-privileges
  apply to relaxed workers too. The host needs user namespaces, delegated
  IDs and the mapping helpers.
- **Runtime and storage.** Stage the private Swage executable and the same
  trusted distribution runtime in a supervisor-owned tree. The worker sees
  its read-only runtime, private home and temporary space, and projected
  grants. Build the runtime from protected inputs before exposing the first
  writable grant. Restart from the staged executable. In the gateway's
  mount namespace present a managed export at
  `$trial/data` backed by a fresh private filesystem. The state slot under
  `$trial/state/swage/operator`, bootstrap socket, CLI and operator browser
  profile are outside every export. Keep the driven browser profile separate.
- **Network.** Give the supervisor's private router namespace a rootless
  uplink (for example, a `slirp4netns` TAP with host loopback access
  disabled). The gateway keeps its host-side network for local providers.
  Allocate a worker subnet on that router, route and translate
  outbound traffic and supply the TAP's DNS relay. Apply placement filters
  before enabling the link, excluding host and forwarded control addresses
  on every routed family. Each worker has its own loopback.
- **Origin.** An operator-side keeper binds `127.0.0.1:0` on the host,
  records the assigned address in the private slot and supplies the open
  listener to the namespace supervisor. Both start modes attach to this
  keeper for the selected root. It retains the reservation while the CLI or
  browser pairing can be used. On disposal, stop the workers and gateway,
  retire the credentials and discard the run's browser profile before
  releasing the origin. Loss of the reservation ends that pairing lifetime.
  A new keeper uses a fresh origin, credentials and profile.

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
