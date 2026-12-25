//! What the sandbox kept from a program beside the folders it may not write
//! to: a local socket, the gateway's own port or a host.
//!
//! The kernel tells a refused program "Permission denied" or, where the
//! sandbox does not show the socket, that there is none, and the program
//! passes that on. The gateway knows better: it sees the machine's own
//! sockets and holds the policy the program ran under. So where a program
//! says that it was kept from something, and that is a socket the policy
//! keeps from it, the socket is one of the things the result says the call
//! lacked (`TurnAccess::explain`). A program that says it was kept from
//! something else, or says nothing, was not refused one as far as can be
//! told. A host the recording proxy turned away is known from the proxy's own
//! record, and is lacked too. The gateway's port can never be had, and is
//! said in words, in [`REFUSALS_FIELD`], as is what the proxy answered.
//! Nothing here decides what is refused.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde_json::Value;
use swage_protocol::client::resource::{Resource, ResourceItem};

/// The result field holding the refusals, each in words for the model.
pub(crate) const REFUSALS_FIELD: &str = "sandbox_refused";

/// How programs report a file or a connection the sandbox kept from them, in
/// lower case.
const COMPLAINTS: &[&str] = &[
    "permission denied",
    "permissionerror",
    "operation not permitted",
    "eacces",
    "eperm",
    "connection refused",
    "no such file or directory",
    "enoent",
    "could not connect",
    "couldn't connect",
    "cannot connect",
    "can't connect",
    "failed to connect",
    "error connecting",
];

/// What the turn's sandbox kept from the call that produced `result`, which
/// began at `started`: the local sockets and the sites it can name to have.
/// `result` says itself where it was the gateway's port, and why a site was
/// refused.
pub(crate) async fn explain(
    params: &Value,
    result: &mut Value,
    sandbox: &crate::turn::TurnSandbox,
    started: DateTime<Utc>,
) -> Vec<Resource> {
    let account = Account::of(params, result);
    let mut kept = Vec::new();
    let mut said = Vec::new();
    if let Some(complaint) = account.complaint() {
        let (sockets, ports) = kept_by_the_policy(complaint, sandbox).await;
        kept.extend(
            sockets
                .iter()
                .filter_map(|socket| socket.canonicalize().ok()?.to_str().map(str::to_owned))
                .map(|path| Resource::here(ResourceItem::LocalService { path })),
        );
        said.extend(in_words(&ports));
    }
    for (host, reason) in sandbox.hosts_refused_since(started).await {
        // Calls of a turn run side by side, so a refusal is told to the one
        // that names the host.
        if !account.names_host(&host) {
            continue;
        }
        if !account.said.contains(&reason) {
            said.push(reason);
        }
        let host = host.to_ascii_lowercase();
        kept.push(Resource::here(ResourceItem::Site { host }));
    }
    if !said.is_empty()
        && let Some(result) = result.as_object_mut()
    {
        result.insert(REFUSALS_FIELD.into(), Value::String(said.join(" ")));
    }
    kept
}

/// What the recording proxy told the programs of a call it turned away, for
/// a call that failed saying `said` and was given `params`: the refusals of
/// the hosts the call names, since calls of a turn run side by side. `None`
/// where it names none of them, or passed the proxy's words on itself.
pub(crate) fn of_hosts_named(
    params: &Value,
    said: &str,
    refused: Vec<(String, String)>,
) -> Option<String> {
    let account = Account {
        said: said.to_owned(),
        ..Account::of(params, &Value::Null)
    };
    let refusals: Vec<_> = refused
        .into_iter()
        .filter(|(host, reason)| account.names_host(host) && !account.said.contains(reason))
        .map(|(_, reason)| reason)
        .collect();
    (!refusals.is_empty()).then(|| refusals.join(" "))
}

