# Codex on a paired gateway

The installation supervisor owns two processes with different filesystem views.
The gateway's shared `AppServerSupervisor` holds the provider process lease.
A turn holds its workspace executor lease. Account and model requests use the
shared connection even when there is no turn.

| Process | Installation supplies | Lifetime |
| --- | --- | --- |
| App Server | Verified CLI distribution at `/opt/swage/codex`, private writable state at `/var/lib/swage-codex`, provider egress and its call socket | One lazy instance per gateway generation |
| Workspace executor | Same read-only distribution, the turn's projected grants at their effective access, working directory at `/work`, private tool home and call socket | One effective turn policy |

The two entry points run **inside** the supervisor's completed views. Select
the release from the trusted installation record. Copy its binaries, helpers
and libraries into a supervisor-owned generation, verify the private copy
against the recorded digest, and mount that same immutable generation. Keep it
pinned until its last lease closes. Take the version from that record if known.
Code selection, version discovery and the state path all belong to the
supervisor. Configuration under the grantable data root has no launch authority.

Give the service its own unprivileged account and private PID, mount and network
namespaces. Keep a gateway-owned mode-0700 state directory outside every
export, including aliases. ID-map its owner to the service UID at
`/var/lib/swage-codex`. The gateway's existing file-secret reader can then
follow refreshes of the mode-0600 `auth.json` at its protected host path.
Thread files survive process replacement on the same volume.

Mount an empty read-only `/work` in the service. The executor runs as the tool
account with the workspace mounted there. Its view excludes the service's
state volume. Both views exclude operator policy and pairings, browser
profiles, session sockets and network routes to the paired origin. Inherit only
the unit's standard descriptors. Keep executable configuration, plugins and
launch hooks used by the service under installation control.

## One thread using a workspace

1. In the service view, call `exec_app_server` with the worker-side call socket
   at `WorkerStartup::CALL_SOCKET`. It connects and execs the pinned binary with
   the socket as stdin and stdout. Exec preserves the connecting PID. The
   gateway acquires the authenticated call stream and lease together, checks
   the UID and PID supplied by the supervisor, then calls `connect` once.
   Keep the lease alongside the initialised client in `RunningServer`. Race
   handshake and RPCs against lease loss, subject to the supervisor's startup
   deadline. Feed exit and restart into its existing backoff and runtime events.
2. Acquire the current turn's placement and call `exec_workspace_executor`
   there with its private call socket. The gateway adopts this authenticated
   stream in the same way. The supervisor binds an ephemeral listener on the
   **service's** loopback and hands its descriptor to the gateway with the
   executor lease. The gateway generates a fresh bearer for that lease and
   checks it on each WebSocket upgrade. Relay each JSON text message as one
   compact JSON line, and each line back as one text message, in order in
   both directions. The relay URL and bearer stay out of model input and
   request records.
3. Use `/work` as the thread cwd. Start a persistent thread with its existing
   tools and `environments: []` (no default executor), or resume the stored
   vendor thread ID. Register the executor once per lease. Bind every
   `turn/start` to it before recording and sending the request, including
   after resume and on a structured-output retry.

   ```rust,ignore
   let workspace = WorkspaceEnvironment::register(
       &server.client, lease.placement_id().to_string(), relay_port, &bearer,
   ).await?;
   workspace.bind_turn(&mut turn_params);
   server.client.request("turn/start", turn_params).await?;
   ```

   The gateway supplies the existing grant-based read-only or workspace-write
   policy, using executor-visible paths for writable roots. An unrestricted
   session still confines native Codex writes to the granted workspace.
   Keep each approval, notification, interrupt and bridged tool call with the
   thread and turn that own it. Swage tools go through that turn's dispatcher.
4. On turn completion, cancellation or a grant change, close the relay,
   invalidate its bearer and release the executor and descendants. A stale
   environment ID cannot reconnect to a later placement. Other threads and
   account RPCs keep their shared service. On service loss, invalidate its
   environment registrations and fail in-flight work. The replacement service
   initialises once against the same private state and resumes by stored ID.

The installation must support the CLI's `environment/add` and per-turn
`environments` interface. Model-directed commands and file operations must
be confined to that turn's executor, including when other environments are
registered. Local hooks or extensions with the service's authority cannot
be selected by workspace content. Failure to acquire, authenticate or bind
the required environment ends the operation. A paired gateway may leave Codex
unavailable. It must never fall back to spawning a configured host command or
executing the turn in the service's local environment.
