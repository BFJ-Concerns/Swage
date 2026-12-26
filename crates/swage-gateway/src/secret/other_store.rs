//! Logins kept in a password store that is not Swage's own.
//!
//! The person names the commands that work their store, and Swage runs them
//! on its host as the person would, outside any sandbox. A secret of the
//! `command` backend is read by running the command line in its
//! `external_reference` and taking what it prints. Where the `[logins]`
//! settings name a store, each login somebody stores is saved in it, and the
//! entry in Swage's list reads it from there.
//!
//! Only the person sets such a command. An agent stores managed secrets
//! alone, and cannot change the `[logins]` settings, which are marked as
//! reaching the host.
//!
//! A login is read when it is used, and otherwise only as the gateway starts
//! and as a revoked one is restored, so that it is blanked from what Swage
//! records from then on. The value last read is kept in memory for that. A
//! store that asks to be unlocked is asked for one login as the gateway starts,
//! and for no more until something wants one.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use swage_core::GatewayError;
use swage_protocol::client::runtime_settings::LoginsConfig;
use swage_storage::SecretRecord;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// How long a store's command may take. It is long enough for a person to
/// unlock the store when it asks.
const TIME_LIMIT: Duration = Duration::from_secs(60);

/// Whether `[logins]` names a store of the person's own.
pub(super) fn is_set(store: &LoginsConfig) -> bool {
    !store.save_command.trim().is_empty()
}

/// The `metadata` key under which a login says which commands replace and
/// remove it in the store it was saved in.
const KEPT_WITH: &str = "kept_with";

/// Say in a login's `metadata` that `store` is the one that keeps it.
pub(super) fn note_keeping(store: &LoginsConfig, metadata: &mut Value) {
    if !metadata.is_object() {
        *metadata = json!({});
    }
    metadata[KEPT_WITH] = kept_with(store);
}

fn kept_with(store: &LoginsConfig) -> Value {
    json!({
        "save_command": store.save_command,
        "remove_command": store.remove_command,
    })
}

/// Whether `record` is a login the `[logins]` store keeps, so that Swage may
/// replace and remove it there. One saved before any of the three commands was
/// changed may be in another store.
pub(super) fn keeps(store: &LoginsConfig, record: &SecretRecord) -> bool {
    is_set(store)
        && record.backend_kind == super::COMMAND_BACKEND
        && record.external_reference.as_deref() == Some(store.read_command.as_str())
        && record.metadata.get(KEPT_WITH) == Some(&kept_with(store))
}

/// Read a command-backed secret: what its command prints, without the line
/// ending.
pub(super) async fn read(record: &SecretRecord) -> Result<String, GatewayError> {
    let command = record
        .external_reference
        .as_deref()
        .filter(|command| !command.trim().is_empty())
        .ok_or_else(|| {
            GatewayError::ValidationError(format!(
                "The login \"{}\" names no command to read it with. Change where it is read from \
                 in Settings.",
                record.name
            ))
        })?;
    let value = run(command, record.id, &record.name, None, "read").await?;
    Ok(value.trim_end_matches(['\r', '\n']).to_owned())
}

/// The command that reads `record`, as the person can run it themselves: the
/// login's id stands where the command names the variable that holds it.
pub(super) fn read_by_hand(record: &SecretRecord) -> String {
    let id = record.id.to_string();
    let command = record.external_reference.as_deref().unwrap_or_default();
    command
        .replace("${SWAGE_LOGIN_ID}", &id)
        .replace("$SWAGE_LOGIN_ID", &id)
}

/// Save a login's value in the store, replacing the one it has.
pub(super) async fn save(
    store: &LoginsConfig,
    id: Uuid,
    name: &str,
    value: &str,
) -> Result<(), GatewayError> {
    run(&store.save_command, id, name, Some(value), "save").await?;
    Ok(())
}

/// Remove a login from the store.
pub(super) async fn remove(store: &LoginsConfig, id: Uuid, name: &str) -> Result<(), GatewayError> {
    run(&store.remove_command, id, name, None, "remove").await?;
    Ok(())
}

/// A command's process group, stopped whole when this is dropped with the
/// command still running: it took too long, or nobody waits for it now.
struct CommandGroup(Option<u32>);

impl Drop for CommandGroup {
    fn drop(&mut self) {
        if let Some(group) = self.0.and_then(|id| libc::pid_t::try_from(id).ok()) {
            // Safety: the call takes no pointer. The command leads the group
            // and has not been waited for, so its id is still its own.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
    }
}

/// Run one of the person's commands for the login `id`, with `input` on its
/// standard input, and return what it prints. A failure says how the command
/// ended and leaves out what it printed, which could hold the value.
async fn run(
    command: &str,
    id: Uuid,
    name: &str,
    input: Option<&str>,
    doing: &str,
) -> Result<String, GatewayError> {
    let failed = |why: String| {
        GatewayError::RuntimeError(format!(
            "Your password store did not {doing} the login \"{name}\": {why}. Run the command \
             yourself on the machine Swage runs on to see what it says."
        ))
    };
    let mut process = tokio::process::Command::new("sh");
    process.arg("-c").arg(command);
    // A group of its own, so that what the command started goes with it.
    process.process_group(0);
    swage_sandbox::construct_environment(
        &mut process,
        swage_sandbox::CommandPlacement::OperatorAccount,
    );
    let mut child = process
        .env("SWAGE_LOGIN_ID", id.to_string())
        .env("SWAGE_LOGIN_NAME", name)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| failed(format!("its command could not be started ({error})")))?;
    let group = child.id();
    let stdin = child.stdin.take();
    let written = async {
        if let (Some(mut stdin), Some(input)) = (stdin, input) {
            // A command that does not read its input still says by its exit
            // whether it did its work.
            let _ = stdin.write_all(input.as_bytes()).await;
            let _ = stdin.shutdown().await;
        }
    };
    let finished = async {
        let ((), output) = tokio::join!(written, child.wait_with_output());
        output
    };
    tokio::pin!(finished);
    // Goes before the command itself does, while the id is still the group's.
    let mut group = CommandGroup(group);
    let output = tokio::time::timeout(TIME_LIMIT, &mut finished)
        .await
        .map_err(|_| {
            failed(format!(
                "its command was still running after {} seconds",
                TIME_LIMIT.as_secs()
            ))
        })?
        .map_err(|error| failed(format!("its command could not be followed ({error})")))?;
    group.0 = None;
    if !output.status.success() {
        return Err(failed(format!("its command ended with {}", output.status)));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| failed("its command printed something that is not text".into()))
}
