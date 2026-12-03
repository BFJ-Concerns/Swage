# Projecting a tool placement

The gateway sends a [PlacementRequest](../../swage-protocol/src/sandbox/placement.rs)
on a fresh, private connection to the root supervisor. Only the gateway
generation the supervisor launched can acquire a placement. A request for
the tool IPC worker might carry this payload:

```json
{
  "worker": "tool",
  "working_directory": "/srv/project",
  "grants": [{"path": "/srv/project", "access": "write"}],
  "network": "open"
}
```

The supervisor builds `root`, `net` and the worker endpoint under its own
`/run/swage-launch/<uuid>`. It selects the unit, tool UID and root-owned
runtime from installation state. The tool UID differs from root, the gateway
and the operator and runs without capabilities or operator groups. It sends the placed reply and the listening
descriptor only after the view is complete and the worker started. The open
control connection owns the lease, including while waiting for worker Ready.
A cancelled acquire closes that same connection. On release, stop and reap
the whole worker cgroup before dismantling its resources. Keep each partial
acquisition on the same cleanup path. The ID identifies the placement in
the record; it grants no right to join or release one.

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
