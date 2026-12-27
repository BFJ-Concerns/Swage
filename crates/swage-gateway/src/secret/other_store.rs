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

use super::{SecretManager, SecretProblem, SecretProblemKind};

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

/// A direct command registration has no right to change entries in the
/// configured store, even if somebody copied another login's metadata.
pub(super) fn strip_keeping(metadata: &mut Value) {
    if let Some(fields) = metadata.as_object_mut() {
        fields.remove(KEPT_WITH);
    }
}

pub(super) fn saved(record: &SecretRecord) -> bool {
    record.backend_kind == super::COMMAND_BACKEND && record.metadata.get(KEPT_WITH).is_some()
}

/// The first save uses the login id. Every replacement gets a fresh address
/// so an interrupted save can never change what the current owner can read.
pub(super) fn note_keeping(store: &LoginsConfig, metadata: &mut Value, entry: Uuid) -> Uuid {
    let notice = Uuid::new_v4();
    if !metadata.is_object() {
        *metadata = json!({});
    }
    metadata[KEPT_WITH] = json!({
        "save_command": store.save_command,
        "remove_command": store.remove_command,
        "entry_id": entry,
        "notice_id": notice,
    });
    notice
}

pub(super) fn notice_id(record: &SecretRecord) -> Option<Uuid> {
    record.metadata[KEPT_WITH]["notice_id"]
        .as_str()?
        .parse()
        .ok()
}

fn entry_id(record: &SecretRecord) -> Uuid {
    record.metadata[KEPT_WITH]["entry_id"]
        .as_str()
        .and_then(|value| value.parse().ok())
        .unwrap_or(record.id)
}

/// Only the same three commands can be assumed to reach the saved entry.
pub(super) fn keeps(store: &LoginsConfig, record: &SecretRecord) -> bool {
    let kept = &record.metadata[KEPT_WITH];
    is_set(store)
        && saved(record)
        && record.external_reference.as_deref() == Some(store.read_command.as_str())
        && kept["save_command"] == store.save_command
        && kept["remove_command"] == store.remove_command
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
    let value = run(command, entry_id(record), &record.name, None, "read").await?;
    let value = value.trim_end_matches(['\r', '\n']);
    if value.trim().is_empty() {
        return Err(GatewayError::ValidationError(format!(
            "Your password store returned an empty value for \"{}\".",
            record.name
        )));
    }
    Ok(value.to_owned())
}

/// The command that reads `record`, as the person can run it themselves: the
/// entry's id stands where the command names the variable that holds it.
pub(super) fn read_by_hand(record: &SecretRecord) -> String {
    command_for(
        record.external_reference.as_deref().unwrap_or_default(),
        entry_id(record),
    )
}

fn command_for(command: &str, entry: Uuid) -> String {
    let id = entry.to_string();
    command
        .replace("${SWAGE_LOGIN_ID}", &id)
        .replace("$SWAGE_LOGIN_ID", &id)
}

impl SecretManager {
    /// Keep the address before starting the command. Only the local commit
    /// makes it current. Dropping this future at any await leaves a notice
    /// for every entry whose removal is uncertain, without a value on disk.
    pub(super) async fn publish_entry(
        &self,
        login: Uuid,
        name: &str,
        entry: Uuid,
        notice: Uuid,
        value: &str,
        publish: impl Future<Output = Result<SecretRecord, GatewayError>>,
    ) -> Result<SecretRecord, GatewayError> {
        if self.stopping.is_cancelled() {
            return Err(GatewayError::RuntimeError("Swage is stopping.".into()));
        }
        let command = command_for(&self.store.read_command, entry);
        self.storage
            .record_password_store_notice(
                login,
                SecretProblem {
                    secret_id: notice,
                    name: format!("{name} (unused entry)"),
                    kind: SecretProblemKind::LeftInOwnStore,
                    detail: format!(
                        "Swage does not use this entry. It may still be in your password store. \
                         Check entry {entry} and remove it there if present. Removing it here \
                         clears only this notice. Its read command is {command}"
                    ),
                },
            )
            .await
            .map_err(GatewayError::Storage)?;
        let result = async {
            tokio::select! {
                biased;
                () = self.stopping.cancelled() => {
                    return Err(GatewayError::RuntimeError("Swage is stopping.".into()));
                }
                result = run(&self.store.save_command, entry, name, Some(value), "save") => {
                    result?;
                }
            }
            publish.await
        }
        .await;
        match result {
            Ok(record) => {
                self.storage
                    .registered_secret_values()
                    .keep_read(login, value);
                Ok(record)
            }
            Err(error) => {
                // If the commit could not be confirmed, never erase an entry
                // without first establishing that nothing points to it.
                let detached = self.storage.password_store_notices().await;
                if detached.is_ok_and(|all| all.iter().any(|(_, n)| n.secret_id == notice))
                    && self.discard_entry(entry, name, notice).await
                {
                    return Err(error);
                }
                self.storage.registered_secret_values().keep_given(value);
                Err(GatewayError::RuntimeError(format!(
                    "{error}. Check Logins for the current login and any unused entry in your password store."
                )))
            }
        }
    }

    /// Called only after the switch or deletion has committed.
    pub(super) async fn discard_previous(&self, record: &SecretRecord) -> bool {
        let Some(notice) = notice_id(record) else {
            return false;
        };
        self.discard_entry(entry_id(record), &record.name, notice)
            .await
    }

    async fn discard_entry(&self, entry: Uuid, name: &str, notice: Uuid) -> bool {
        if self.stopping.is_cancelled() {
            return false;
        }
        if let Err(error) = run(&self.store.remove_command, entry, name, None, "remove").await {
            tracing::warn!(%entry, %error, "could not confirm removal from the password store");
            return false;
        }
        if let Err(error) = self.storage.clear_password_store_notice(notice).await {
            tracing::warn!(%entry, %error, "the password store entry was removed but its notice remains");
        }
        true
    }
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
            stdin.write_all(input.as_bytes()).await?;
            stdin.shutdown().await?;
        }
        Ok::<(), std::io::Error>(())
    };
    let finished = async {
        let (written, output) = tokio::join!(written, child.wait_with_output());
        written.and(output)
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
