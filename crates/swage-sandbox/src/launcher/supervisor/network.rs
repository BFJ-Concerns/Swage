//! Network namespaces owned by tool placements.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::AsRawFd;
use std::os::unix::{net::UnixStream, process::CommandExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::{thread, time::Duration};

/// A point-to-point subnet reserved by the installation for one tool.
/// A missing address family has no route from the view.
#[derive(Clone, Copy)]
pub struct ToolSubnets {
    pub ipv4: Option<Ipv4Addr>,
    pub ipv6: Option<Ipv6Addr>,
}

/// The supervisor's available private uplink connections. The service
/// manager supplies unused /30 and /126 bases and enables forwarding on
/// the uplink. DNS is supplied by the worker runtime.
pub struct OpenToolNetwork {
    uplink: String,
    excluded: Vec<IpAddr>,
    available: Mutex<Vec<ToolSubnets>>,
    isolated: bool,
}

impl OpenToolNetwork {
    /// Exclude the addresses of control endpoints that the installation
    /// routes through the uplink, including forwarded aliases.
    pub fn new(
        uplink: String,
        excluded: Vec<IpAddr>,
        subnets: Vec<ToolSubnets>,
    ) -> io::Result<Self> {
        if uplink.is_empty()
            || uplink.len() >= libc::IFNAMSIZ
            || !uplink
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid tool uplink name",
            ));
        }
        for (index, subnet) in subnets.iter().enumerate() {
            let invalid_v4 = subnet.ipv4.is_some_and(|ip| u32::from(ip) & 3 != 0);
            let invalid_v6 = subnet.ipv6.is_some_and(|ip| u128::from(ip) & 3 != 0);
            let duplicate = subnets[..index].iter().any(|previous| {
                (subnet.ipv4.is_some() && previous.ipv4 == subnet.ipv4)
                    || (subnet.ipv6.is_some() && previous.ipv6 == subnet.ipv6)
            });
            if invalid_v4
                || invalid_v6
                || duplicate
                || (subnet.ipv4.is_none() && subnet.ipv6.is_none())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "invalid or repeated tool subnet",
                ));
            }
        }
        Ok(Self {
            uplink,
            excluded,
            available: Mutex::new(subnets),
            isolated: false,
        })
    }

    /// Register and verify a user-mode uplink before opening operator pairing.
    pub fn isolated(excluded: Vec<IpAddr>) -> io::Result<Arc<Self>> {
        let network = Arc::new(Self {
            uplink: String::new(),
            excluded,
            available: Mutex::new(Vec::new()),
            isolated: true,
        });
        network.place(&private_loopback()?)?;
        Ok(network)
    }

    pub(super) fn place(self: &Arc<Self>, namespace: &File) -> io::Result<PlacementNetwork> {
        if self.isolated {
            return IsolatedUplink::start(namespace, &self.excluded)
                .map(|uplink| PlacementNetwork::Isolated { _uplink: uplink });
        }
        self.place_routed(namespace)
            .map(|lease| PlacementNetwork::Routed { _lease: lease })
    }

    fn place_routed(self: &Arc<Self>, namespace: &File) -> io::Result<OpenNetworkLease> {
        let pinned = namespace.try_clone()?;
        let subnets = self
            .available
            .lock()
            .map_err(|_| io::Error::other("tool subnet pool is unavailable"))?
            .pop()
            .ok_or_else(|| io::Error::other("no private tool subnet is available"))?;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let mut lease = OpenNetworkLease {
            config: Arc::clone(self),
            name: format!("sg{}", &id[..12]),
            subnets,
            link_created: false,
            rules_installed: false,
            _namespace: pinned,
        };

        install_rules(&lease)?;
        lease.rules_installed = true;
        let ns = format!("/proc/{}/fd/{}", std::process::id(), namespace.as_raw_fd());
        ip(&[
            "link",
            "add",
            &lease.name,
            "type",
            "veth",
            "peer",
            "name",
            "eth0",
            "netns",
            &ns,
        ])?;
        lease.link_created = true;

        if let Some(base) = subnets.ipv4 {
            let base = u32::from(base);
            addresses(
                &lease.name,
                &ns,
                Ipv4Addr::from(base + 1).into(),
                Ipv4Addr::from(base + 2).into(),
                30,
            )?;
        }
        if let Some(base) = subnets.ipv6 {
            let base = u128::from(base);
            addresses(
                &lease.name,
                &ns,
                Ipv6Addr::from(base + 1).into(),
                Ipv6Addr::from(base + 2).into(),
                126,
            )?;
        }
        ip(&["link", "set", &lease.name, "up"])?;
        namespace_ip(&ns, &["link", "set", "eth0", "up"])?;
        if let Some(base) = subnets.ipv4 {
            let gateway = Ipv4Addr::from(u32::from(base) + 1).to_string();
            namespace_ip(&ns, &["route", "add", "default", "via", &gateway])?;
        }
        if let Some(base) = subnets.ipv6 {
            let gateway = Ipv6Addr::from(u128::from(base) + 1).to_string();
            namespace_ip(&ns, &["-6", "route", "add", "default", "via", &gateway])?;
        }
        Ok(lease)
    }
}