/// The sockets and the ports `complaint` is about that the policy keeps from
/// the turn's commands.
async fn kept_by_the_policy(
    complaint: Complaint,
    sandbox: &crate::turn::TurnSandbox,
) -> (Vec<PathBuf>, Vec<u16>) {
    let mut sockets = Vec::new();
    if sandbox.refuses_sockets() {
        let text = complaint.about.clone();
        sockets = tokio::task::spawn_blocking(move || {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            swage_sandbox::sockets_named_in(&text, home.as_deref().unwrap_or(Path::new("/")))
        })
        .await
        .unwrap_or_default();
        sockets.extend(complaint.buses);
    }
    if sockets.is_empty() && !complaint.about.bytes().any(|byte| byte.is_ascii_digit()) {
        return Default::default();
    }
    // Without the policy nothing is known to have been refused.
    let Ok(Some(policy)) = sandbox.policy().await else {
        return Default::default();
    };
    let policy = policy.reach();
    sockets.retain(|socket| {
        swage_sandbox::refuses_socket(policy, socket)
            || socket
                .canonicalize()
                .is_ok_and(|socket| policy.masked_paths.contains(&socket))
    });
    let ports: Vec<_> = if policy.host_network && swage_sandbox::KernelRefusals::here().tcp_ports {
        policy
            .refused_ports
            .iter()
            .copied()
            .filter(|port| names_port(&complaint.about, *port))
            .collect()
    } else {
        Vec::new()
    };
    (sockets, ports)
}

/// What a call was given and what it said.
struct Account {
    given: String,
    said: String,
    exit_code: Option<i64>,
}

/// What a program says it was kept from.
struct Complaint {
    /// The text naming it: the lines that complain and, where one of them
    /// names nothing itself, the call and all it said.
    about: String,
    /// The message buses it says so of, which it does not name by path.
    buses: Vec<PathBuf>,
}

impl Account {
    fn of(params: &Value, result: &Value) -> Self {
        let strings = |value: &Value| {
            value
                .as_object()
                .into_iter()
                .flat_map(|fields| fields.values())
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        };
        Self {
            given: strings(params),
            said: strings(result),
            exit_code: result.get("exit_code").and_then(Value::as_i64),
        }
    }

    /// Whatever the call's exit: `docker ps | head` succeeds though Docker
    /// was refused. And a failure alone is no complaint: `test -f` on a
    /// socket fails with nothing refused.
    fn complaint(&self) -> Option<Complaint> {
        let mut lines = Vec::new();
        let mut names_nothing = false;
        let mut buses = Vec::new();
        for line in self.said.lines() {
            let lower = line.to_lowercase();
            if !COMPLAINTS.iter().any(|words| lower.contains(words)) {
                continue;
            }
            match self.bus_of(&lower) {
                Some(bus) => buses.push(bus),
                None => names_nothing |= says_not_what(&lower),
            }
            lines.push(line);
        }
        // Told to be silent, curl says by its exit that it could not connect.
        names_nothing |=
            lines.is_empty() && self.exit_code == Some(7) && self.given.contains("curl");
        if names_nothing {
            lines.extend([self.given.as_str(), self.said.as_str()]);
        }
        (!lines.is_empty()).then(|| Complaint {
            about: lines.join("\n"),
            buses,
        })
    }

    /// The bus a line of a systemd program's, in lower case, says it could
    /// not reach: "Failed to connect to user scope bus via local transport",
    /// or "Failed to connect to bus" from an earlier release.
    fn bus_of(&self, line: &str) -> Option<PathBuf> {
        let users = line.contains("connect to user scope bus");
        if users || line.contains("connect to bus:") && self.given.contains("--user") {
            return Some(crate::turn::session_runtime_directory().join("bus"));
        }
        (line.contains("connect to system scope bus") || line.contains("connect to bus:"))
            .then(|| PathBuf::from("/run/dbus/system_bus_socket"))
    }

