//! What a program's result says when the sandbox kept a local socket or the
//! gateway's port from it.
//!
//! The kernel tells a refused program "Permission denied" or, where the
//! sandbox does not show the socket, that there is none, and the program
//! passes that on. Neither says that the sandbox refused it, nor that the
//! person can allow it. The gateway knows both: it sees the machine's own
//! sockets and holds the policy the program ran under. So where a result
//! reads like a refusal and the call or its output names a socket the policy
//! keeps from it, the result carries the refusal in words, in
//! [`REFUSALS_FIELD`]. Nothing here decides what is refused.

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

/// Add to `result` what the turn's sandbox kept from the call that produced
/// it, where the call or its output names something it refuses.
pub(crate) async fn explain(
    params: &Value,
    result: &mut Value,
    sandbox: &crate::turn::TurnSandbox,
) {
    let Some(account) = Account::of(params, result) else {
        return;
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
        return;
    }
    // Without the policy nothing is known to have been refused.
    let Ok(Some(policy)) = sandbox.policy().await else {
        return;
    };
    let policy = policy.reach();
    let sockets: Vec<_> = sockets
        .into_iter()
        .filter(|socket| swage_sandbox::refuses_socket(policy, socket))
        .collect();
    let ports: Vec<_> =
        if policy.host_network && swage_sandbox::KernelRefusals::here().tcp_ports {
            policy
                .refused_ports
                .iter()
                .copied()
                .filter(|port| account.names_port(*port))
                .collect()
        } else {
            Vec::new()
        };
    if let Some(refusals) = in_words(&sockets, &ports)
        && let Some(result) = result.as_object_mut()
    {
        result.insert(REFUSALS_FIELD.into(), Value::String(refusals));
    }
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

/// What was refused and what the person can change about it.
fn in_words(sockets: &[PathBuf], ports: &[u16]) -> Option<String> {
    let mut said = Vec::new();
    if !sockets.is_empty() {
        let listed: Vec<_> = sockets
            .iter()
            .map(|socket| socket.display().to_string())
            .collect();
        said.push(format!(
            "The sandbox refuses commands a connection to {}, because what listens there runs outside the sandbox and can act as the person. Do not retry, or look for another way to reach the same service. If the work needs it, tell the person which path and what it is for: they can allow it by adding the path to Local sockets, under Settings → Security, which applies from the next turn.",
            listed.join(" or ")
        ));
    }
    for port in ports {
        said.push(format!(
            "The sandbox refuses commands a connection to port {port} on any machine, because on this one it is Swage's own and Swage takes a request there as the person's. No setting opens it to a sandboxed command, so do not retry, or look for another way to reach Swage from a command. What you may read or change in Swage, you do with your own tools."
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
        let named = |command: &str, output: &str| {
            account(command, output, false)
                .unwrap()
                .names_port(3000)
        };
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
    fn a_refusal_says_what_was_refused_and_what_the_person_can_change() {
        assert_eq!(in_words(&[], &[]), None);
        let said = in_words(&[PathBuf::from("/run/docker.sock")], &[3000]).unwrap();
        assert!(said.contains("/run/docker.sock"), "{said}");
        assert!(said.contains("Settings → Security"), "{said}");
        assert!(said.contains("port 3000"), "{said}");
    }
}
