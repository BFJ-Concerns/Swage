//! What the sandbox kept from a program beside the folders it may not write
//! to: a local socket, or the gateway's own port.
//!
//! The kernel tells a refused program "Permission denied" or, where the
//! sandbox does not show the socket, that there is none, and the program
//! passes that on. The gateway knows better: it sees the machine's own
//! sockets and holds the policy the program ran under. So where a result
//! reads like a refusal and the call or its output names a socket the policy
//! keeps from it, that socket is one of the things the result says the call
//! lacked (`TurnAccess::explain`). The gateway's port can never be had, and
//! is said in words, in [`REFUSALS_FIELD`]. Nothing here decides what is
//! refused.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// The result field holding the refusals, each in words for the model.
pub(crate) const REFUSALS_FIELD: &str = "sandbox_refused";

/// How programs report a connection the sandbox kept from them, in lower
/// case.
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

/// The local sockets the turn's sandbox kept from the call that produced
/// `result`, where the call or its output names them. `result` says itself
/// where that was the gateway's port.
pub(crate) async fn explain(
    params: &Value,
    result: &mut Value,
    sandbox: &crate::turn::TurnSandbox,
) -> Vec<PathBuf> {
    let Some(account) = Account::of(params, result) else {
        return Vec::new();
    };
    let sockets = if sandbox.refuses_sockets() {
        let text = account.text.clone();
        tokio::task::spawn_blocking(move || {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            swage_sandbox::sockets_named_in(&text, home.as_deref().unwrap_or(Path::new("/")))
        })
        .await
        .unwrap_or_default()
    } else {
        Vec::new()
    };
    if sockets.is_empty() && !account.may_name_a_port() {
        return Vec::new();
    }
    // Without the policy nothing is known to have been refused.
    let Ok(Some(policy)) = sandbox.policy().await else {
        return Vec::new();
    };
    let policy = policy.reach();
    let sockets: Vec<_> = sockets
        .into_iter()
        .filter(|socket| {
            swage_sandbox::refuses_socket(policy, socket)
                || socket
                    .canonicalize()
                    .is_ok_and(|socket| policy.masked_paths.contains(&socket))
        })
        .collect();
    let ports: Vec<_> = if policy.host_network && swage_sandbox::KernelRefusals::here().tcp_ports {
        policy
            .refused_ports
            .iter()
            .copied()
            .filter(|port| account.names_port(*port))
            .collect()
    } else {
        Vec::new()
    };
    if let Some(refusals) = in_words(&ports)
        && let Some(result) = result.as_object_mut()
    {
        result.insert(REFUSALS_FIELD.into(), Value::String(refusals));
    }
    sockets
        .into_iter()
        .filter_map(|socket| socket.canonicalize().ok())
        .collect()
}

/// What a call and its result say, where the call failed or its output reads
/// like a refusal: `docker ps | head` succeeds though Docker was refused.
struct Account {
    text: String,
    complains: bool,
}

impl Account {
    fn of(params: &Value, result: &Value) -> Option<Self> {
        let failed = result.get("success") == Some(&Value::Bool(false));
        let strings = |value: &Value| {
            value
                .as_object()
                .into_iter()
                .flat_map(|fields| fields.values())
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join("\n")
        };
        let said = strings(result);
        let lower = said.to_lowercase();
        let complains = COMPLAINTS.iter().any(|words| lower.contains(words));
        (failed || complains).then(|| Self {
            text: format!("{}\n{said}", strings(params)),
            complains,
        })
    }

    fn may_name_a_port(&self) -> bool {
        self.text.bytes().any(|byte| byte.is_ascii_digit())
    }

    /// Whether the text names `port`: as `host:port`, or as a number of its
    /// own where the output reads like a refusal.
    fn names_port(&self, port: u16) -> bool {
        let port = port.to_string();
        self.text.match_indices(&port).any(|(at, _)| {
            let before = self.text[..at].chars().next_back();
            let after = self.text[at + port.len()..].chars().next();
            let whole = !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '.')
                && !after.is_some_and(|c| c.is_ascii_alphanumeric());
            whole && (before == Some(':') || self.complains)
        })
    }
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

    fn account(command: &str, output: &str, success: bool) -> Option<Account> {
        Account::of(
            &json!({ "command": command }),
            &json!({ "output": output, "success": success, "exit_code": 1 }),
        )
    }

    #[test]
    fn only_a_failure_or_an_output_that_reads_like_a_refusal_is_looked_into() {
        assert!(account("true", "", false).is_some());
        assert!(account("docker ps | head", "dial unix: Permission denied", true).is_some());
        assert!(account("ls /run", "docker.sock", true).is_none());
    }

    #[test]
    fn a_port_is_named_by_an_address_or_beside_a_refusal() {
        let named =
            |command: &str, output: &str| account(command, output, false).unwrap().names_port(3000);
        assert!(named("curl -s http://localhost:3000/api/health", ""));
        assert!(named(
            "python3 probe.py",
            "Failed to connect to 127.0.0.1 port 3000"
        ));
        assert!(named(
            "s.connect(('127.0.0.1', 3000))",
            "PermissionError: [Errno 13]"
        ));
        assert!(!named("curl http://localhost:30001", ""));
        assert!(!named("sleep 3000", ""));
        assert!(!named("curl http://localhost:8080", "permission denied"));
    }

    #[test]
    fn a_connection_to_the_gateway_is_said_to_be_refused() {
        assert_eq!(in_words(&[]), None);
        let said = in_words(&[3000]).unwrap();
        assert!(said.contains("port 3000"), "{said}");
    }
}