    fn names_host(&self, host: &str) -> bool {
        let text = format!("{}\n{}", self.given, self.said).to_lowercase();
        let host = host.to_lowercase();
        text.match_indices(&host).any(|(at, _)| {
            let part_of_a_name = |c: char| c.is_alphanumeric() || c == '-';
            let before = text[..at].chars().next_back();
            // A full stop after it may end the name as well as go on with it.
            let after = &text[at + host.len()..];
            let after = after.strip_prefix('.').unwrap_or(after).chars().next();
            !before.is_some_and(|c| part_of_a_name(c) || c == '.')
                && !after.is_some_and(part_of_a_name)
        })
    }
}

/// Whether a line that complains, in lower case, leaves out what it was kept
/// from: `PermissionError: [Errno 13] Permission denied` does, and `cat:
/// notes.txt: No such file or directory` does not.
fn says_not_what(line: &str) -> bool {
    let line = line.strip_prefix("stderr:").unwrap_or(line).trim();
    let names_a_path = line
        .split(|c: char| c.is_whitespace() || "\"'`()[],=".contains(c))
        .any(|word| word.contains('/'));
    let names_an_address = line
        .split(':')
        .skip(1)
        .any(|after| after.starts_with(|c: char| c.is_ascii_digit()))
        || line
            .split("port ")
            .skip(1)
            .any(|after| after.starts_with(|c: char| c.is_ascii_digit()));
    if names_a_path || names_an_address {
        return false;
    }
    // Of a connection, or `program: complaint` and no more.
    ["connect", "dial", "socket"]
        .iter()
        .any(|word| line.contains(word))
        || (line.split(": ").count() <= 2 && COMPLAINTS.iter().any(|words| line.ends_with(words)))
}

/// Whether `text` names `port` as a number of its own.
fn names_port(text: &str, port: u16) -> bool {
    let port = port.to_string();
    text.match_indices(&port).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + port.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '.')
            && !after.is_some_and(|c| c.is_ascii_alphanumeric())
    })
}