pub(super) enum PlacementNetwork {
    Routed { _lease: OpenNetworkLease },
    Isolated { _uplink: IsolatedUplink },
}

pub(super) struct IsolatedUplink {
    child: Child,
    _lifetime: UnixStream,
}

impl IsolatedUplink {
    fn start(namespace: &File, excluded: &[IpAddr]) -> io::Result<Self> {
        let target = format!("/proc/{}/fd/{}", std::process::id(), namespace.as_raw_fd());
        let mut rules = String::from(
            "table inet swage_egress { chain output { type filter hook output priority filter; policy accept; ",
        );
        for address in excluded.iter().filter(|address| !address.is_loopback()) {
            use std::fmt::Write as _;
            let family = if address.is_ipv4() { "ip" } else { "ip6" };
            write!(rules, "{family} daddr {address} drop; ").expect("writing to a string");
        }
        rules.push_str("}\n}");
        let mut filter = Command::new("/usr/bin/nsenter");
        filter
            .arg(format!("--net={target}"))
            .arg("--")
            .arg(network_program("nft"))
            .arg(rules);
        run(&mut filter)?;

        let (mut receiver, ready) = UnixStream::pair()?;
        receiver.set_read_timeout(Some(Duration::from_secs(5)))?;
        let (lifetime, exit) = UnixStream::pair()?;
        let ready_fd = ready.as_raw_fd();
        let exit_fd = exit.as_raw_fd();
        let mut command = Command::new("/usr/bin/slirp4netns");
        command
            .args([
                "--configure",
                "--disable-host-loopback",
                "--enable-seccomp",
                "--enable-sandbox",
                "--netns-type=path",
            ])
            .arg(format!("--ready-fd={ready_fd}"))
            .arg(format!("--exit-fd={exit_fd}"))
            .args([&target, "tap0"])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        // SAFETY: only async-signal-safe descriptor and process operations run
        // in the forked child before exec.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(ready_fd, libc::F_SETFD, 0) == -1
                    || libc::fcntl(exit_fd, libc::F_SETFD, 0) == -1
                {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let lease = Self {
            child: command.spawn()?,
            _lifetime: lifetime,
        };
        drop((ready, exit));
        receiver.read_exact(&mut [0])?;
        Ok(lease)
    }
}

impl Drop for IsolatedUplink {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) struct OpenNetworkLease {
    config: Arc<OpenToolNetwork>,
    name: String,
    subnets: ToolSubnets,
    link_created: bool,
    rules_installed: bool,
    _namespace: File,
}

impl Drop for OpenNetworkLease {
    fn drop(&mut self) {
        // Keep the input filter and reservation if we cannot confirm the
        // interface is gone.
        if self.link_created
            && let Err(error) = ip(&["link", "del", &self.name])
        {
            tracing::error!(%error, interface = %self.name, "retaining tool network filters");
            return;
        }
        if self.rules_installed
            && let Err(error) =
                run(Command::new(network_program("nft"))
                    .args(["delete", "table", "inet", &self.name]))
        {
            tracing::error!(%error, table = %self.name, "could not remove tool network filters");
            return;
        }
        if let Ok(mut available) = self.config.available.lock() {
            available.push(self.subnets);
        }
    }
}

fn install_rules(lease: &OpenNetworkLease) -> io::Result<()> {
    let name = &lease.name;
    let uplink = &lease.config.uplink;
    let v4 = lease.subnets.ipv4.map_or_else(
        || format!(r#"iifname "{name}" meta nfproto ipv4 drop"#),
        |base| {
            format!(
                r#"iifname "{name}" ip saddr != {} drop"#,
                Ipv4Addr::from(u32::from(base) + 2)
            )
        },
    );
    let v6 = lease.subnets.ipv6.map_or_else(
        || format!(r#"iifname "{name}" meta nfproto ipv6 drop"#),
        |base| {
            format!(
                r#"iifname "{name}" ip6 saddr != {} drop"#,
                Ipv6Addr::from(u128::from(base) + 2)
            )
        },
    );
    let mut destinations = String::new();
    for destination in &lease.config.excluded {
        let family = if destination.is_ipv4() { "ip" } else { "ip6" };
        destinations.push_str(&format!(
            r#"iifname "{name}" {family} daddr {destination} drop;
               iifname "{name}" ct original {family} daddr {destination} drop;"#
        ));
    }
    let rules = format!(
        r#"create table inet {name};
        table inet {name} {{
            chain host_input {{
                type filter hook input priority filter; policy accept;
                iifname "{name}" icmpv6 type {{ nd-neighbor-solicit, nd-neighbor-advert }} accept;
                iifname "{name}" drop;
            }}
            chain transit {{
                type filter hook forward priority filter; policy accept;
                {v4};
                {v6};
                {destinations}
                iifname "{name}" oifname != "{uplink}" drop;
                oifname "{name}" ct state {{ established, related }} accept;
                oifname "{name}" drop;
            }}
            chain translate {{
                type nat hook postrouting priority srcnat; policy accept;
                iifname "{name}" oifname "{uplink}" masquerade;
            }}
        }}"#
    );
    let mut command = Command::new(network_program("nft"))
        .args(["-f", "-"])
        .env_clear()
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = command
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing nft input pipe"))?;
    let sent = stdin.write_all(rules.as_bytes());
    drop(stdin);
    let result = command.wait_with_output()?;
    sent?;
    check_output(result)
}

fn addresses(host: &str, ns: &str, gateway: IpAddr, tool: IpAddr, prefix: u8) -> io::Result<()> {
    let family = if gateway.is_ipv4() { "-4" } else { "-6" };
    let mut host_args = vec![family, "addr", "add"];
    let gateway = format!("{gateway}/{prefix}");
    host_args.extend([&gateway, "dev", host]);
    let tool = format!("{tool}/{prefix}");
    let mut tool_args = vec![family, "addr", "add", &tool, "dev", "eth0"];
    if family == "-6" {
        host_args.push("nodad");
        tool_args.push("nodad");
    }
    ip(&host_args)?;
    namespace_ip(ns, &tool_args)
}

fn ip(args: &[&str]) -> io::Result<()> {
    run(Command::new(network_program("ip")).args(args))
}

fn namespace_ip(namespace: &str, args: &[&str]) -> io::Result<()> {
    run(Command::new("/usr/bin/nsenter")
        .arg(format!("--net={namespace}"))
        .arg("--")
        .arg(network_program("ip"))
        .args(args))
}

fn network_program(name: &str) -> PathBuf {
    let bin = Path::new("/usr/bin").join(name);
    if bin.is_file() {
        bin
    } else {
        Path::new("/usr/sbin").join(name)
    }
}

fn run(command: &mut Command) -> io::Result<()> {
    check_output(command.env_clear().stdin(Stdio::null()).output()?)
}

fn check_output(output: std::process::Output) -> io::Result<()> {
    if output.status.success() {
        Ok(())
    } else {
        let diagnostic = if output.stderr.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        Err(io::Error::other(format!(
            "{}: {}",
            output.status,
            String::from_utf8_lossy(diagnostic).trim()
        )))
    }
}

pub(super) fn private_loopback() -> io::Result<File> {
    // A dedicated thread leaves the supervisor and its executor in the host
    // namespace. The returned descriptor pins the namespace after it exits.
    thread::Builder::new()
        .name("swage-tool-netns".into())
        .spawn(|| {
            // SAFETY: unshare changes the calling thread's namespace only.
            if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
                return Err(io::Error::last_os_error());
            }
            ip(&["link", "set", "lo", "up"])?;
            File::open("/proc/thread-self/ns/net")
        })?
        .join()
        .map_err(|_| io::Error::other("tool network setup thread panicked"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires root, veth and nftables support"]
    fn open_tool_network_routes_both_families_and_excludes_host_input() {
        // SAFETY: the test changes only its own thread's network namespace.
        assert_eq!(
            unsafe { libc::unshare(libc::CLONE_NEWNET) },
            0,
            "{}",
            io::Error::last_os_error()
        );
        std::fs::write("/proc/sys/net/ipv4/ip_forward", "1").unwrap();
        std::fs::write("/proc/sys/net/ipv6/conf/all/forwarding", "1").unwrap();

        let upstream = private_loopback().unwrap();
        let upstream_path = fd_path(&upstream);
        ip(&[
            "link",
            "add",
            "uplink",
            "type",
            "veth",
            "peer",
            "name",
            "eth0",
            "netns",
            &upstream_path,
        ])
        .unwrap();
        addresses(
            "uplink",
            &upstream_path,
            "198.51.100.1".parse().unwrap(),
            "198.51.100.2".parse().unwrap(),
            29,
        )
        .unwrap();
        addresses(
            "uplink",
            &upstream_path,
            "2001:db8::1".parse().unwrap(),
            "2001:db8::2".parse().unwrap(),
            125,
        )
        .unwrap();
        ip(&["link", "set", "uplink", "up"]).unwrap();
        namespace_ip(&upstream_path, &["link", "set", "eth0", "up"]).unwrap();
        namespace_ip(
            &upstream_path,
            &["addr", "add", "198.51.100.3/32", "dev", "eth0"],
        )
        .unwrap();
        namespace_ip(
            &upstream_path,
            &[
                "-6",
                "addr",
                "add",
                "2001:db8::3/128",
                "dev",
                "eth0",
                "nodad",
            ],
        )
        .unwrap();

        let tool = private_loopback().unwrap();
        let root = Arc::new(
            OpenToolNetwork::new(
                "uplink".into(),
                vec![
                    "198.51.100.3".parse().unwrap(),
                    "2001:db8::3".parse().unwrap(),
                ],
                vec![ToolSubnets {
                    ipv4: Some("192.0.2.0".parse().unwrap()),
                    ipv6: Some("fd42::".parse().unwrap()),
                }],
            )
            .unwrap(),
        );
        let lease = root.place_routed(&tool).unwrap();
        assert!(install_rules(&lease).is_err());
        let tool_path = fd_path(&tool);
        let ping = |address| {
            run(Command::new("/usr/bin/nsenter")
                .arg(format!("--net={tool_path}"))
                .args(["--", "/usr/bin/ping", "-c", "1", "-W", "1", address]))
        };
        ping("198.51.100.2").unwrap();
        ping("2001:db8::2").unwrap();
        assert!(ping("198.51.100.3").is_err());
        assert!(ping("2001:db8::3").is_err());
        assert!(ping("192.0.2.1").is_err());
        assert!(ping("fd42::1").is_err());
        assert!(root.place_routed(&tool).is_err());

        let interface = lease.name.clone();
        drop(lease);
        assert!(ip(&["link", "show", &interface]).is_err());
        assert!(
            run(Command::new(network_program("nft")).args(["list", "table", "inet", &interface]))
                .is_err()
        );
        assert_eq!(root.available.lock().unwrap().len(), 1);
    }

    fn fd_path(namespace: &File) -> String {
        format!("/proc/{}/fd/{}", std::process::id(), namespace.as_raw_fd())
    }
}
