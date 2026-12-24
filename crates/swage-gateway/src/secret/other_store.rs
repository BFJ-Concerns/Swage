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
//! A command is run when a login is used and at no other time, so a store
//! that asks to be unlocked asks when something wants a login. The value last
//! read is kept in memory, so that it goes on being blanked from what Swage
//! records.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use swage_core::GatewayError;
use swage_protocol::client::runtime_settings::LoginsConfig;
use swage_storage::SecretRecord;
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

/// How long a store's command may take. It is long enough for a person to
/// unlock the store when it asks.
const TIME_LIMIT: Duration = Duration::from_secs(60);

/// The value each command-backed secret last gave this process. It is shared
/// by every secret manager, which each keep nothing of their own.
static LAST_READ: LazyLock<Mutex<HashMap<Uuid, String>>> = LazyLock::new(Mutex::default);

fn last_read() -> std::sync::MutexGuard<'static, HashMap<Uuid, String>> {
    LAST_READ.lock().unwrap_or_else(|error| error.into_inner())
}

/// The value the secret last gave, where it has been read since the gateway
/// started.
pub(super) fn last_value(id: Uuid) -> Option<String> {
    last_read().get(&id).cloned()
}

pub(super) fn keep_last_value(id: Uuid, value: &str) {
    last_read().insert(id, value.to_owned());
}

pub(super) fn forget_last_value(id: Uuid) {
    last_read().remove(&id);
}

/// Whether `[logins]` names a store of the person's own.
pub(super) fn is_set(store: &LoginsConfig) -> bool {
    !store.save_command.trim().is_empty()
}

/// Whether `record` is a login the `[logins]` store keeps, so that Swage may
/// replace and remove it there.
pub(super) fn keeps(store: &LoginsConfig, record: &SecretRecord) -> bool {
    is_set(store)
        && record.backend_kind == super::COMMAND_BACKEND
        && record.external_reference.as_deref() == Some(store.read_command.as_str())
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
    let value = value.trim_end_matches(['\r', '\n']).to_owned();
    keep_last_value(record.id, &value);
    Ok(value)
}

/// Save a login's value in the store, replacing the one it has.
pub(super) async fn save(
    store: &LoginsConfig,
    id: Uuid,
    name: &str,
    value: &str,
) -> Result<(), GatewayError> {
    run(&store.save_command, id, name, Some(value), "save").await?;
    keep_last_value(id, value);
    Ok(())
}

/// Remove a login from the store.
pub(super) async fn remove(store: &LoginsConfig, id: Uuid, name: &str) -> Result<(), GatewayError> {
    run(&store.remove_command, id, name, None, "remove").await?;
    forget_last_value(id);
    Ok(())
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
    let output = tokio::time::timeout(TIME_LIMIT, finished)
        .await
        .map_err(|_| {
            failed(format!(
                "its command was still running after {} seconds",
                TIME_LIMIT.as_secs()
            ))
        })?
        .map_err(|error| failed(format!("its command could not be followed ({error})")))?;
    if !output.status.success() {
        return Err(failed(format!("its command ended with {}", output.status)));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| failed("its command printed something that is not text".into()))
}
