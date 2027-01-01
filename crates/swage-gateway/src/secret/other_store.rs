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
//! An entry goes by the id in `SWAGE_LOGIN_ID`, which every save has its own
//! of, so a save can fail and leave the login it was to replace as it was. A
//! person's commands may go by the name instead, or by anything else, and a
//! save would then write over what is there. So the place a login is about to
//! be saved in is read first, and a save that would write over something is
//! refused. A locked store and an empty place both fail to be read, so a read
//! that fails refuses the save as well, unless the commands go by the id and
//! there is nothing to write over. An entry is removed after a replacement only
//! where it is known to be another than the one in use. The name an entry was
//! saved under is kept with it, and goes with it to every command, whatever the
//! login has been renamed to since.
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
use swage_storage::{NewSecretRecord, SecretRecord};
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

/// The `metadata` key under which a login read with a command the person gave
/// says what it was called when they gave it.
const REGISTERED_AS: &str = "registered_as";

/// Keep with a login read by a command of the person's own the `name` its
/// command is given, which a rename leaves as it is. Such a login has no right
/// to change entries in the configured store, even if somebody copied another's
/// metadata.
pub(super) fn note_registered(metadata: &mut Value, name: &str) {
    if !metadata.is_object() {
        *metadata = json!({});
    }
    if let Some(fields) = metadata.as_object_mut() {
        fields.remove(KEPT_WITH);
        fields.insert(REGISTERED_AS.into(), json!(name));
    }
}

pub(super) fn saved(record: &SecretRecord) -> bool {
    record.backend_kind == super::COMMAND_BACKEND && record.metadata.get(KEPT_WITH).is_some()
}

/// The first save uses the login id. Every replacement gets a fresh address
/// so an interrupted save can never change what the current owner can read.
pub(super) fn note_keeping(
    store: &LoginsConfig,
    metadata: &mut Value,
    entry: Uuid,
    name: &str,
) -> Uuid {
    let notice = Uuid::new_v4();
    if !metadata.is_object() {
        *metadata = json!({});
    }
    metadata[KEPT_WITH] = json!({
        "save_command": store.save_command,
        "remove_command": store.remove_command,
        "entry_id": entry,
        "entry_name": name,
        "notice_id": notice,
    });
    notice
}

pub(super) fn notice_id(record: &SecretRecord) -> Option<Uuid> {
    id_in(&record.metadata, "notice_id")
}

fn id_in(metadata: &Value, key: &str) -> Option<Uuid> {
    metadata[KEPT_WITH][key].as_str()?.parse().ok()
}

fn entry_id(record: &SecretRecord) -> Uuid {
    id_in(&record.metadata, "entry_id").unwrap_or(record.id)
}

/// The name the entry was saved under or its command given for, which a command
/// that goes by the name still needs once the login has been given another.
pub(super) fn entry_name(record: &SecretRecord) -> &str {
    record.metadata[KEPT_WITH]["entry_name"]
        .as_str()
        .or_else(|| record.metadata[REGISTERED_AS].as_str())
        .unwrap_or(&record.name)
}

