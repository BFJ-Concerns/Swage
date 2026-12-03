# Git for a leased worker

Run Git that opens a repository as the tool UID in its placement. This
includes worktree add, inspection, restore and removal, even when the gateway
initiated the operation. The installed entry point is `/usr/bin/git` in the
supervisor's read-only tool runtime. The verified grants cover both worktree
and Git metadata at their projected paths. Repository config, hooks, filters
and child processes have the worker's filesystem and network access.

## Where Git gets the operator's settings

The gateway's Git role uses `host-programs/git/default` in the protected
installation catalogue (`HostProgram::Git => ("git", None)`). Provision it
with the same lifetime and executable checks as the other host programs.
The gateway runs Git as the operator only for a fixed broker operation.
The root supervisor provisions resources and does not run Git on tool data.

Under the supervisor-verified policy directory the Git broker uses this layout.

```text
git/
  empty/                         empty working directory for host helpers
  home/                          private home for the operator's Git helpers
  placements/<placement-id>/config
```

The profile is a flat Git config generated at placement from the operator's
protected system and global configuration. Resolve directory-conditional includes
against the repository path established by the protected workspace binding.
Read each source and include from protected storage. Keep the selected helper
programs, signing keys, their backing objects and ancestor names beyond worker
writes through every alias. Omit include directives from the resulting profile. A missing operator setting stays unset. A missing or unverifiable
profile cannot serve a lookup or signature.

Publish one private profile for the supervisor-issued placement ID and keep
it immutable until the lease closes. Two workers under one workspace grant
can have different repository bindings. Make any keyring and agent
connections the helper needs from the protected operator session. Inside the
view, supply the operator's ordinary Git settings, including author identity
and signing defaults, in a read-only projection. Replace host authentication
and signing settings with the installed worker adapters. Key files, helper
stores, host-only commands and operator sockets stay outside. A configuration
that requires signing must fail the Git operation if signing is unavailable.

## One credential lookup

A gateway handling a turn with a verified project grant acquires a tool
placement. For a placement authorised for Git services, include
`PrivateBridge::Git` in its startup bridge set. Its `socket_name()` is
`swage_protocol::sandbox::git::SOCKET_NAME`. The supervisor binds this Unix
stream listener under the private placement directory and projects only the
socket at `/run/swage/git.sock` in that worker. Keep that endpoint out of
every other view and grant, including placements running under the same UID.

For a proxied placement the supervisor sends `Placed`, then the call,
egress and Git listeners in that order on the authenticated control
connection. Each listener occupies one marked SCM_RIGHTS message. With open
networking the Git listener immediately follows the call listener. At the
Git entry in the agreed sequence the gateway calls
`placement.receive_git_listener(&supervisor).await?`. This adopts the
close-on-exec descriptor and checks the listening socket type and exact
placement pathname. Keep it with its lease through Ready and all calls.
A missing or mismatched descriptor fails acquisition.

For a fetch from `https://forge.example/team/repo.git`, the worker's Git
helper opens its projected socket and sends this length-prefixed JSON request.

```json
{"credential":{"protocol":"https","host":"forge.example","path":"team/repo.git","username":null}}
```

The gateway checks the connecting helper's kernel UID against the placed
tool UID. The per-placement endpoint distinguishes workers that share that
UID. Attribute the request to the listener's session, turn and workspace
grant. Admit each operation under the live lease and effective policy. Validate these fields as a single HTTP(S) credential
context, including rejecting line breaks and NUL bytes, before writing them to
the helper's stdin. `git_credential_fill(placement_id)` constructs the fixed
`git credential fill` command in the empty directory using only this
profile. The configured helper's host and path matching governs the answer.
Record the destination and outcome before returning `GitReply::Credential`
to the requesting Git helper. Operator pairing credentials and Swage's
governed secret store are never sources for this lookup.

The signing adapter uses the same listener and framing with
`GitRequest::Sign`. Match the supplied key and format to the profile's
configured signer and restrict SSH signing to the Git namespace. The key
identifier in the request is comparison data. Only the profile can select
a host executable or key file. Resolve relative paths in protected operator
configuration before launching the host signer. Return `GitReply::Sign` with the signature or
a refusal. The audit identifies the lease, turn, signing key and outcome.
Keep credential values, signing payloads and helper output out of logs.

A denied operation or failed audit releases no material.

Use a bounded exchange deadline and the protocol's request and reply size
limits. Lease loss, cancellation or grant revocation closes the listener
and accepted streams and cancels outstanding helper processes and their
descendants. Order release of a reply against revocation so an exchange
already accepted cannot deliver material under a withdrawn grant. Remove the private
profile once the lease and its helpers have stopped. A resumed worker
acquires a new lease from current policy.