/// What is said of a connection to the gateway's own port.
fn in_words(ports: &[u16]) -> Option<String> {
    let mut said = Vec::new();
    for port in ports {
        said.push(format!(
            "The sandbox refuses commands a connection to port {port} on any machine, because on this one it is Swage's own and Swage takes a request there as the person's. No setting opens it to a sandboxed command, and nor does anything named in `needs`, so do not retry, or look for another way to reach Swage from a command. What you may read or change in Swage, you do with your own tools."
        ));
    }
    (!said.is_empty()).then(|| said.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A call that is no command, a plugin's tool, is told of a host the
    /// proxy refused it by the same rule as a command: the host it names.
    #[test]
    fn a_call_that_is_no_command_is_told_of_the_refused_host_it_names() {
        let told = "swage: httpbin.org:443 is not a destination this session may reach: no judge model is configured";
        let refused = || {
            vec![
                ("httpbin.org".to_owned(), told.to_owned()),
                (
                    "example.org".to_owned(),
                    "swage: example.org:443 …".to_owned(),
                ),
            ]
        };
        let said = "read_page: URLError: <urlopen error Tunnel connection failed: 403 Forbidden>";
        assert_eq!(
            of_hosts_named(
                &json!({ "url": "https://httpbin.org/get" }),
                said,
                refused()
            ),
            Some(told.to_owned())
        );
        // Another call's refusal is not this one's.
        assert_eq!(
            of_hosts_named(&json!({ "url": "https://swage.test/" }), said, refused()),
            None
        );
        // A program that passed the proxy's words on has said it already.
        assert_eq!(
            of_hosts_named(
                &json!({ "url": "https://httpbin.org/get" }),
                told,
                refused()
            ),
            None
        );
    }

    fn complaint(command: &str, output: &str, exit_code: i64) -> Option<Complaint> {
        Account::of(
            &json!({ "command": command }),
            &json!({ "output": output, "success": exit_code == 0, "exit_code": exit_code }),
        )
        .complaint()
    }

    #[test]
    fn a_call_is_looked_into_for_what_its_program_says_it_was_kept_from() {
        let socket = "/run/docker.sock";
        for (command, output, exit_code, about) in [
            // Nothing was refused, though the call names the socket.
            ("test -f /run/docker.sock", "", 1, false),
            ("grep -q /run/docker.sock notes", "", 1, false),
            ("ls /run/docker.sock", "/run/docker.sock", 0, false),
            (
                "cat notes; echo /run/docker.sock",
                "/run/docker.sock\nstderr: cat: notes: No such file or directory",
                1,
                false,
            ),
            (
                "make /run/docker.sock",
                "open('/etc/shadow'): Permission denied",
                2,
                false,
            ),
            (
                "curl localhost:5433 # /run/docker.sock",
                "Failed to connect to localhost port 5433",
                7,
                false,
            ),
            // The program names it, or says no more than that it was refused.
            (
                "docker ps | head",
                "dial unix /run/docker.sock: connect: Permission denied",
                0,
                true,
            ),
            (
                "s.connect('/run/docker.sock')",
                "PermissionError: [Errno 13] Permission denied",
                1,
                true,
            ),
            (
                "s.connect('/run/docker.sock')",
                "FileNotFoundError: [Errno 2] No such file or directory",
                1,
                true,
            ),
            ("curl -s --unix-socket /run/docker.sock x", "", 7, true),
        ] {
            let found = complaint(command, output, exit_code);
            assert_eq!(
                found.is_some_and(|complaint| complaint.about.contains(socket)),
                about,
                "{command}: {output}"
            );
        }
    }

    #[test]
    fn a_program_kept_from_a_bus_names_no_path() {
        let bus = |command: &str, output: &str| {
            let buses = complaint(command, output, 1).unwrap().buses;
            buses[0].display().to_string()
        };
        for refused in [
            "Failed to connect to user scope bus via local transport: No such file or directory",
            "Failed to connect to bus: No such file or directory",
        ] {
            let users = bus("systemctl --user status", refused);
            assert!(users.starts_with("/run/user/"), "{users}");
        }
        assert_eq!(
            bus(
                "systemctl status",
                "Failed to connect to system scope bus via local transport: Permission denied"
            ),
            "/run/dbus/system_bus_socket"
        );
        assert!(complaint("systemctl --user status", "degraded", 3).is_none());
    }

    #[test]
    fn a_port_is_one_the_program_could_not_connect_to() {
        let named = |command: &str, output: &str, exit_code| {
            complaint(command, output, exit_code)
                .is_some_and(|complaint| names_port(&complaint.about, 3000))
        };
        assert!(named("curl -s http://localhost:3000/api/health", "", 7));
        assert!(named(
            "python3 probe.py",
            "Failed to connect to 127.0.0.1 port 3000",
            1
        ));
        assert!(named(
            "s.connect(('127.0.0.1', 3000))",
            "PermissionError: [Errno 13] Permission denied",
            1
        ));
        assert!(!named("grep -q localhost:3000 notes", "", 1));
        assert!(!named("curl http://localhost:30001", "", 7));
        assert!(!named("sleep 3000", "", 1));
        assert!(!named(
            "curl http://localhost:8080",
            "Failed to connect to localhost port 8080",
            1
        ));
    }

    #[test]
    fn a_refused_host_is_told_to_the_call_that_names_it() {
        let names = |command: &str| {
            Account::of(&json!({ "command": command }), &json!({})).names_host("example.org")
        };
        assert!(names("curl -s https://Example.org/x"));
        assert!(names("nc example.org. 80"));
        assert!(!names("curl https://www.example.org"));
        assert!(!names("curl https://example.org.uk"));
        assert!(!names("curl https://my-example.org"));
    }

    #[test]
    fn a_connection_to_the_gateway_is_said_to_be_refused() {
        assert_eq!(in_words(&[]), None);
        let said = in_words(&[3000]).unwrap();
        assert!(said.contains("port 3000"), "{said}");
    }
}
