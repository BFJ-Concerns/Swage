# A writable project containing protected directories

The supervisor presents one mediated filesystem for the placement. Mount its
root at the project's absolute path in the worker namespace. For this view,
make `/work` a supervisor-owned symlink to the projected working directory.
Both spellings reach the same mount, including for a rename between them.
Shell, Python, plugins and native file calls all use this view.

## Supervisor and filesystem interface

The supervisor resolves the working directory and effective grants with the
operator's access. It passes the root grant, all pinned grants, read-only
boundaries and its own operator exclusions to `MixedTreeServer::project`.
Boundaries can narrow a grant and confer no access by themselves. The
returned lease provides a descriptor for the projected root and keeps the
filesystem alive until the worker stops. Backing descriptors, raw exports
and the control endpoint stay in the supervisor's namespace.
[Projection interface and entry rules](../src/launcher/supervisor/view/mixed.rs)

A userspace filesystem (FUSE) can implement this interface. It serves requests
by node handle and single-component name, with the operator's filesystem
permissions as the upper limit. Creation and rename update the backing
directory under the operator's identity. Each request checks the object and
any names it would change.

- **Access to an object.** Resolve symlinks in the worker namespace. Identify
  backing objects by filesystem and inode with a live pin (or a filesystem
  handle with generation). A bind mount can give the same object another mount
  ID. Intersect the effective grant with the strictest protection on the
  object through any alias. Only a writable result permits mutation, including
  truncation, metadata updates and writable mappings. A hidden result supplies
  neither a directory entry nor a handle.
- **Changes to names.** Reserve the slot for each boundary and each ancestor
  leading to it, keyed by parent identity and basename. Other names in that
  same parent remain usable. Classify both ends of a rename, including an
  existing destination, in one transaction. Link creation also needs write
  authority over the source object. An exchange needs permission to move both occupied
  entries in both directions. Forward only operations the server mediates.

In the worked layout the server owns directory mutations for the export,
including host-side edits through its operator view. Under the
same namespace lock it maintains a parent/name index, computes each inode's
ceiling from all its links and ancestor protections, and performs the
descriptor-relative edit before releasing the lock. A regular file with more
links than the index accounts for has unknown provenance. Resolve a registered
bind alias to the existing node and refuse unregistered mount crossings.
Directory moves and links must preserve descendant protections. Pinning a
parent alone does not stabilise its children.

The index must cover the protected objects before the view is published.
Changes that would tighten rights on an issued handle or cached mapping
require quiescing the affected placements before changing the index. A backend
without stable backing names or complete alias information must withhold the
affected object or refuse the placement. A one-time scan of a concurrently
writable host tree cannot establish these conditions.

## Registering an installation-managed project

Use a backing filesystem whose only ordinary writable entrance is the
operator mount. Put the raw tree under a root-owned 0700 parent and give
its files their ordinary operator ownership. The visible directory is an
empty mountpoint. The supervisor mounts the operator view before starting
the gateway.

```toml
[[managed_exports]]
visible = "/srv/project"
backing = "/srv/swage-private/project"
operator_only = ["/srv/project/operator"]
```

Each operator-only entry exists when the export starts. The supervisor
reserves the entry and the directories leading to it. Read-only grants
come from the placement request. Direct exports and managed backings use
separate filesystems, so a direct mount cannot supply an alternate route
to a managed object. The supervisor refuses a view whose grants would
overlap a fixed runtime path or exceed a registered export.

## Worked layout

All entries below live on one host filesystem. The effective grant covers
`/srv/project` for writing. Its `reference` attachment is read-only and
`operator` is reserved by the installation. The server pins all three roots.
For the project directory, `reference` and `operator` are reserved slots.
Listings show `reference` alongside ordinary entries and omit `operator`.

| Operation | Decision and backing effect |
| --- | --- |
| Create `/work/draft` | The parent is writable and the slot is vacant. Create the file in the backing project. |
| Rename `/work/draft` to `/srv/project/result` | Both parents name the same projected node. Move the ordinary entry with one backing rename. An ordinary writable destination can be atomically replaced. |
| Read `/srv/project/reference/guide` through a symlink in `/work` | The target is the projected guide. Return its contents with read-only access. |
| Open another hard link to the guide in the writable parent | The guide inode has a read-only ceiling. The alias is readable and cannot be opened for writing or replaced by rename. |
| Look up a hard link to a file in `operator`, or request a grant at a registered bind alias of that directory | The backing identity carries the operator exclusion. No worker handle is issued. |
| Rename an ordinary entry onto `/work/operator`, or move `/srv/project/reference` | The reserved slot at either end prevents the rename. The hidden operator slot also refuses creation. |