/// Whether each command says for itself that it goes by the entry's id. One
/// that does not may still, in a script of the person's own.
fn go_by_the_id(store: &LoginsConfig) -> bool {
    [
        &store.save_command,
        &store.read_command,
        &store.remove_command,
    ]
    .iter()
    .all(|command| command.contains("SWAGE_LOGIN_ID"))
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
    let value = run(command, entry_id(record), entry_name(record), None, "read").await?;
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

/// What the store has where a login is, or is about to be saved.
#[derive(Clone, Copy)]
pub(super) enum Place {
    Empty,
    Taken,
    /// The read failed, as it does for an empty place and for a locked store.
    Unknown,
}

/// What the person is told of the entry `entry` once nothing here uses it.
fn left_behind(
    name: &str,
    entry: Uuid,
    notice: Uuid,
    read_command: &str,
    by_the_id: bool,
) -> SecretProblem {
    let command = command_for(read_command, entry);
    let or_leave_it = if by_the_id {
        ""
    } else {
        "If your commands go by the login's name, it can be the one in use: leave it if it holds \
         the value you use now. "
    };
    SecretProblem {
        secret_id: notice,
        name: format!("{name} (unused entry)"),
        kind: SecretProblemKind::LeftInOwnStore,
        detail: format!(
            "Unused entry that may still exist in your password store (entry {entry}). Remove it \
             there if present. {or_leave_it}Clearing this notice does not touch your password \
             store. Read command: {command}"
        ),
    }
}

impl SecretManager {
    /// Keep for `login`, which a recovery export brings with its entry in the
    /// person's password store, what they are told once nothing uses that
    /// entry. A login stored here has it from its save.
    pub(crate) async fn note_imported_entry(
        &self,
        login: &NewSecretRecord,
    ) -> Result<(), GatewayError> {
        let Some(notice) = id_in(&login.metadata, "notice_id") else {
            return Ok(());
        };
        let kept = &login.metadata[KEPT_WITH];
        let command = |key: &str| kept[key].as_str().unwrap_or_default().to_owned();
        let store = LoginsConfig {
            save_command: command("save_command"),
            read_command: login.external_reference.clone().unwrap_or_default(),
            remove_command: command("remove_command"),
        };
        self.storage
            .record_password_store_notice(
                login.id,
                left_behind(
                    kept["entry_name"].as_str().unwrap_or(&login.name),
                    id_in(&login.metadata, "entry_id").unwrap_or(login.id),
                    notice,
                    &store.read_command,
                    go_by_the_id(&store),
                ),
            )
            .await
            .map_err(GatewayError::Storage)
    }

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
        replaces: bool,
        publish: impl Future<Output = Result<SecretRecord, GatewayError>>,
    ) -> Result<SecretRecord, GatewayError> {
        if self.stopping.is_cancelled() {
            return Err(GatewayError::RuntimeError("Swage is stopping.".into()));
        }
        let by_the_id = go_by_the_id(&self.store);
        match self.place_of(entry, name).await? {
            Place::Empty => {}
            Place::Unknown if by_the_id => {}
            Place::Unknown => {
                return Err(GatewayError::ValidationError(format!(
                    "Could not check whether \"{name}\" already exists in your password store, \
                     so nothing was saved. The read command failed (which happens for both \
                     missing entries and a locked store). In Settings → Logins, make the read \
                     command succeed with empty output when an entry is missing. Switching all \
                     three commands to SWAGE_LOGIN_ID avoids this for logins saved afterwards, \
                     though existing logins saved under the old commands will no longer offer \
                     New value."
                )));
            }
            Place::Taken if replaces => {
                return Err(GatewayError::ValidationError(format!(
                    "Your password store already has an entry where \"{name}\" would be saved, \
                     so nothing was saved. Your commands look up logins by name instead of \
                     SWAGE_LOGIN_ID. Update this login directly in your password store. \
                     Switching all three commands in Settings → Logins to SWAGE_LOGIN_ID lets \
                     Swage replace logins saved afterwards here, while existing logins saved \
                     under the old commands keep working but no longer offer New value."
                )));
            }
            Place::Taken => {
                return Err(GatewayError::ValidationError(format!(
                    "Your password store already has an entry where \"{name}\" would be saved, \
                     so this new login was not created. Your commands look up logins by name \
                     instead of SWAGE_LOGIN_ID, and updating the entry in your password store \
                     will not add it to Swage. Save it under another name, or switch all three \
                     commands in Settings → Logins to SWAGE_LOGIN_ID so new logins save by ID \
                     (existing logins saved under the old commands keep working but no longer \
                     offer New value)."
                )));
            }
        }
        self.storage
            .record_password_store_notice(
                login,
                left_behind(name, entry, notice, &self.store.read_command, by_the_id),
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
                    && (by_the_id || !replaces)
                    && self.discard_entry(entry, name, notice).await
                {
                    return Err(error);
                }
                self.storage.registered_secret_values().keep_given(value);
                Err(GatewayError::RuntimeError(format!(
                    "{}. Check Logins for the current login and any unused entry in your password store.",
                    error.to_string().trim_end_matches('.')
                )))
            }
        }
    }

    /// What the store has where the entry `entry` called `name` goes.
    async fn place_of(&self, entry: Uuid, name: &str) -> Result<Place, GatewayError> {
        let read = self
            .until_stopping(Box::pin(output_of(
                &self.store.read_command,
                entry,
                name,
                None,
                "read",
            )))
            .await?;
        Ok(if !read.stdout.trim_ascii().is_empty() {
            Place::Taken
        } else if read.status.success() {
            Place::Empty
        } else {
            Place::Unknown
        })
    }

    /// `command`, given up when the gateway stops: a store that waits to be
    /// unlocked holds up no shutdown.
    async fn until_stopping<T>(
        &self,
        command: impl Future<Output = Result<T, GatewayError>>,
    ) -> Result<T, GatewayError> {
        tokio::select! {
            biased;
            () = self.stopping.cancelled() => {
                Err(GatewayError::RuntimeError("Swage is stopping.".into()))
            }
            ended = command => ended,
        }
    }

    /// Called only once `record` is deleted here.
    pub(super) async fn discard_removed(&self, record: &SecretRecord) -> bool {
        let Some(notice) = notice_id(record) else {
            return false;
        };
        if self.shares_its_entry(record).await {
            return false;
        }
        self.discard_entry(entry_id(record), entry_name(record), notice)
            .await
    }

    /// What the store has under the entry of `record`, asked before a
    /// replacement is saved. The replacement is saved only in a place that is
    /// empty, so an entry that is there now is another than the replacement's,
    /// whatever the commands go by.
    pub(super) async fn before_replacing(
        &self,
        record: &SecretRecord,
    ) -> Result<Place, GatewayError> {
        if go_by_the_id(&self.store) {
            return Ok(Place::Taken);
        }
        self.place_of(entry_id(record), entry_name(record)).await
    }

    /// Called only once another entry has taken the place of `previous` here.
    /// `was` is what [`Self::before_replacing`] found.
    pub(super) async fn discard_replaced(&self, previous: &SecretRecord, was: Place) {
        let Some(notice) = notice_id(previous) else {
            return;
        };
        match was {
            Place::Taken if !self.shares_its_entry(previous).await => {
                self.discard_entry(entry_id(previous), entry_name(previous), notice)
                    .await;
            }
            // Nothing was left of it, and the replacement can stand there now.
            Place::Empty => {
                if let Err(error) = self.storage.clear_password_store_notice(notice).await {
                    tracing::warn!(%error, "a notice about a password store entry that has gone remains");
                }
            }
            Place::Taken | Place::Unknown => {}
        }
    }

    /// Whether another login here may be read from the entry of `record`. By
    /// commands that go by the name it is, where it was saved under the name
    /// this one had, once this one's own entry had gone.
    async fn shares_its_entry(&self, record: &SecretRecord) -> bool {
        if go_by_the_id(&self.store) {
            return false;
        }
        match self.storage.list_secrets().await {
            Ok(all) => all.iter().any(|other| {
                other.id != record.id
                    && keeps(&self.store, other)
                    && super::same_login_name(entry_name(other), entry_name(record))
            }),
            Err(error) => {
                tracing::warn!(%error, "could not tell whether a password store entry is in use");
                true
            }
        }
    }

    async fn discard_entry(&self, entry: Uuid, name: &str, notice: Uuid) -> bool {
        let removed = self
            .until_stopping(run(&self.store.remove_command, entry, name, None, "remove"))
            .await;
        if let Err(error) = removed {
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

fn failed(doing: &str, name: &str, why: String) -> GatewayError {
    GatewayError::RuntimeError(format!(
        "Your password store could not {doing} \"{name}\": {why}. Run the command on the gateway \
         machine to see the full error."
    ))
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
    let output = Box::pin(output_of(command, id, name, input, doing)).await?;
    if !output.status.success() {
        let why = format!("its command ended with {}", output.status);
        return Err(failed(doing, name, why));
    }
    String::from_utf8(output.stdout).map_err(|_| {
        let why = "its command printed something that is not text".to_owned();
        failed(doing, name, why)
    })
}

/// How one of the person's commands ended, where it was seen to end.
async fn output_of(
    command: &str,
    id: Uuid,
    name: &str,
    input: Option<&str>,
    doing: &str,
) -> Result<std::process::Output, GatewayError> {
    let failed = |why: String| failed(doing, name, why);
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
    Ok(output)
}
