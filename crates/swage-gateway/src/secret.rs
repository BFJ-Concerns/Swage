//! The governed secret system: every credential the gateway uses resolves
//! through one manager, by reference, with an audit event per access and
//! the resolved value registered for redaction.
//!
//! A secret's `backend_kind` names where its value lives, and a resolution
//! reads that backend **every time** — nothing is copied into a second
//! store at creation, so material that changes underneath the record (a
//! harness refreshing its own OAuth tokens) is current at the next access.
//! Four backends:
//!
//! - `managed` — the value is encrypted at rest in the gateway's own store.
//! - `env` — `external_reference` names an environment variable.
//! - `file` — `external_reference` names a file on the gateway host;
//!   `metadata.json_pointer` optionally selects one field of a JSON
//!   document (RFC 6901), which is how a harness-owned auth store such as
//!   the Codex CLI's is brought under governance without moving it.
//! - `command` — `external_reference` is a command line that prints the value
//!   on the gateway host, which is how a login stays in a password store of
//!   the person's own (`other_store`).
//!
//! These entries are also the one list of the logins the person has trusted
//! Swage with. A secret of a kind Swage presents for itself, such as a model
//! provider's key, is shown there and given to nobody. Any other is a login:
//! beside its value the entry keeps what the login is for, which agents may
//! use it, whether it waits for the person's yes and how long it is kept.
//! Whether a run may use one is `crate::login`'s to say.

mod one_time_code;
mod other_store;

use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use futures::FutureExt;
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use swage_core::secret_masking::{
    RegisteredSecretValues, RenewingSecretFile, SHORTEST_MASKED_SECRET, is_long_enough_to_mask,
};
use swage_core::{GatewayError, StorageError};
use swage_storage::{
    NewAuditEvent, NewSecretRecord, SecretRecord, managed_secret_encryption_diagnostics,
    model::{KeptUntil, LoginAnswer, LoginDetails, SecretRotation},
    store::Storage,
};

use swage_protocol::client::runtime_settings::LoginsConfig;
use swage_protocol::hosting::MAX_GENERATED_SECRET_LENGTH;

use one_time_code::OneTimeCodes;

use crate::config_change::{ConfigChangeCaller, HeldConfigChangeCaller, RouteCaller};
use crate::one_at_a_time::OneAtATime;

/// Backend identifiers as stored in `secrets.backend_kind`.
pub const MANAGED_BACKEND: &str = "managed";
pub const ENV_BACKEND: &str = "env";
pub const FILE_BACKEND: &str = "file";
pub const COMMAND_BACKEND: &str = "command";

/// The kind of login whose stored value is a site's setup key and whose use
/// gives the code that holds at the moment.
const ONE_TIME_CODES: &str = "totp_secret";

/// How long a one-time code is masked after the next has taken its place. A
/// site goes on taking the last code for a little while, and it is of no use to
/// anyone by then.
const CODE_MASKED_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The `metadata` key under which a `file` secret names the JSON field to
/// read. Absent, the whole file (trimmed) is the value.
pub const FILE_JSON_POINTER_KEY: &str = "json_pointer";

/// The scope of a secret kept for one website: `scope_id` is the site's
/// origin, such as `https://example.org`.
pub const SITE_SCOPE: &str = "site";
/// The scope of a secret kept for whatever in the installation takes one of
/// its kind.
pub const GLOBAL_SCOPE: &str = "global";

/// The kinds of credential one part of Swage takes and presents for itself,
/// each with what takes it. A secret of one of these kinds is for that part
/// however widely it is scoped, so no scope hands it to a website: a
/// provider's key pasted in Settings is kept at the global scope so that any
/// provider can be pointed at it.
const KINDS_SWAGE_PRESENTS: &[(&str, &str)] = &[
    ("provider_key", "a model provider's key"),
    ("channel_token", "a channel's token"),
    ("device_credential", "a device's credential"),
    ("shared_token", "a device's token"),
    ("plugin_secret", "a plugin's secret"),
    ("oauth_access_token", "a sign-in's token"),
    ("oauth_refresh_token", "a sign-in's token"),
];

/// Why a login added by itself is refused.
const WOULD_ANSWER: &str = "An agent is waiting for a login with that name. Give this login a \
     different name or answer the request.";

/// The owner of a secret an installed program keeps for itself.
const HARNESS_OWNER: &str = "harness";

/// What takes a secret of this kind and presents it itself, for one of
/// [`KINDS_SWAGE_PRESENTS`].
pub(crate) fn presented_by_swage(material_kind: &str) -> Option<&'static str> {
    KINDS_SWAGE_PRESENTS
        .iter()
        .find(|(kind, _)| *kind == material_kind)
        .map(|(_, what)| *what)
}

/// Whether `record` is a login an agent may be allowed to use, and not a
/// credential Swage presents for itself.
pub(crate) fn is_login(record: &SecretRecord) -> bool {
    presented_by_swage(&record.material_kind).is_none()
}

/// Whether what uses `record` is given a code made from its value and not the
/// value itself.
pub(crate) fn gives_one_time_codes(record: &SecretRecord) -> bool {
    record.material_kind == ONE_TIME_CODES
}

pub use swage_protocol::hosting::{
    ChangeSecretRequest, CreateSecretRequest, GenerateSecretRequest, RotateSecretRequest,
    SecretListResponse, SecretProblem, SecretProblemKind, SecretRemovalResponse, SecretResponse,
    SecretValidationResponse,
};

#[derive(Clone)]
pub struct SecretManager {
    storage: Arc<dyn Storage>,
    /// Whose management a change is: the person at a client unless
    /// [`SecretManager::made_for`] names an agent's session. The record of
    /// each creation, rotation, revocation and restoration names it, and an
    /// agent's change is held to what an agent may do.
    caller: HeldConfigChangeCaller,
    /// The password store that keeps the logins somebody stores, where the
    /// person has named one of their own ([`SecretManager::storing_in`]).
    store: LoginsConfig,
    stopping: CancellationToken,
    /// Shared by every manager made from this one, so that a login is never
    /// removed at its end while a change gives it a later one.
    retention: Arc<OneAtATime<Uuid>>,
    /// Shared likewise, by the name in lower case. A name is found free and
    /// then given with nobody else taking it between, though the person's
    /// password store may be a minute saving the login.
    names: Arc<OneAtATime<String>>,
    /// A Codex finishing a turn can renew tokens in its original folder
    /// after a different one has been chosen.
    codex_auth_stores: Arc<Mutex<Vec<PathBuf>>>,
}

pub use swage_storage::model::{AGENT_OWNER, PERSON_OWNER};

/// What of a secret something was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Given {
    Value,
    Username,
}

#[derive(Debug, Clone)]
pub struct ResolvedSecret {
    pub record: SecretRecord,
    pub value: String,
    /// When the backend last changed the material, where the backend can
    /// say — a `file` secret's modification time. `None` for backends that
    /// hold no such fact.
    pub observed_at: Option<DateTime<Utc>>,
}

/// A value read from a secret's backend, before material validation.
struct BackendValue {
    value: String,
    observed_at: Option<DateTime<Utc>>,
}

/// Validate a creation and fix the new secret's identity without writing
/// anything, so a caller can name its reference before the secret exists.
pub(crate) fn prepare_secret_creation(
    request: CreateSecretRequest,
) -> Result<NewSecretRecord, GatewayError> {
    validate_secret_request(&request)?;
    let scope_id = match request.scope_kind.trim() {
        SITE_SCOPE => Some(site_scope_origin(request.scope_id.as_deref())?),
        _ => request.scope_id,
    };
    Ok(NewSecretRecord {
        id: Uuid::new_v4(),
        name: request.name.trim().to_string(),
        material_kind: request.material_kind.trim().to_string(),
        owner_kind: request.owner_kind.trim().to_string(),
        backend_kind: request.backend_kind.trim().to_string(),
        scope_kind: request.scope_kind.trim().to_string(),
        scope_id,
        external_reference: request.external_reference,
        metadata: request.metadata.unwrap_or_else(|| json!({})),
        value: request.value,
        details: tidy_details(request.details)?,
    })
}

/// The reference a prepared secret has once it is created.
pub(crate) fn prepared_secret_reference(record: &NewSecretRecord) -> String {
    SecretAuditSubject::from(record).reference
}

struct SecretAuditSubject<'a> {
    id: Uuid,
    reference: String,
    material_kind: &'a str,
    owner_kind: &'a str,
    scope_kind: &'a str,
    scope_id: &'a Option<String>,
    backend_kind: &'a str,
}

impl<'a> From<&'a NewSecretRecord> for SecretAuditSubject<'a> {
    fn from(record: &'a NewSecretRecord) -> Self {
        Self {
            id: record.id,
            reference: format!("secret://{}/{}", record.backend_kind, record.id),
            material_kind: &record.material_kind,
            owner_kind: &record.owner_kind,
            scope_kind: &record.scope_kind,
            scope_id: &record.scope_id,
            backend_kind: &record.backend_kind,
        }
    }
}

impl<'a> From<&'a SecretRecord> for SecretAuditSubject<'a> {
    fn from(record: &'a SecretRecord) -> Self {
        Self {
            id: record.id,
            reference: record.reference.clone(),
            material_kind: &record.material_kind,
            owner_kind: &record.owner_kind,
            scope_kind: &record.scope_kind,
            scope_id: &record.scope_id,
            backend_kind: &record.backend_kind,
        }
    }
}

fn secret_event(
    record: SecretAuditSubject<'_>,
    event_kind: &str,
    summary: &str,
    metadata: Value,
) -> NewAuditEvent {
    NewAuditEvent {
        id: format!("secret-{}-{}", event_kind, Uuid::new_v4()),
        session_id: None,
        entity_kind: "secret".into(),
        entity_id: record.id.to_string(),
        event_kind: event_kind.into(),
        summary: summary.into(),
        metadata: json!({
            "reference": record.reference,
            "material_kind": record.material_kind,
            "owner_kind": record.owner_kind,
            "scope_kind": record.scope_kind,
            "scope_id": record.scope_id,
            "backend_kind": record.backend_kind,
            "detail": metadata
        }),
    }
}

/// Refuse a secret said to be an agent's by anyone but an agent: the owner
/// [`AGENT_OWNER`] is the gateway's word that the value is an agent's, on
/// which an agent may grant it to a plugin.
fn refuse_an_agents_name(owner_kind: &str) -> Result<(), GatewayError> {
    if owner_kind.trim() == AGENT_OWNER {
        return Err(GatewayError::ValidationError(format!(
            "The owner \"{AGENT_OWNER}\" marks a secret an agent stored, whose value an agent may \
             hand to a plugin. Send another `owner_kind`, such as \"{PERSON_OWNER}\"."
        )));
    }
    Ok(())
}

/// Refuse what an agent may not store: a secret read from the gateway's
/// environment or a file on its host, which would give the agent a value it
/// cannot read itself, and a secret it does not own as [`AGENT_OWNER`].
fn refuse_an_agents_creation(backend_kind: &str, owner_kind: &str) -> Result<(), GatewayError> {
    if backend_kind.trim() != MANAGED_BACKEND {
        return Err(GatewayError::ValidationError(format!(
            "An agent stores only a managed secret, whose value it gives: send `backend_kind` \
             \"{MANAGED_BACKEND}\" with the `value`. A secret read from the gateway's \
             environment or from a file on its host is the person's to register."
        )));
    }
    if owner_kind.trim() != AGENT_OWNER {
        return Err(GatewayError::ValidationError(format!(
            "A secret an agent stores is marked as an agent's own, which is what lets an agent \
             grant it to a plugin later: send `owner_kind` \"{AGENT_OWNER}\"."
        )));
    }
    Ok(())
}

impl SecretManager {
    pub fn new(storage: Arc<dyn Storage>) -> Self {
        Self {
            storage,
            caller: ConfigChangeCaller::OPERATOR_HTTP.into(),
            store: LoginsConfig::default(),
            stopping: CancellationToken::new(),
            retention: Arc::default(),
            names: Arc::default(),
            codex_auth_stores: Arc::default(),
        }
    }

    /// This manager making the changes `caller` asks for, recorded as theirs.
    pub(crate) fn made_for(&self, caller: ConfigChangeCaller<'_>) -> Self {
        Self {
            storage: Arc::clone(&self.storage),
            caller: caller.into(),
            codex_auth_stores: Arc::clone(&self.codex_auth_stores),
            store: self.store.clone(),
            stopping: self.stopping.clone(),
            retention: Arc::clone(&self.retention),
            names: Arc::clone(&self.names),
        }
    }

    /// The gateway's manager making the changes `caller` asks for, with the
    /// logins it stores kept where the person's settings say.
    pub(crate) fn for_changes(
        state: &crate::state::AppState,
        caller: ConfigChangeCaller<'_>,
    ) -> Self {
        state
            .secret_manager
            .made_for(caller)
            .storing_in(&state.active_config().runtime.logins)
    }

    pub(crate) fn stopping_on(self, stopping: CancellationToken) -> Self {
        Self { stopping, ..self }
    }

    /// This manager keeping the logins it stores in the person's own password
    /// store, where `store` names one.
    pub(crate) fn storing_in(self, store: &LoginsConfig) -> Self {
        Self {
            store: store.clone(),
            ..self
        }
    }

    /// A record of this manager's change to `subject`, naming whose it is.
    fn management_event(
        &self,
        subject: SecretAuditSubject<'_>,
        event_kind: &str,
        summary: &str,
    ) -> NewAuditEvent {
        let caller = self.caller.caller();
        let (source, session_id) = caller.audit_fields();
        let mut event = secret_event(subject, event_kind, summary, json!({}));
        event.session_id = session_id;
        event.metadata["source"] = json!(source);
        event
    }

    /// What a change that gave a secret a value answers: the value too, for
    /// the person who made the change, and never for an agent, whatever its
    /// answers are masked for afterwards.
    fn answer_with(&self, record: SecretRecord, value: Option<String>) -> SecretResponse {
        let shown = value.filter(|_| !self.caller.caller().made_by_an_agent());
        SecretResponse {
            revealed_value: shown,
            ..self.shown(record)
        }
    }

    /// `record` as the person is shown it, without its value.
    pub(crate) fn shown(&self, record: SecretRecord) -> SecretResponse {
        let in_own_store = other_store::keeps(&self.store, &record);
        secret_response(record, in_own_store)
    }

    /// Make `change`, which gives the secret `id` the value `value`, masked
    /// from before it is written. The reading that follows a change can fail,
    /// or never run if the request ends first, and the value stays masked
    /// then. One the store refused stops being masked.
    async fn store_value<T>(
        &self,
        id: Uuid,
        value: Option<String>,
        change: impl Future<Output = Result<T, GatewayError>>,
    ) -> Result<T, GatewayError> {
        let held = value.map(|value| self.storage.registered_secret_values().hold(&value));
        let stored = change.await;
        match (&stored, held) {
            (Ok(_), Some(held)) => held.stored_as(id),
            (Ok(_), None) => {}
            (Err(_), held) => {
                drop(held);
                self.refresh_registered_values().await;
            }
        }
        stored
    }

    /// Write one secret's record and value to the store. The caller records
    /// the change and refreshes what is masked.
    pub(crate) async fn store_secret(
        &self,
        secret: NewSecretRecord,
    ) -> Result<SecretRecord, GatewayError> {
        self.save_record(secret, LoginAnswer::ByName).await
    }

    async fn save_record(
        &self,
        secret: NewSecretRecord,
        request: LoginAnswer,
    ) -> Result<SecretRecord, GatewayError> {
        self.store_value(secret.id, secret.value.clone(), async {
            self.storage
                .create_secret_answering(secret, request)
                .await?
                .ok_or_else(|| GatewayError::ValidationError(match request {
                    LoginAnswer::Separate => WOULD_ANSWER.into(),
                    _ => "This request was already answered or the login expired while it was being saved. Check Logins.".into(),
                }))
        })
        .await
    }

    /// Save `value` in the person's own password store and list `login`,
    /// which is read from there.
    async fn store_in_the_persons_store(
        &self,
        mut login: NewSecretRecord,
        value: &str,
        request: LoginAnswer,
    ) -> Result<SecretRecord, GatewayError> {
        let (id, name) = (login.id, login.name.clone());
        let _turn = self.retention.take_turn(id).await;
        let notice = other_store::note_keeping(&self.store, &mut login.metadata, id, &name);
        self.store_value(
            id,
            Some(value.to_owned()),
            Box::pin(self.publish_entry(
                id,
                &name,
                id,
                notice,
                value,
                false,
                self.save_record(login, request),
            )),
        )
        .await
    }

    pub async fn create_secret(
        &self,
        request: CreateSecretRequest,
    ) -> Result<SecretResponse, GatewayError> {
        if self.caller.caller().made_by_an_agent() {
            refuse_an_agents_creation(&request.backend_kind, &request.owner_kind)?;
        } else {
            refuse_an_agents_name(&request.owner_kind)?;
        }
        self.create_prepared(prepare_secret_creation(request)?)
            .await
    }

    /// Add from a form opened independently of any waiting question.
    pub(crate) async fn add_separate_login(
        &self,
        request: CreateSecretRequest,
    ) -> Result<SecretResponse, GatewayError> {
        if self.caller.caller().made_by_an_agent() {
            return Err(GatewayError::ValidationError(
                "Only the person can add a separate login here.".into(),
            ));
        }
        refuse_an_agents_name(&request.owner_kind)?;
        let prepared = prepare_secret_creation(request)?;
        // The store asks again as it saves. Asked first, nothing is put in the
        // person's own password store to be taken out again.
        let waiting = self.storage.waiting_login_requests(None).await?;
        if waiting.iter().any(|asked| prepared.would_answer(asked)) {
            return Err(GatewayError::ValidationError(WOULD_ANSWER.into()));
        }
        self.save_prepared(prepared, LoginAnswer::Separate).await
    }

    /// The login and the answer become visible in the same local write.
    pub(crate) async fn create_for_request(
        &self,
        id: Uuid,
        request: CreateSecretRequest,
    ) -> Result<SecretResponse, GatewayError> {
        if self.caller.caller().made_by_an_agent() {
            return Err(GatewayError::ValidationError(
                "Only the person can store a login for this request.".into(),
            ));
        }
        self.save_prepared(
            prepare_secret_creation(request)?,
            LoginAnswer::Requested(id),
        )
        .await
    }

    /// Create a secret prepared by [`prepare_secret_creation`] and record it.
    pub(crate) async fn create_prepared(
        &self,
        prepared: NewSecretRecord,
    ) -> Result<SecretResponse, GatewayError> {
        self.save_prepared(prepared, LoginAnswer::ByName).await
    }

    async fn save_prepared(
        &self,
        mut prepared: NewSecretRecord,
        request: LoginAnswer,
    ) -> Result<SecretResponse, GatewayError> {
        let value = prepared.value.clone();
        let is_login = presented_by_swage(&prepared.material_kind).is_none();
        let _name = if is_login {
            Some(self.take_name(&prepared.name, prepared.id).await?)
        } else {
            None
        };
        if is_login {
            self.refuse_an_end_that_has_come(prepared.details.kept_until.as_ref())
                .await?;
        }
        let elsewhere = is_login
            && prepared.backend_kind == MANAGED_BACKEND
            && other_store::is_set(&self.store);
        let record = if elsewhere && let Some(value) = prepared.value.take() {
            prepared.backend_kind = COMMAND_BACKEND.into();
            prepared.external_reference = Some(self.store.read_command.clone());
            self.store_in_the_persons_store(prepared, &value, request)
                .await?
        } else {
            if prepared.backend_kind == COMMAND_BACKEND {
                other_store::note_registered(&mut prepared.metadata, &prepared.name);
            }
            self.save_record(prepared, request).await?
        };
        self.storage
            .create_audit_event(self.management_event(
                SecretAuditSubject::from(&record),
                "created",
                "secret created",
            ))
            .await
            .map_err(GatewayError::Storage)?;
        self.refresh_registered_values().await;
        Ok(self.answer_with(record, value))
    }

    pub async fn generate_secret(
        &self,
        request: GenerateSecretRequest,
    ) -> Result<SecretResponse, GatewayError> {
        let generated_value = generate_material(&request.material_kind, request.length)?;
        let response = self
            .create_secret(CreateSecretRequest {
                name: request.name,
                material_kind: request.material_kind,
                owner_kind: request.owner_kind,
                backend_kind: "managed".to_string(),
                scope_kind: request.scope_kind,
                scope_id: request.scope_id,
                metadata: request.metadata,
                value: Some(generated_value),
                external_reference: None,
                details: request.details,
            })
            .await?;
        let id = response.id;
        let record = self
            .storage
            .get_secret(id)
            .await
            .map_err(GatewayError::Storage)?
            .ok_or_else(|| {
                GatewayError::Storage(StorageError::NotFound {
                    entity: "secret".into(),
                    id: id.to_string(),
                })
            })?;
        self.audit_secret_event(&record, "generated", "secret generated")
            .await?;
        Ok(response)
    }

    /// Change what a secret is listed as and what is kept with it.
    ///
    /// Which agents may use a login, whether it waits for the person's yes and
    /// how long it is kept are the person's to change once the login exists: an
    /// agent's change to those is refused, whoever stored the login.
    pub async fn change_secret(
        &self,
        id: Uuid,
        request: ChangeSecretRequest,
    ) -> Result<SecretResponse, GatewayError> {
        self.change_if_current(id, request, None).await
    }

    pub(crate) async fn change_if_current(
        &self,
        id: Uuid,
        request: ChangeSecretRequest,
        version: Option<DateTime<Utc>>,
    ) -> Result<SecretResponse, GatewayError> {
        let _turn = self.retention.take_turn(id).await;
        let existing = self.required_secret(id).await?;
        let name = request.name.trim().to_owned();
        if name.is_empty() {
            return Err(GatewayError::ValidationError(
                "secret name must not be empty".into(),
            ));
        }
        let details = tidy_details(request.details)?;
        let limits = |details: &LoginDetails| {
            (
                details.agents.clone(),
                details.waits_for_yes,
                details.kept_until.clone(),
            )
        };
        if self.caller.caller().made_by_an_agent() && limits(&details) != limits(&existing.details)
        {
            return Err(GatewayError::ValidationError(format!(
                "Which agents may use \"{}\", whether it waits for a yes and how long it is kept \
                 are the person's to change, in Settings under Logins. Send `agents`, \
                 `waits_for_yes` and `kept_until` as they stand to change the rest.",
                existing.name
            )));
        }
        let _name = if is_login(&existing) && name != existing.name {
            Some(self.take_name(&name, id).await?)
        } else {
            None
        };
        if is_login(&existing) && details.kept_until != existing.details.kept_until {
            self.refuse_an_end_that_has_come(details.kept_until.as_ref())
                .await?;
        }
        let changed = self
            .storage
            .set_secret_details_if_current(
                id,
                name,
                details,
                self.caller.caller().secret_change_maker(),
                version,
            )
            .await
            .map_err(refused_or_failed)?;
        let mut event = self.management_event(
            SecretAuditSubject::from(&changed),
            "changed",
            "changed what is kept with a secret",
        );
        event.metadata["previous"] = json!({ "name": existing.name, "details": existing.details });
        event.metadata["current"] = json!({ "name": changed.name, "details": changed.details });
        self.storage
            .create_audit_event(event)
            .await
            .map_err(GatewayError::Storage)?;
        Ok(self.shown(changed))
    }

    /// Give the asking agent access and settle its request together. Read
    /// the list of agents inside the same lock as a change from Settings,
    /// so another grant made while this window was open is kept.
    pub(crate) async fn grant_for_request(
        &self,
        request: &swage_storage::LoginRequest,
        id: Uuid,
    ) -> Result<Option<(swage_storage::LoginRequest, String)>, GatewayError> {
        let _turn = self.retention.take_turn(id).await;
        let usable = self.usable_logins().await?;
        let Some(login) = usable
            .into_iter()
            .find(|login| login.id == id && crate::login::request::fits(login, request))
        else {
            return Ok(None);
        };
        let mut details = login.details.clone();
        let mut grant = None;
        if let Some(agents) = &mut details.agents
            && !agents.contains(&request.agent_id)
        {
            if self.caller.caller().made_by_an_agent() {
                return Err(GatewayError::ValidationError(
                    "Only the person can change which agents may use a login.".into(),
                ));
            }
            agents.push(request.agent_id.clone());
            let mut event = self.management_event(
                SecretAuditSubject::from(&login),
                "changed",
                "changed what is kept with a secret",
            );
            event.metadata["previous"] = json!({ "name": login.name, "details": login.details });
            event.metadata["current"] = json!({ "name": login.name, "details": details });
            grant = Some(event);
        }
        Ok(self
            .storage
            .settle_login_request(request.id, Some(&login), grant)
            .await?
            .map(|settled| (settled, login.name)))
    }

    /// Remove a secret and its value for good. An agent removes only what an
    /// agent stored: a value the person gave cannot be brought back.
    pub async fn remove_secret(&self, id: Uuid) -> Result<SecretRemovalResponse, GatewayError> {
        let _turn = self.retention.take_turn(id).await;
        if !self.caller.caller().made_by_an_agent()
            && let Some((login, notice)) = self
                .storage
                .password_store_notices()
                .await?
                .into_iter()
                .find(|(_, notice)| notice.secret_id == id)
        {
            let _login = self.retention.take_turn(login).await;
            self.storage.clear_password_store_notice(id).await?;
            return Ok(SecretRemovalResponse {
                id,
                name: notice.name,
                value_left_in: Some("your password store if you have not removed it there".into()),
            });
        }
        let record = self.required_secret(id).await?;
        if self.caller.caller().made_by_an_agent() && record.owner_kind != AGENT_OWNER {
            return Err(GatewayError::ValidationError(format!(
                "\"{}\" is the person's own, so only they can remove it, in Settings under Logins. \
                 It can be revoked instead, which stops everything from using it until it is \
                 restored.",
                record.name
            )));
        }
        let value_left_in = self.remove(&record, "removed by hand").await?;
        self.refresh_registered_values().await;
        Ok(SecretRemovalResponse {
            id,
            value_left_in,
            name: record.name,
        })
    }

    /// Where the value of `record` stays when it is removed from Swage, in
    /// words for the person.
    fn outlives_removal(&self, record: &SecretRecord) -> Option<String> {
        let from = record.external_reference.as_deref().unwrap_or_default();
        match record.backend_kind.as_str() {
            ENV_BACKEND => Some(format!("the environment variable {from}")),
            FILE_BACKEND => Some(format!("the file {from}")),
            COMMAND_BACKEND => Some(format!(
                "your password store, where this command reads it: {}",
                other_store::read_by_hand(record)
            )),
            _ => None,
        }
    }

    /// Whether `record` is in the person's own password store and the commands
    /// they have set no longer remove it from there.
    fn is_stranded(&self, record: &SecretRecord) -> bool {
        record.backend_kind == COMMAND_BACKEND && !other_store::keeps(&self.store, record)
    }

    #[cfg(test)]
    pub(crate) async fn remove_ended(&self) -> Result<(), GatewayError> {
        let ended = self.storage.ended_secrets(Utc::now()).await?;
        self.remove_ended_among(ended).await;
        Ok(())
    }

    /// A local failure leaves the expired login for the next sweep. A
    /// failed external removal leaves a notice and is never retried.
    pub(crate) async fn remove_ended_among(&self, ended: Vec<SecretRecord>) {
        if ended.is_empty() {
            return;
        }
        for record in ended {
            if self.stopping.is_cancelled() {
                break;
            }
            if !self.is_stranded(&record)
                && let Err(error) = self.remove_if_ended(record.id).await
            {
                tracing::warn!(secret = %record.id, %error, "could not finish removing an expired login");
            }
        }
        self.refresh_registered_values().await;
    }

    /// Remove the login `id`, unless it was given a later end or removed since
    /// it was found to have ended.
    async fn remove_if_ended(&self, id: Uuid) -> Result<(), GatewayError> {
        let _turn = self.retention.take_turn(id).await;
        let record = self
            .storage
            .get_secret(id)
            .await
            .map_err(GatewayError::Storage)?;
        match record.filter(|record| record.ended_at.is_some()) {
            Some(record) => self.remove(&record, "kept only until now").await.map(drop),
            None => Ok(()),
        }
    }

    async fn remove(
        &self,
        record: &SecretRecord,
        why: &str,
    ) -> Result<Option<String>, GatewayError> {
        let mut event = self.management_event(
            SecretAuditSubject::from(record),
            "removed",
            "secret removed",
        );
        event.metadata["name"] = json!(record.name);
        event.metadata["why"] = json!(why);
        self.storage
            .remove_secret(record.id, self.caller.caller().secret_change_maker(), event)
            .await
            .map_err(GatewayError::Storage)?;
        if other_store::keeps(&self.store, record) && self.discard_removed(record).await {
            return Ok(None);
        }
        Ok(self.outlives_removal(record))
    }

    /// Take `name` for the login `id`, or refuse one another login has: a
    /// program asks for a login by its name, so a name finds one. Nobody else
    /// can take it until what this returns is dropped, which is once the login
    /// is stored under it.
    async fn take_name(&self, name: &str, id: Uuid) -> Result<OwnedMutexGuard<()>, GatewayError> {
        let turn = self.names.take_turn(name_as_compared(name)).await;
        let taken = self
            .storage
            .list_secrets()
            .await
            .map_err(GatewayError::Storage)?
            .into_iter()
            .any(|other| other.id != id && is_login(&other) && same_login_name(&other.name, name));
        if taken {
            return Err(GatewayError::ValidationError(format!(
                "There is already a login called \"{name}\". Give this one another name, or change \
                 the one you have."
            )));
        }
        Ok(turn)
    }

    /// Refuse to keep a login until something that is already over, which
    /// would remove it at once.
    async fn refuse_an_end_that_has_come(
        &self,
        kept_until: Option<&KeptUntil>,
    ) -> Result<(), GatewayError> {
        let Some(end) = kept_until else {
            return Ok(());
        };
        let over = self
            .storage
            .is_over(end.clone(), Utc::now())
            .await
            .map_err(GatewayError::Storage)?
            .then_some(match end {
                KeptUntil::Date { .. } => "That date has already passed",
                KeptUntil::Conversation { .. } => "That conversation is archived or deleted",
                KeptUntil::Schedule { .. } => "That schedule has made its last run or is deleted",
            });
        match over {
            Some(over) => Err(GatewayError::ValidationError(format!(
                "{over}, so the login would be removed at once. Choose how long to keep it."
            ))),
            None => Ok(()),
        }
    }

    pub async fn list_secrets(&self) -> Result<SecretListResponse, GatewayError> {
        let records = self
            .storage
            .list_secrets()
            .await
            .map_err(GatewayError::Storage)?;
        let ended = self
            .storage
            .ended_secrets(Utc::now())
            .await
            .map_err(GatewayError::Storage)?;
        let mut problems = self.problems(&records).await;
        for record in ended.iter().filter(|record| self.is_stranded(record)) {
            problems.retain(|problem| problem.secret_id != record.id);
            problems.push(SecretProblem {
                secret_id: record.id,
                name: record.name.clone(),
                kind: SecretProblemKind::LeftInOwnStore,
                detail: format!(
                    "It was kept only until now, so nothing can use it. The commands you have set \
                     do not remove it from the password store it is in, where this command reads \
                     it: {}. Remove it there, then remove it here.",
                    other_store::read_by_hand(record)
                ),
            });
        }
        for (login, notice) in self.storage.password_store_notices().await? {
            // A save waiting for an unlock has no local pointer yet.
            let Some(_turn) = self.retention.take_turn(login).now_or_never() else {
                continue;
            };
            // The save might have committed between the query and our turn.
            if self
                .storage
                .get_secret(login)
                .await?
                .is_none_or(|record| other_store::notice_id(&record) != Some(notice.secret_id))
            {
                problems.push(notice);
            }
        }
        Ok(SecretListResponse {
            secrets: records
                .into_iter()
                .map(|record| self.shown(record))
                .collect(),
            problems,
            managed_backend: managed_secret_encryption_diagnostics(),
        })
    }

    pub async fn get_secret(&self, id: Uuid) -> Result<SecretResponse, GatewayError> {
        let record = self
            .storage
            .get_secret(id)
            .await
            .map_err(GatewayError::Storage)?
            .ok_or_else(|| {
                GatewayError::Storage(StorageError::NotFound {
                    entity: "secret".into(),
                    id: id.to_string(),
                })
            })?;
        Ok(self.shown(record))
    }

    pub async fn rotate_secret(
        &self,
        id: Uuid,
        request: RotateSecretRequest,
    ) -> Result<SecretResponse, GatewayError> {
        let _turn = self.retention.take_turn(id).await;
        let existing = self.required_secret(id).await?;
        let elsewhere = other_store::keeps(&self.store, &existing);
        if self.caller.caller().made_by_an_agent()
            && ((existing.backend_kind != MANAGED_BACKEND && !elsewhere)
                || request.external_reference.is_some())
        {
            return Err(GatewayError::ValidationError(
                "An agent replaces a value only for a secret stored by Swage, including one \
                 saved in the person's password store, by giving its new `value`. Where a secret \
                 is read from is the person's to change."
                    .into(),
            ));
        }
        let mut metadata = request
            .metadata
            .unwrap_or_else(|| existing.metadata.clone());
        if other_store::saved(&existing) && !elsewhere {
            return Err(GatewayError::ValidationError(
                "The password store commands have changed. Restore all three to replace this login."
                    .into(),
            ));
        }
        let proposed = if elsewhere {
            if request.external_reference.is_some() {
                return Err(GatewayError::ValidationError(
                    "A replacement stays in the same password store.".into(),
                ));
            }
            let value = request.value.as_deref().ok_or_else(|| {
                GatewayError::ValidationError("Replacing a login requires a value.".into())
            })?;
            validate_resolved_material(&existing.material_kind, value)?;
            let entry = Uuid::new_v4();
            let notice =
                other_store::note_keeping(&self.store, &mut metadata, entry, &existing.name);
            Some((entry, notice, value))
        } else {
            if existing.backend_kind == COMMAND_BACKEND {
                // A command given anew is given for the login as it is called now.
                let name = match request.external_reference {
                    Some(_) => &existing.name,
                    None => other_store::entry_name(&existing),
                };
                other_store::note_registered(&mut metadata, name);
            }
            None
        };
        let rotation = SecretRotation {
            value: request.value.clone().filter(|_| !elsewhere),
            value_replaced_elsewhere: elsewhere,
            external_reference: request
                .external_reference
                .or_else(|| existing.external_reference.clone()),
            metadata,
        };
        validate_rotation(&existing, &rotation)?;
        let left = match proposed {
            Some(_) => Some(self.before_replacing(&existing).await?),
            None => None,
        };
        let publish = async {
            self.storage
                .rotate_secret(id, rotation, self.caller.caller().secret_change_maker())
                .await
                .map_err(refused_or_failed)
        };
        let rotated = self
            .store_value(id, request.value.clone(), async {
                match proposed {
                    Some((entry, notice, value)) => {
                        Box::pin(self.publish_entry(
                            id,
                            &existing.name,
                            entry,
                            notice,
                            value,
                            true,
                            publish,
                        ))
                        .await
                    }
                    None => publish.await,
                }
            })
            .await?;
        self.storage
            .create_audit_event(self.management_event(
                SecretAuditSubject::from(&rotated),
                "rotated",
                "secret rotated",
            ))
            .await
            .map_err(GatewayError::Storage)?;
        self.refresh_registered_values().await;
        if let Some(left) = left {
            self.discard_replaced(&existing, left).await;
        }
        Ok(self.answer_with(rotated, request.value))
    }

    pub async fn revoke_secret(&self, id: Uuid) -> Result<SecretResponse, GatewayError> {
        let record = self
            .storage
            .revoke_secret(id)
            .await
            .map_err(GatewayError::Storage)?;
        self.audit_secret_event(&record, "revoked", "secret revoked")
            .await?;
        self.refresh_registered_values().await;
        Ok(self.shown(record))
    }

    pub async fn restore_secret(&self, id: Uuid) -> Result<SecretResponse, GatewayError> {
        let record = self
            .storage
            .restore_secret(id)
            .await
            .map_err(GatewayError::Storage)?;
        if record.backend_kind == COMMAND_BACKEND {
            self.read_from_its_store(&record).await;
        }
        self.audit_secret_event(&record, "restored", "secret restored")
            .await?;
        self.refresh_registered_values().await;
        Ok(self.shown(record))
    }

    /// Read a secret as something using it would and say whether that works,
    /// for `caller`, whose access the reading is recorded as.
    pub async fn validate_secret(
        &self,
        id: Uuid,
        caller: &RouteCaller,
    ) -> Result<SecretValidationResponse, GatewayError> {
        let record = self.required_secret(id).await?;
        let mut used = json!({});
        if let Some(agent) = caller.acting() {
            agent.name_in(&mut used);
        }
        let resolution = match self
            .active_secret(&record.reference, caller.session_id())
            .await
        {
            Ok(record) => self.read(record, caller.session_id(), used).await,
            Err(error) => Err(error),
        };
        match resolution {
            Ok(resolved) => {
                validate_resolved_material(&record.material_kind, &resolved.value)?;
                Ok(SecretValidationResponse {
                    id,
                    valid: true,
                    detail: "secret resolved and validated".into(),
                })
            }
            Err(error) => Ok(SecretValidationResponse {
                id,
                valid: false,
                detail: error.to_string(),
            }),
        }
    }

    /// The value of a secret Swage uses itself.
    pub async fn resolve(&self, reference: &str) -> Result<ResolvedSecret, GatewayError> {
        let record = self.active_secret(reference, None).await?;
        self.access(record, None, json!({})).await
    }

    /// Resolve a reference on a session's behalf, for a plugin the person
    /// granted the secret to, so the access event names the session that used
    /// the secret. A reference a tool call carries is resolved for the site
    /// it goes to ([`Self::resolve_for_site`]).
    pub async fn resolve_for_session(
        &self,
        reference: &str,
        session_id: Option<Uuid>,
    ) -> Result<ResolvedSecret, GatewayError> {
        let record = self.active_secret(reference, session_id).await?;
        let resolved = self.access(record, session_id, json!({})).await?;
        self.storage
            .registered_secret_values()
            .keep_given(&resolved.value);
        Ok(resolved)
    }

    /// The secret a tool call names by reference, where it may be handed to
    /// `site` (an origin): it is active, and its scope covers the site. A
    /// refusal is recorded against the secret and says why.
    pub async fn secret_for_site(
        &self,
        reference: &str,
        session_id: Option<Uuid>,
        site: &str,
    ) -> Result<SecretRecord, GatewayError> {
        let record = self.active_secret(reference, session_id).await?;
        if let Err(reason) = covers_site(&record, site) {
            self.audit_secret_event_for_session(
                &record,
                session_id,
                "access_failed",
                "secret access failed",
                json!({"reason": "outside_scope", "site": site}),
            )
            .await?;
            return Err(GatewayError::ValidationError(reason));
        }
        Ok(record)
    }

    /// Resolve the secret a tool call names by reference to hand its value
    /// to `site`, under the checks of [`Self::secret_for_site`]. The caller
    /// records the access ([`Self::record_given`]) once the last check has let
    /// the value go.
    pub async fn resolve_for_site(
        &self,
        reference: &str,
        session_id: Option<Uuid>,
        site: &str,
    ) -> Result<ResolvedSecret, GatewayError> {
        let record = self.secret_for_site(reference, session_id, site).await?;
        self.value_of(record)
            .await?
            .given_out(&self.storage.registered_secret_values())
    }

    /// The value of a login as whatever signs in with it takes it, for a
    /// program of a run. Whether the run may have it is settled before this
    /// is called and again after it (`crate::login`), and the access is
    /// recorded then ([`Self::record_given`]).
    pub(crate) async fn login_value(
        &self,
        id: Uuid,
        session_id: Option<Uuid>,
    ) -> Result<ResolvedSecret, GatewayError> {
        let reference = self.required_secret(id).await?.reference;
        let record = self.active_secret(&reference, session_id).await?;
        self.value_of(record)
            .await?
            .given_out(&self.storage.registered_secret_values())
    }

    /// Record that `what` of a secret is given to whatever `used` describes,
    /// and keep it as the secret's last use.
    pub(crate) async fn record_given(
        &self,
        secret: &SecretRecord,
        session_id: Option<Uuid>,
        what: Given,
        used: Value,
    ) -> Result<(), GatewayError> {
        let summary = match what {
            Given::Value => "secret accessed",
            Given::Username => "user name read",
        };
        self.audit_secret_event_for_session(secret, session_id, "accessed", summary, used)
            .await?;
        self.storage
            .record_secret_use(secret.id, Utc::now())
            .await
            .map_err(GatewayError::Storage)?;
        Ok(())
    }

    /// Every login that can be used now, as `crate::login` settles which of
    /// them a run may use.
    pub(crate) async fn usable_logins(&self) -> Result<Vec<SecretRecord>, GatewayError> {
        let ended: Vec<Uuid> = self
            .storage
            .ended_secrets(Utc::now())
            .await
            .map_err(GatewayError::Storage)?
            .into_iter()
            .map(|record| record.id)
            .collect();
        Ok(self
            .storage
            .list_secrets()
            .await
            .map_err(GatewayError::Storage)?
            .into_iter()
            .filter(|record| {
                record.status == "active" && is_login(record) && !ended.contains(&record.id)
            })
            .collect())
    }

    async fn active_secret(
        &self,
        reference: &str,
        session_id: Option<Uuid>,
    ) -> Result<SecretRecord, GatewayError> {
        let id = parse_secret_reference(reference)?;
        let record = self.required_secret(id).await?;
        if record.status != "active" {
            self.audit_secret_event_for_session(
                &record,
                session_id,
                "access_failed",
                "secret access failed",
                json!({"reason": "revoked_or_inactive"}),
            )
            .await?;
            return Err(GatewayError::ValidationError(format!(
                "secret '{}' is not active",
                record.name
            )));
        }
        if self.has_ended(&record).await? {
            self.audit_secret_event_for_session(
                &record,
                session_id,
                "access_failed",
                "secret access failed",
                json!({"reason": "reached_its_end"}),
            )
            .await?;
            return Err(GatewayError::ValidationError(format!(
                "\"{}\" was kept only until now and is being removed. The person can store it again.",
                record.name
            )));
        }
        Ok(record)
    }

    /// Read an active secret's value for something that uses it: the access is
    /// recorded, and kept as the secret's last use.
    async fn access(
        &self,
        record: SecretRecord,
        session_id: Option<Uuid>,
        used: Value,
    ) -> Result<ResolvedSecret, GatewayError> {
        let resolved = self.read(record, session_id, used).await?;
        self.storage
            .record_secret_use(resolved.record.id, Utc::now())
            .await
            .map_err(GatewayError::Storage)?;
        Ok(resolved)
    }

    /// Read an active secret's value and record the access, with `used` in
    /// the event's detail.
    async fn read(
        &self,
        record: SecretRecord,
        session_id: Option<Uuid>,
        mut used: Value,
    ) -> Result<ResolvedSecret, GatewayError> {
        let resolved = Box::pin(self.value_of(record)).await?;
        used["observed_at"] = json!(resolved.observed_at);
        self.audit_secret_event_for_session(
            &resolved.record,
            session_id,
            "accessed",
            "secret accessed",
            used,
        )
        .await?;
        Ok(resolved)
    }

    /// Read an active secret's value, with no record that anything was given
    /// it.
    async fn value_of(&self, record: SecretRecord) -> Result<ResolvedSecret, GatewayError> {
        let reading = self
            .storage
            .registered_secret_values()
            .begin_read_of(record.id);
        let BackendValue { value, observed_at } = self.read_backend_value(&record).await?;
        validate_resolved_material(&record.material_kind, &value)?;
        // It is masked before anything is given it. What the last reading of
        // every value found can be out of date: a file may have been
        // rewritten since.
        reading.found(&value);
        Ok(ResolvedSecret {
            record,
            value,
            observed_at,
        })
    }

    /// The active secrets among `records` that Swage cannot read, or whose
    /// value is too short to be masked. The two tokens Codex keeps are left
    /// out: there are none to read until somebody signs in to it.
    async fn problems(&self, records: &[SecretRecord]) -> Vec<SecretProblem> {
        let mut problems = Vec::new();
        for record in records
            .iter()
            .filter(|record| record.status == "active" && record.owner_kind != HARNESS_OWNER)
        {
            // Reading one from the person's password store runs their command,
            // which waits until something uses the login. What came of the last
            // time stands until then.
            let read = if record.backend_kind == COMMAND_BACKEND {
                let known = self.storage.registered_secret_values();
                match known.last_read(record.id) {
                    _ if known.is_unread(record.id) => Err(GatewayError::RuntimeError(
                        "its command did not print it".into(),
                    )),
                    Some(value) => Ok(BackendValue {
                        value,
                        observed_at: None,
                    }),
                    None => continue,
                }
            } else {
                self.read_backend_value(record).await
            };
            let (kind, detail) = match read {
                Ok(BackendValue { value, .. }) if is_long_enough_to_mask(&value) => continue,
                Ok(BackendValue { value, .. }) if !value.is_empty() => (
                    SecretProblemKind::TooShortToHide,
                    format!(
                        "Its value has fewer than {SHORTEST_MASKED_SECRET} characters, so Swage \
                         does not hide it in what it records and shows."
                    ),
                ),
                _ => (SecretProblemKind::Unreadable, unreadable_detail(record)),
            };
            problems.push(SecretProblem {
                secret_id: record.id,
                name: record.name.clone(),
                kind,
                detail,
            });
        }
        problems
    }

    /// Read what is masked as the gateway starts, before it records
    /// anything, and log each secret that will not be masked.
    pub(crate) async fn read_registered_values_at_start(&self) -> Result<(), GatewayError> {
        self.known_values().await?;
        for problem in self.list_secrets().await?.problems {
            tracing::warn!(secret = %problem.name, "a stored secret needs attention: {}", problem.detail);
        }
        Ok(())
    }

    /// Read each login kept in the person's own password store, so that it is
    /// masked from here on though nothing has used it since the gateway
    /// started. The first that cannot be read ends this: their store may be
    /// locked, and would ask them again for each of the rest. Those are masked
    /// from when they are next read.
    pub(crate) async fn read_other_stores(&self) {
        let records = match self.storage.list_secrets().await {
            Ok(records) => records,
            Err(error) => {
                tracing::warn!(%error, "the logins in the person's password store could not be listed, so none is masked until it is used");
                return;
            }
        };
        for record in records
            .iter()
            .filter(|record| record.status == "active" && record.backend_kind == COMMAND_BACKEND)
        {
            if self.stopping.is_cancelled() || !self.read_from_its_store(record).await {
                break;
            }
        }
    }

    /// Whether the value of every login in use has been read since the
    /// gateway started, so that each is masked. Codex may have no tokens to
    /// read, so those it keeps are left out.
    pub(crate) async fn has_read_every_login(&self) -> bool {
        let read = self.storage.registered_secret_values();
        match self.storage.list_secrets().await {
            Ok(records) => records
                .iter()
                .filter(|record| record.status == "active" && record.owner_kind != HARNESS_OWNER)
                .all(|record| read.last_read(record.id).is_some()),
            Err(error) => {
                tracing::warn!(%error, "could not tell whether every login has been read");
                false
            }
        }
    }

    /// Read `record` from the person's password store to have it masked, and
    /// say whether it could be.
    async fn read_from_its_store(&self, record: &SecretRecord) -> bool {
        let reading = self
            .storage
            .registered_secret_values()
            .begin_read_of(record.id);
        match self.read_backend_value(record).await {
            Ok(read) => {
                reading.found(&read.value);
                true
            }
            Err(error) => {
                tracing::warn!(secret = %record.id, %error, "could not read a login in the person's password store, retaining any previous masking");
                false
            }
        }
    }

    /// Read every active secret's current value from its backend and make
    /// it the set the store masks out of what it records. Called whenever
    /// the set may have changed; a failed read leaves the set as it was and
    /// is logged, since the change it follows has already been made.
    pub async fn refresh_registered_values(&self) {
        if let Err(error) = self.known_values().await {
            tracing::warn!(%error, "registered secret values could not be read; record masking keeps the previous set");
        }
    }

    /// Every active secret's current value, for redacting captured provider
    /// traffic. Read from the backends at call time — the same reads
    /// `resolve` makes — so a value that changed since the last turn is
    /// redacted under its new form. A secret that cannot be read now (its
    /// encryption key changed, an env variable unset, a file not yet written)
    /// says nothing about the others: it keeps the last value read for it, or
    /// contributes nothing. The values read become the set the store masks
    /// out of every record it writes.
    pub async fn known_values(&self) -> Result<Vec<String>, GatewayError> {
        self.hold_codex_tokens().await;
        let reading = self.storage.registered_secret_values().begin_read();
        let records = self
            .storage
            .list_secrets()
            .await
            .map_err(GatewayError::Storage)?;
        let mut values = Vec::new();
        for record in records
            .into_iter()
            .filter(|record| record.status == "active")
        {
            // Reading one runs the person's command, which a list of values
            // to mask is no reason to do: the value last read for it stays.
            if record.backend_kind == COMMAND_BACKEND {
                values.push((record.id, None));
                continue;
            }
            // A file read as it is being rewritten can be empty, which is no
            // more a value than a file that is not there.
            let value = self
                .read_backend_value(&record)
                .await
                .ok()
                .map(|read| read.value)
                .filter(|value| !value.is_empty());
            values.push((record.id, value));
        }
        Ok(reading.finish(values).as_ref().clone())
    }

    fn codex_auth_stores(&self) -> std::sync::MutexGuard<'_, Vec<PathBuf>> {
        self.codex_auth_stores
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Follow the folders known when the check starts. A running server
    /// can finish a renewal in its original folder after a settings change.
    pub(crate) fn renewing_codex_tokens(&self) -> Vec<RenewingSecretFile> {
        let secrets = self.storage.registered_secret_values();
        self.codex_auth_stores()
            .iter()
            .map(|path| secrets.renewing_json_fields(path.clone(), swage_codex::auth::TOKEN_FIELDS))
            .collect()
    }

    /// Mask the tokens Codex keeps now in each folder it has been given.
    pub(crate) async fn hold_codex_tokens(&self) {
        let auth_stores = self.codex_auth_stores().clone();
        let secrets = self.storage.registered_secret_values();
        for auth_store in auth_stores {
            swage_codex::auth::conceal_tokens(&auth_store, &secrets).await;
        }
    }

    /// Bring a harness-owned credential store under governance: the Codex
    /// CLI keeps its ChatGPT OAuth tokens in `auth.json` under its own
    /// state directory and refreshes them itself. Two `file` records — the
    /// access token and the refresh token — point into that document, so
    /// resolution, audit, and redaction all see the tokens the harness is
    /// currently using. Idempotent: an existing active record for either
    /// token is re-pointed at the current path rather than duplicated.
    /// Registration precedes sign-in, so the file need not exist yet. The
    /// tokens of the paths before it stay masked ([`Self::hold_codex_tokens`]).
    pub async fn register_codex_auth_store(
        &self,
        state_dir: &Path,
    ) -> Result<Vec<SecretResponse>, GatewayError> {
        let auth_store = state_dir.join("auth.json");
        {
            let mut stores = self.codex_auth_stores();
            if !stores.contains(&auth_store) {
                stores.push(auth_store.clone());
            }
        }
        let mut registered = Vec::with_capacity(CODEX_AUTH_TOKENS.len());
        for (name, material_kind, pointer) in CODEX_AUTH_TOKENS {
            registered.push(
                self.ensure_file_secret(FileSecretSpec {
                    name,
                    material_kind,
                    owner_kind: HARNESS_OWNER,
                    scope_kind: "provider",
                    scope_id: Some("codex"),
                    path: &auth_store,
                    json_pointer: Some(pointer),
                })
                .await?,
            );
        }
        Ok(registered)
    }

    /// Create a `file` secret, or re-point the active one of the same name
    /// and scope when the path or field has moved.
    async fn ensure_file_secret(
        &self,
        spec: FileSecretSpec<'_>,
    ) -> Result<SecretResponse, GatewayError> {
        let metadata = match spec.json_pointer {
            Some(pointer) => json!({ FILE_JSON_POINTER_KEY: pointer }),
            None => json!({}),
        };
        let path = spec.path.to_string_lossy().into_owned();
        let existing = self
            .storage
            .list_secrets()
            .await
            .map_err(GatewayError::Storage)?
            .into_iter()
            .find(|record| {
                record.status == "active"
                    && record.name == spec.name
                    && record.scope_kind == spec.scope_kind
                    && record.scope_id.as_deref() == spec.scope_id
                    && record.backend_kind == FILE_BACKEND
            });
        match existing {
            Some(record)
                if record.external_reference.as_deref() == Some(path.as_str())
                    && record.metadata == metadata =>
            {
                Ok(self.shown(record))
            }
            Some(record) => {
                self.rotate_secret(
                    record.id,
                    RotateSecretRequest {
                        value: None,
                        external_reference: Some(path),
                        metadata: Some(metadata),
                    },
                )
                .await
            }
            None => {
                self.create_secret(CreateSecretRequest {
                    name: spec.name.to_string(),
                    material_kind: spec.material_kind.to_string(),
                    owner_kind: spec.owner_kind.to_string(),
                    backend_kind: FILE_BACKEND.to_string(),
                    scope_kind: spec.scope_kind.to_string(),
                    scope_id: spec.scope_id.map(str::to_string),
                    metadata: Some(metadata),
                    value: None,
                    external_reference: Some(path),
                    details: Default::default(),
                })
                .await
            }
        }
    }

    /// Read a record's current material from its backend. The one place a
    /// backend is dereferenced: resolution and redaction both come here.
    async fn read_backend_value(
        &self,
        record: &SecretRecord,
    ) -> Result<BackendValue, GatewayError> {
        match record.backend_kind.as_str() {
            MANAGED_BACKEND => {
                let value = self
                    .storage
                    .get_managed_secret_value(record.id)
                    .await
                    .map_err(GatewayError::Storage)?
                    .ok_or_else(|| {
                        GatewayError::ValidationError(format!(
                            "managed secret '{}' has no stored value",
                            record.name
                        ))
                    })?;
                Ok(BackendValue {
                    value,
                    observed_at: None,
                })
            }
            ENV_BACKEND => {
                let variable = record.external_reference.as_deref().ok_or_else(|| {
                    GatewayError::ValidationError(format!(
                        "external secret '{}' is missing its reference",
                        record.name
                    ))
                })?;
                let value = env::var(variable).map_err(|_| {
                    GatewayError::ValidationError(format!(
                        "environment reference '{}' is not set for secret '{}'",
                        variable, record.name
                    ))
                })?;
                Ok(BackendValue {
                    value,
                    observed_at: None,
                })
            }
            FILE_BACKEND => read_file_backend(record).await,
            COMMAND_BACKEND => {
                let reading = self
                    .storage
                    .registered_secret_values()
                    .begin_read_of(record.id);
                let read = tokio::select! {
                    biased;
                    () = self.stopping.cancelled() => {
                        return Err(GatewayError::RuntimeError("Swage is stopping.".into()));
                    }
                    read = other_store::read(record) => read,
                };
                if read.is_err() {
                    reading.failed();
                }
                Ok(BackendValue {
                    value: read?,
                    observed_at: None,
                })
            }
            other => Err(GatewayError::ValidationError(format!(
                "unsupported secret backend '{other}'"
            ))),
        }
    }

    async fn has_ended(&self, record: &SecretRecord) -> Result<bool, GatewayError> {
        Ok(record.ended_at.is_some()
            || (record.details.kept_until.is_some()
                && self
                    .storage
                    .ended_secrets(Utc::now())
                    .await?
                    .iter()
                    .any(|ended| ended.id == record.id)))
    }

    /// When the secret last changed. An expired key cannot be reused even
    /// if its record is still present and its timestamp has not changed.
    pub(crate) async fn last_changed(&self, id: Uuid) -> Result<DateTime<Utc>, GatewayError> {
        let record = self.required_secret(id).await?;
        if self.has_ended(&record).await? {
            return Err(GatewayError::ValidationError(format!(
                "\"{}\" has expired.",
                record.name
            )));
        }
        Ok(record.updated_at)
    }

    async fn required_secret(&self, id: Uuid) -> Result<SecretRecord, GatewayError> {
        self.storage
            .get_secret(id)
            .await
            .map_err(GatewayError::Storage)?
            .ok_or_else(|| {
                GatewayError::Storage(StorageError::NotFound {
                    entity: "secret".into(),
                    id: id.to_string(),
                })
            })
    }

    /// Record this manager's change to `record`, as [`Self::management_event`]
    /// names it.
    async fn audit_secret_event(
        &self,
        record: &SecretRecord,
        event_kind: &str,
        summary: &str,
    ) -> Result<(), GatewayError> {
        self.storage
            .create_audit_event(self.management_event(
                SecretAuditSubject::from(record),
                event_kind,
                summary,
            ))
            .await
            .map_err(GatewayError::Storage)?;
        Ok(())
    }

    /// A secret event with the session it happened in, where one did: the
    /// operator's management of secrets has none; a tool's use of one does.
    async fn audit_secret_event_for_session(
        &self,
        record: &SecretRecord,
        session_id: Option<Uuid>,
        event_kind: &str,
        summary: &str,
        metadata: Value,
    ) -> Result<(), GatewayError> {
        self.storage
            .create_audit_event(NewAuditEvent {
                session_id,
                ..secret_event(
                    SecretAuditSubject::from(record),
                    event_kind,
                    summary,
                    metadata,
                )
            })
            .await
            .map_err(GatewayError::Storage)?;
        Ok(())
    }
}

impl ResolvedSecret {
    /// The value as a program or a page is about to be given it: for one-time
    /// codes, the code that holds now in place of the key it is made
    /// from. It is in `masked` before anything is given it. A code stays there
    /// for as long as it could be of use, and any other value until the gateway
    /// stops, since what was given it may print it after its secret is revoked,
    /// removed or replaced.
    fn given_out(mut self, masked: &RegisteredSecretValues) -> Result<Self, GatewayError> {
        if gives_one_time_codes(&self.record) {
            let codes = one_time_codes(&self.value)?;
            let now = Utc::now();
            self.value = codes.at(now);
            let held = masked.hold(&self.value);
            let masked_for = codes.left_at(now) + CODE_MASKED_AFTER;
            tokio::spawn(async move {
                tokio::time::sleep(masked_for).await;
                drop(held);
            });
        } else {
            masked.keep_given(&self.value);
        }
        Ok(self)
    }
}

fn one_time_codes(setup: &str) -> Result<OneTimeCodes, GatewayError> {
    OneTimeCodes::parse(setup).map_err(|why| {
        GatewayError::ValidationError(format!(
            "One-time codes cannot be made from that setup key: {why}. Copy the key again from the \
             site's page for setting up an authenticator app."
        ))
    })
}

/// What the store would not do in the words it gives for it, and any other
/// failure of the store as one.
fn refused_or_failed(error: StorageError) -> GatewayError {
    match error {
        StorageError::ConstraintViolation(why) => GatewayError::ValidationError(why),
        error => GatewayError::Storage(error),
    }
}

/// Whether two names are one login's: a name is compared without regard to
/// case, as a person says it.
pub(crate) fn same_login_name(one: &str, other: &str) -> bool {
    name_as_compared(one) == name_as_compared(other)
}

fn name_as_compared(name: &str) -> String {
    name.trim().to_lowercase()
}

/// What is kept with a login, with empty text left out and each agent named
/// once.
fn tidy_details(details: LoginDetails) -> Result<LoginDetails, GatewayError> {
    let given = |text: Option<String>| {
        text.map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    };
    let agents = match details.agents {
        None => None,
        Some(agents) => {
            let mut named: Vec<String> = Vec::with_capacity(agents.len());
            for agent in agents {
                let agent = agent.trim();
                if agent.is_empty() {
                    return Err(GatewayError::ValidationError(
                        "an agent that may use a login is named by its id, which must not be empty"
                            .into(),
                    ));
                }
                if !named.iter().any(|named| named == agent) {
                    named.push(agent.to_owned());
                }
            }
            Some(named)
        }
    };
    Ok(LoginDetails {
        purpose: given(details.purpose),
        username: given(details.username),
        agents,
        waits_for_yes: details.waits_for_yes,
        kept_until: details.kept_until,
    })
}

/// The two tokens the Codex CLI keeps in its auth store, as governed
/// records: (name, material_kind, JSON pointer into `auth.json`).
const CODEX_AUTH_TOKENS: [(&str, &str, &str); 2] = [
    (
        "codex.access_token",
        "oauth_access_token",
        swage_codex::auth::ACCESS_TOKEN,
    ),
    (
        "codex.refresh_token",
        "oauth_refresh_token",
        swage_codex::auth::REFRESH_TOKEN,
    ),
];

struct FileSecretSpec<'a> {
    name: &'a str,
    material_kind: &'a str,
    owner_kind: &'a str,
    scope_kind: &'a str,
    scope_id: Option<&'a str>,
    path: &'a Path,
    json_pointer: Option<&'a str>,
}

/// Why the value of `record` could not be read and what to do, for a person.
fn unreadable_detail(record: &SecretRecord) -> String {
    let from = record.external_reference.as_deref().unwrap_or_default();
    match record.backend_kind.as_str() {
        ENV_BACKEND => format!(
            "Swage cannot read it, so what uses it may not work: the environment variable \
             {from} is not set where Swage runs. Set it and restart Swage."
        ),
        FILE_BACKEND => format!(
            "Swage cannot read it, so what uses it may not work: the file {from} is missing, \
             cannot be opened, or does not hold the value where this secret looks for it."
        ),
        COMMAND_BACKEND => format!(
            "Swage could not read it when it last tried, so what uses it may not work: the \
             command that reads it from your password store did not print it. Run the command \
             yourself on the machine Swage runs on to see what it says: {}",
            other_store::read_by_hand(record)
        ),
        _ => "Swage cannot read it, so what uses it may not work: it was stored under another \
              encryption key, or what was stored is damaged. Give it its value again, or put the \
              earlier key back and restart Swage."
            .into(),
    }
}

/// Read a `file` secret: the file at `external_reference`, re-read on every
/// call so a backend that refreshes its own material is never stale here,
/// narrowed to `metadata.json_pointer` when one is set. The file's
/// modification time rides along as the observation stamp.
async fn read_file_backend(record: &SecretRecord) -> Result<BackendValue, GatewayError> {
    let path = file_backend_path(record)?;
    let pointer = file_backend_pointer(&record.metadata)?;
    let contents = tokio::fs::read_to_string(&path).await.map_err(|error| {
        GatewayError::ValidationError(format!(
            "file reference '{}' for secret '{}' could not be read: {error}",
            path.display(),
            record.name
        ))
    })?;
    let observed_at = tokio::fs::metadata(&path)
        .await
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .map(DateTime::<Utc>::from);
    let value = match pointer {
        None => contents.trim().to_string(),
        Some(pointer) => {
            let document: Value = serde_json::from_str(&contents).map_err(|error| {
                GatewayError::ValidationError(format!(
                    "file reference '{}' for secret '{}' is not a JSON document: {error}",
                    path.display(),
                    record.name
                ))
            })?;
            match document.pointer(&pointer) {
                Some(Value::String(value)) => value.clone(),
                Some(other) => other.to_string(),
                None => {
                    return Err(GatewayError::ValidationError(format!(
                        "file reference '{}' for secret '{}' has no field at '{pointer}'",
                        path.display(),
                        record.name
                    )));
                }
            }
        }
    };
    Ok(BackendValue { value, observed_at })
}

fn file_backend_path(record: &SecretRecord) -> Result<PathBuf, GatewayError> {
    record
        .external_reference
        .as_deref()
        .filter(|path| !path.trim().is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            GatewayError::ValidationError(format!(
                "file secret '{}' is missing its path",
                record.name
            ))
        })
}

fn file_backend_pointer(metadata: &Value) -> Result<Option<String>, GatewayError> {
    match metadata.get(FILE_JSON_POINTER_KEY) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(pointer)) if pointer.starts_with('/') => Ok(Some(pointer.clone())),
        Some(other) => Err(GatewayError::ValidationError(format!(
            "file secret {FILE_JSON_POINTER_KEY} must be a JSON pointer starting with '/', got {other}"
        ))),
    }
}

/// Whether a tool may hand `record`'s value to the website at `site`, or why
/// not, in words for the agent that asked and the person who reads them.
fn covers_site(record: &SecretRecord, site: &str) -> Result<(), String> {
    let name = &record.name;
    if let Some(what) = presented_by_swage(&record.material_kind) {
        return Err(format!(
            "the secret '{name}' is {what}, which Swage uses itself and gives to no website, so it was not entered on {site}"
        ));
    }
    match (record.scope_kind.as_str(), record.scope_id.as_deref()) {
        (GLOBAL_SCOPE, _) => Ok(()),
        (SITE_SCOPE, Some(kept_for)) if kept_for == site => Ok(()),
        (SITE_SCOPE, Some(kept_for)) => Err(format!(
            "the secret '{name}' is kept for {kept_for}, so it was not entered on {site}"
        )),
        (kind, id) => {
            let scope = id.map_or_else(|| kind.to_owned(), |id| format!("{kind} '{id}'"));
            Err(format!(
                "the secret '{name}' is kept for the {scope}, not for websites, so it was not entered on {site}"
            ))
        }
    }
}

/// The origin a site-scoped secret is kept for, from the `scope_id` it is
/// created with: an address naming a site and nothing within it.
pub(crate) fn site_scope_origin(scope_id: Option<&str>) -> Result<String, GatewayError> {
    scope_id
        .and_then(|site| url::Url::parse(site.trim()).ok())
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .map(|url| url.origin().ascii_serialization())
        .ok_or_else(|| {
            GatewayError::ValidationError(
                "a secret with scope_kind 'site' needs a scope_id giving the site's address alone, such as https://example.org".into(),
            )
        })
}

/// `record` as it is answered with, without its value. `in_own_store` says
/// that the person's password store keeps it.
fn secret_response(record: SecretRecord, in_own_store: bool) -> SecretResponse {
    SecretResponse {
        in_own_store,
        presented_by_swage: presented_by_swage(&record.material_kind).map(str::to_owned),
        details: record.details,
        last_used_at: record.last_used_at,
        id: record.id,
        name: record.name,
        material_kind: record.material_kind,
        owner_kind: record.owner_kind,
        backend_kind: record.backend_kind,
        scope_kind: record.scope_kind,
        scope_id: record.scope_id,
        reference: record.reference,
        external_reference: record.external_reference,
        metadata: record.metadata,
        status: record.status,
        created_at: record.created_at,
        updated_at: record.updated_at,
        revoked_at: record.revoked_at,
        revealed_value: None,
    }
}

fn validate_secret_request(request: &CreateSecretRequest) -> Result<(), GatewayError> {
    if request.name.trim().is_empty() {
        return Err(GatewayError::ValidationError(
            "secret name must not be empty".into(),
        ));
    }
    if request.material_kind.trim().is_empty()
        || request.owner_kind.trim().is_empty()
        || request.backend_kind.trim().is_empty()
        || request.scope_kind.trim().is_empty()
    {
        return Err(GatewayError::ValidationError(
            "secret kind, owner, backend, and scope must not be empty".into(),
        ));
    }
    if request.value.is_some()
        && [ENV_BACKEND, FILE_BACKEND, COMMAND_BACKEND].contains(&request.backend_kind.trim())
    {
        return Err(GatewayError::ValidationError(format!(
            "\"{}\" would be read from where its `external_reference` names, so nothing would use \
             the `value` sent with it, and nothing was stored. Leave out the `value`, or send \
             `backend_kind` \"{MANAGED_BACKEND}\" to have Swage keep it.",
            request.name.trim()
        )));
    }
    validate_backing(
        request.backend_kind.as_str(),
        request.material_kind.as_str(),
        request.value.as_deref(),
        request.external_reference.as_deref(),
        request.metadata.as_ref(),
    )
}

/// Refuse a rotation that would leave the secret as no creation could make
/// it, or that gives a value to a secret whose value is read from elsewhere,
/// where it would be stored and never used.
fn validate_rotation(
    existing: &SecretRecord,
    rotation: &SecretRotation,
) -> Result<(), GatewayError> {
    if rotation.value.is_some() && existing.backend_kind != MANAGED_BACKEND {
        return Err(GatewayError::ValidationError(format!(
            "The secret '{}' is read from where its `external_reference` names, so a `value` \
             would change nothing. Change it there, or give another `external_reference`.",
            existing.name
        )));
    }
    validate_backing(
        &existing.backend_kind,
        &existing.material_kind,
        rotation.value.as_deref(),
        rotation.external_reference.as_deref(),
        Some(&rotation.metadata),
    )
}

/// Check what a secret is backed by, as creating and rotating one both must:
/// a managed secret's value suits its kind, and any other names where it is
/// read from.
fn validate_backing(
    backend_kind: &str,
    material_kind: &str,
    value: Option<&str>,
    external_reference: Option<&str>,
    metadata: Option<&Value>,
) -> Result<(), GatewayError> {
    match backend_kind {
        MANAGED_BACKEND => {
            let value = value.ok_or_else(|| {
                GatewayError::ValidationError("managed secrets require a value".into())
            })?;
            validate_resolved_material(material_kind, value)?;
        }
        ENV_BACKEND => {
            let external_reference = external_reference.ok_or_else(|| {
                GatewayError::ValidationError(
                    "environment-backed secrets require an external_reference".into(),
                )
            })?;
            if external_reference.trim().is_empty() {
                return Err(GatewayError::ValidationError(
                    "environment secret reference must not be empty".into(),
                ));
            }
        }
        FILE_BACKEND => {
            let path = external_reference.ok_or_else(|| {
                GatewayError::ValidationError(
                    "file-backed secrets require an external_reference naming the file".into(),
                )
            })?;
            if path.trim().is_empty() {
                return Err(GatewayError::ValidationError(
                    "file secret path must not be empty".into(),
                ));
            }
            if let Some(metadata) = metadata {
                file_backend_pointer(metadata)?;
            }
        }
        COMMAND_BACKEND => {
            if external_reference.is_none_or(|command| command.trim().is_empty()) {
                return Err(GatewayError::ValidationError(
                    "A login read by a command needs the command line that prints it, in \
                     `external_reference`."
                        .into(),
                ));
            }
        }
        other => {
            return Err(GatewayError::ValidationError(format!(
                "unsupported secret backend '{other}'"
            )));
        }
    }
    Ok(())
}

pub(crate) fn parse_secret_reference(reference: &str) -> Result<Uuid, GatewayError> {
    let (scheme, tail) = reference.split_once("://").ok_or_else(|| {
        GatewayError::ValidationError(format!("invalid secret reference '{reference}'"))
    })?;
    if scheme != "secret" {
        return Err(GatewayError::ValidationError(format!(
            "invalid secret reference scheme '{scheme}'"
        )));
    }
    let (_, id) = tail.rsplit_once('/').ok_or_else(|| {
        GatewayError::ValidationError(format!("invalid secret reference '{reference}'"))
    })?;
    id.parse::<Uuid>().map_err(|error| {
        GatewayError::ValidationError(format!("invalid secret reference '{reference}': {error}"))
    })
}

pub(crate) fn validate_resolved_material(
    material_kind: &str,
    value: &str,
) -> Result<(), GatewayError> {
    if value.trim().is_empty() {
        return Err(GatewayError::ValidationError(format!(
            "{material_kind} value must not be empty"
        )));
    }
    match material_kind {
        ONE_TIME_CODES => {
            one_time_codes(value)?;
        }
        "ssh_key" if (!value.contains("BEGIN") || !value.contains("PRIVATE KEY")) => {
            return Err(GatewayError::ValidationError(
                "ssh_key must contain a private-key PEM block".into(),
            ));
        }
        _ => {}
    }
    Ok(())
}

fn generate_material(
    material_kind: &str,
    requested_length: Option<usize>,
) -> Result<String, GatewayError> {
    const HEX: &[u8] = b"0123456789abcdef";
    const BASE32: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

    let (prefix, alphabet, min_random) = match material_kind {
        "token" | "provider_key" | "channel_token" | "device_credential" | "plugin_secret" => {
            ("swg-", HEX, 16)
        }
        "password" => ("Pw!", HEX, 16),
        "totp_secret" => ("", BASE32, 20),
        other => {
            return Err(GatewayError::ValidationError(format!(
                "A secret of kind '{other}' cannot be generated. Send `material_kind` as one of \
                 token, provider_key, channel_token, device_credential, plugin_secret, password \
                 or totp_secret."
            )));
        }
    };
    let length = requested_length.unwrap_or(32);
    if length > MAX_GENERATED_SECRET_LENGTH {
        return Err(GatewayError::ValidationError(format!(
            "generated secret length must be at most {MAX_GENERATED_SECRET_LENGTH} characters"
        )));
    }

    let length = length.max(prefix.len() + min_random);
    let mut random = vec![0_u8; length - prefix.len()];
    rand::fill(random.as_mut_slice());
    let mut value = String::with_capacity(length);
    value.push_str(prefix);
    // Both alphabets have a power-of-two length, so the byte mapping is uniform.
    value.extend(
        random
            .into_iter()
            .map(|byte| alphabet[usize::from(byte) % alphabet.len()] as char),
    );
    Ok(value)
}

#[cfg(test)]
pub(crate) mod tests {

    use swage_storage::{AuditStore, SqliteStorage, store::SecretStore};

    use super::*;
    use crate::test_support::ProcessEnvGuard;

    pub(crate) async fn with_secret_env() -> ProcessEnvGuard {
        let mut guard = ProcessEnvGuard::lock().await;
        guard.set_managed_secret_key(9);
        guard
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn managed_and_env_backends_resolve_through_same_model() {
        let mut guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let managed = manager
            .create_secret(CreateSecretRequest {
                name: "Managed provider key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "managed".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: Some("managed-key".into()),
                external_reference: None,
                details: Default::default(),
            })
            .await
            .unwrap();

        guard.set_var("SWAGE_ENV_SECRET_TEST", "env-key");
        let env_secret = manager
            .create_secret(CreateSecretRequest {
                name: "Env provider key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "env".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some("SWAGE_ENV_SECRET_TEST".into()),
                details: Default::default(),
            })
            .await
            .unwrap();

        assert_eq!(
            manager.resolve(&managed.reference).await.unwrap().value,
            "managed-key"
        );
        assert_eq!(
            manager.resolve(&env_secret.reference).await.unwrap().value,
            "env-key"
        );

        let audits = storage.list_audit_events().await.unwrap();
        assert!(
            audits.iter().all(|event| {
                !event.metadata.to_string().contains("managed-key")
                    && !event.metadata.to_string().contains("env-key")
            }),
            "audit trail must not leak secret values: {audits:?}"
        );
    }

    fn file_secret(name: &str, path: &Path, pointer: Option<&str>) -> CreateSecretRequest {
        CreateSecretRequest {
            name: name.into(),
            material_kind: "oauth_access_token".into(),
            owner_kind: "harness".into(),
            backend_kind: FILE_BACKEND.into(),
            scope_kind: "provider".into(),
            scope_id: Some("codex".into()),
            metadata: pointer.map(|pointer| json!({ FILE_JSON_POINTER_KEY: pointer })),
            value: None,
            external_reference: Some(path.to_string_lossy().into_owned()),
            details: Default::default(),
        }
    }

    /// The refresh property: a file-backed secret is read from its file at
    /// every resolution, so material the owning harness rewrites is current
    /// at the next access rather than a copy taken at registration.
    #[tokio::test(flavor = "multi_thread")]
    async fn file_backed_secret_is_re_read_on_every_resolution() {
        let _guard = with_secret_env().await;
        let dir = tempfile::tempdir().unwrap();
        let auth_store = dir.path().join("auth.json");
        std::fs::write(
            &auth_store,
            r#"{"tokens":{"access_token":"first-token","refresh_token":"r1"}}"#,
        )
        .unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let secret = manager
            .create_secret(file_secret(
                "codex.access_token",
                &auth_store,
                Some("/tokens/access_token"),
            ))
            .await
            .unwrap();

        let first = manager.resolve(&secret.reference).await.unwrap();
        assert_eq!(first.value, "first-token");
        assert!(
            first.observed_at.is_some(),
            "a file backend reports when it changed"
        );

        std::fs::write(
            &auth_store,
            r#"{"tokens":{"access_token":"refreshed-token","refresh_token":"r2"}}"#,
        )
        .unwrap();
        let second = manager.resolve(&secret.reference).await.unwrap();
        assert_eq!(second.value, "refreshed-token");

        let audits = storage.list_audit_events().await.unwrap();
        let access_events: Vec<_> = audits
            .iter()
            .filter(|event| event.event_kind == "accessed")
            .collect();
        assert_eq!(
            access_events.len(),
            2,
            "each file-backed resolution must be recorded: {audits:?}"
        );
        assert!(
            audits.iter().all(|event| {
                let rendered =
                    serde_json::to_string(event).expect("serialise the complete audit event");
                !rendered.contains("first-token") && !rendered.contains("refreshed-token")
            }),
            "audit trail must not leak file-backed values: {audits:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_backed_secret_without_a_pointer_is_the_whole_file() {
        let _guard = with_secret_env().await;
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "bare-token\n").unwrap();
        let manager = SecretManager::new(Arc::new(SqliteStorage::in_memory().unwrap()));
        let secret = manager
            .create_secret(file_secret("bare", &token_file, None))
            .await
            .unwrap();
        assert_eq!(
            manager.resolve(&secret.reference).await.unwrap().value,
            "bare-token"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn file_backed_secret_names_a_missing_file_or_field() {
        let _guard = with_secret_env().await;
        let dir = tempfile::tempdir().unwrap();
        let auth_store = dir.path().join("auth.json");
        let manager = SecretManager::new(Arc::new(SqliteStorage::in_memory().unwrap()));
        let secret = manager
            .create_secret(file_secret(
                "missing",
                &auth_store,
                Some("/tokens/access_token"),
            ))
            .await
            .expect("registration precedes sign-in, so the file need not exist yet");

        let absent = manager.resolve(&secret.reference).await.unwrap_err();
        assert!(absent.to_string().contains("could not be read"), "{absent}");

        std::fs::write(&auth_store, r#"{"tokens":{}}"#).unwrap();
        let no_field = manager.resolve(&secret.reference).await.unwrap_err();
        assert!(
            no_field.to_string().contains("/tokens/access_token"),
            "{no_field}"
        );

        let bad_pointer = manager
            .create_secret(file_secret("bad", &auth_store, Some("tokens.access_token")))
            .await
            .unwrap_err();
        assert!(
            bad_pointer.to_string().contains("JSON pointer"),
            "{bad_pointer}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn codex_auth_store_registration_is_idempotent_and_repoints() {
        let _guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let first_dir = tempfile::tempdir().unwrap();
        let second_dir = tempfile::tempdir().unwrap();

        let first = manager
            .register_codex_auth_store(first_dir.path())
            .await
            .unwrap();
        let again = manager
            .register_codex_auth_store(first_dir.path())
            .await
            .unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(
            first.iter().map(|secret| secret.id).collect::<Vec<_>>(),
            again.iter().map(|secret| secret.id).collect::<Vec<_>>(),
            "re-registration reuses the records"
        );
        assert_eq!(storage.list_secrets().await.unwrap().len(), 2);

        let moved = manager
            .register_codex_auth_store(second_dir.path())
            .await
            .unwrap();
        assert_eq!(
            moved.iter().map(|secret| secret.id).collect::<Vec<_>>(),
            first.iter().map(|secret| secret.id).collect::<Vec<_>>(),
            "a moved state dir re-points the same records"
        );
        let access = storage
            .get_secret(moved[0].id)
            .await
            .unwrap()
            .expect("access token record");
        assert_eq!(access.name, "codex.access_token");
        assert_eq!(access.backend_kind, FILE_BACKEND);
        assert_eq!(access.material_kind, "oauth_access_token");
        assert_eq!(
            access.external_reference.as_deref(),
            Some(
                second_dir
                    .path()
                    .join("auth.json")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            access.metadata[FILE_JSON_POINTER_KEY],
            "/tokens/access_token"
        );

        std::fs::write(
            second_dir.path().join("auth.json"),
            r#"{"tokens":{"access_token":"live-access","refresh_token":"live-refresh"}}"#,
        )
        .unwrap();
        let values = manager.known_values().await.unwrap();
        assert!(values.contains(&"live-access".to_string()));
        assert!(values.contains(&"live-refresh".to_string()));
    }

    /// Codex goes on with a turn under the folder it was started with once
    /// another is named, and renews its tokens there, so they stay hidden.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_tokens_of_a_folder_codex_was_moved_from_stay_masked() {
        let _guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let (before, after) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let signs_in = |folder: &tempfile::TempDir, token: &str| {
            std::fs::write(
                folder.path().join("auth.json"),
                json!({"tokens":{"access_token":token,"refresh_token":format!("{token}-again")}})
                    .to_string(),
            )
            .unwrap();
        };
        let shown = |token: &str| {
            let mut text = format!("refused {token}");
            storage.registered_secret_values().mask(&mut text);
            text.contains(token)
        };
        signs_in(&before, "the-former-token");
        signs_in(&after, "the-later-token");
        manager
            .register_codex_auth_store(before.path())
            .await
            .unwrap();
        manager
            .register_codex_auth_store(after.path())
            .await
            .unwrap();
        assert!(!shown("the-former-token"));
        assert!(!shown("the-later-token"));

        signs_in(&before, "the-renewed-token");
        manager.refresh_registered_values().await;
        for token in ["the-renewed-token", "the-former-token", "the-later-token"] {
            assert!(!shown(token), "{token}");
        }
    }

    /// The store masks a value from the moment it is registered, and stops
    /// once it is revoked, without waiting for a turn to read the values.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_store_masks_a_value_from_its_registration_to_its_revocation() {
        let _guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let masked = |storage: &SqliteStorage| {
            let mut text = "key registered-now-value".to_string();
            storage.registered_secret_values().mask(&mut text);
            text
        };
        assert_eq!(masked(&storage), "key registered-now-value");

        let secret = manager
            .create_secret(CreateSecretRequest {
                name: "managed".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: MANAGED_BACKEND.into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: Some("registered-now-value".into()),
                external_reference: None,
                details: Default::default(),
            })
            .await
            .unwrap();
        assert_eq!(masked(&storage), "key [REDACTED_SECRET]");

        manager.revoke_secret(secret.id).await.unwrap();
        assert_eq!(masked(&storage), "key registered-now-value");
    }

    /// A value the store refuses does not stay masked, and the secrets that
    /// are stored do.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_value_is_not_left_masked() {
        let mut guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let creation = |name: &str, value: &str| CreateSecretRequest {
            name: name.into(),
            material_kind: "token".into(),
            owner_kind: PERSON_OWNER.into(),
            backend_kind: MANAGED_BACKEND.into(),
            scope_kind: GLOBAL_SCOPE.into(),
            scope_id: None,
            metadata: None,
            value: Some(value.into()),
            external_reference: None,
            details: Default::default(),
        };
        let stored = manager
            .create_secret(creation("stored", "stored-value"))
            .await
            .unwrap();
        guard.remove_managed_secret_key();
        manager
            .create_secret(creation("refused", "refused-value"))
            .await
            .expect_err("nothing can be encrypted without the key");
        let request = RotateSecretRequest {
            value: Some("refused-rotation".into()),
            external_reference: None,
            metadata: None,
        };
        manager
            .rotate_secret(stored.id, request)
            .await
            .expect_err("nothing can be encrypted without the key");
        assert_eq!(
            *storage.registered_secret_values().current(),
            ["stored-value"],
            "a secret that has stopped being readable keeps its last value"
        );
    }

    /// The listing names what the person should look at: a secret that cannot
    /// be read, by what it is read from, and one too short to be masked.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_listing_names_each_secret_that_is_unreadable_or_too_short() {
        let _guard = with_secret_env().await;
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage);
        let absent = dir.path().join("absent");
        manager
            .create_secret(file_secret("codex's own", &absent, None))
            .await
            .unwrap();
        manager
            .create_secret(CreateSecretRequest {
                owner_kind: PERSON_OWNER.into(),
                ..file_secret("missing file", &absent, None)
            })
            .await
            .unwrap();
        for (name, value) in [("short", "ab1"), ("sound", "1234")] {
            manager
                .create_secret(CreateSecretRequest {
                    name: name.into(),
                    material_kind: "password".into(),
                    owner_kind: PERSON_OWNER.into(),
                    backend_kind: MANAGED_BACKEND.into(),
                    scope_kind: GLOBAL_SCOPE.into(),
                    scope_id: None,
                    metadata: None,
                    value: Some(value.into()),
                    external_reference: None,
                    details: Default::default(),
                })
                .await
                .unwrap();
        }
        let mut problems = manager.list_secrets().await.unwrap().problems;
        problems.sort_by(|a, b| a.name.cmp(&b.name));
        let named: Vec<_> = problems.iter().map(|p| (p.name.as_str(), p.kind)).collect();
        assert_eq!(
            named,
            [
                ("missing file", SecretProblemKind::Unreadable),
                ("short", SecretProblemKind::TooShortToHide),
            ]
        );
        assert!(problems[0].detail.contains(&*absent.to_string_lossy()));
        assert!(!problems[1].detail.contains("ab1"));
        assert_eq!(manager.known_values().await.unwrap(), ["1234"]);
    }

    /// Redaction reads every backend the same way resolution does, and an
    /// external backend that cannot be read right now contributes nothing
    /// rather than failing the capture.
    #[tokio::test(flavor = "multi_thread")]
    async fn known_values_cover_every_readable_backend() {
        let _guard = with_secret_env().await;
        let dir = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        manager
            .create_secret(CreateSecretRequest {
                name: "managed".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: MANAGED_BACKEND.into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: Some("managed-value".into()),
                external_reference: None,
                details: Default::default(),
            })
            .await
            .unwrap();
        manager
            .create_secret(file_secret("unwritten", &dir.path().join("absent"), None))
            .await
            .unwrap();
        let present = dir.path().join("present");
        std::fs::write(&present, "file-value").unwrap();
        manager
            .create_secret(file_secret("written", &present, None))
            .await
            .unwrap();

        let mut values = manager.known_values().await.unwrap();
        values.sort();
        assert_eq!(
            values,
            vec!["file-value".to_string(), "managed-value".to_string()]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_rewritten_since_the_last_reading_is_masked_as_it_is_given() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "the-first-value").unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let mail = manager
            .create_secret(CreateSecretRequest {
                material_kind: "password".into(),
                ..file_secret("mail", file.path(), None)
            })
            .await
            .unwrap();
        manager.known_values().await.unwrap();
        std::fs::write(file.path(), "a-second-value").unwrap();

        let given = manager.login_value(mail.id, None).await.unwrap();
        assert_eq!(given.value, "a-second-value");
        let mut printed = "it printed a-second-value".to_string();
        assert!(storage.registered_secret_values().mask(&mut printed));
        assert_eq!(printed, "it printed [REDACTED_SECRET]");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tools_secret_access_is_attributed_to_its_session() {
        use swage_storage::store::{SessionStore, TopicStore};
        // The managed backend needs its encryption key; each test supplies
        // it, since the suite may run one test per process.
        let _guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let manager = SecretManager::new(storage.clone());
        let managed = manager
            .create_secret(CreateSecretRequest {
                name: "Managed provider key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "managed".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: Some("managed-key".into()),
                external_reference: None,
                details: Default::default(),
            })
            .await
            .unwrap();

        manager
            .resolve_for_session(&managed.reference, Some(session.id))
            .await
            .unwrap();
        manager.resolve(&managed.reference).await.unwrap();

        let accesses: Vec<_> = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "accessed")
            .collect();
        assert_eq!(accesses.len(), 2);
        assert_eq!(
            accesses
                .iter()
                .filter(|event| event.session_id == Some(session.id))
                .count(),
            1,
            "the tool's access names its session; the operator's names none: {accesses:?}"
        );
        assert!(
            accesses
                .iter()
                .all(|event| event.session_id.is_none() || event.session_id == Some(session.id))
        );
    }

    fn scoped(
        material_kind: &str,
        scope_kind: &str,
        scope_id: Option<&str>,
    ) -> CreateSecretRequest {
        CreateSecretRequest {
            name: format!("{material_kind} for {scope_kind} {scope_id:?}"),
            material_kind: material_kind.into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: scope_kind.into(),
            scope_id: scope_id.map(str::to_owned),
            metadata: None,
            value: Some("the-value".into()),
            external_reference: None,
            details: Default::default(),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_secret_goes_only_to_a_site_its_scope_covers() {
        let _guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let site = "https://example.org";
        for (request, refusal) in [
            (scoped("password", "global", None), None),
            (
                scoped("password", "site", Some("https://Example.org:443/")),
                None,
            ),
            (
                scoped("password", "site", Some("http://example.org")),
                Some("is kept for http://example.org"),
            ),
            (
                scoped("password", "site", Some("https://accounts.example.org")),
                Some("is kept for https://accounts.example.org"),
            ),
            (
                scoped("password", "provider", Some("main")),
                Some("is kept for the provider 'main'"),
            ),
            (
                scoped("password", "gateway", None),
                Some("is kept for the gateway"),
            ),
            (
                scoped("provider_key", "global", None),
                Some("a model provider's key"),
            ),
            (
                scoped("channel_token", "global", None),
                Some("a channel's token"),
            ),
            (
                scoped("provider_key", "site", Some(site)),
                Some("a model provider's key"),
            ),
        ] {
            let name = request.name.clone();
            let secret = manager.create_secret(request).await.unwrap();
            let resolved = manager
                .resolve_for_site(&secret.reference, None, site)
                .await;
            let event = storage
                .list_audit_events()
                .await
                .unwrap()
                .into_iter()
                .find(|event| {
                    event.entity_id == secret.id.to_string()
                        && event.event_kind.starts_with("access")
                });
            match refusal {
                None => assert_eq!(resolved.unwrap().value, "the-value", "{name}"),
                Some(reason) => {
                    let event = event.expect("the refusal is on record");
                    let detail = &event.metadata["detail"];
                    assert_eq!(detail["site"], site, "{name}: {event:?}");
                    let Err(error) = resolved else {
                        panic!("{name} does not cover {site}");
                    };
                    let error = error.to_string();
                    assert!(error.contains(reason), "{name}: {error}");
                    assert!(error.contains(site), "{name}: {error}");
                    assert_eq!(event.event_kind, "access_failed", "{name}");
                    assert_eq!(detail["reason"], "outside_scope", "{name}");
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_site_scope_names_one_site() {
        let _guard = with_secret_env().await;
        let manager = SecretManager::new(Arc::new(SqliteStorage::in_memory().unwrap()));
        let kept = manager
            .create_secret(scoped("password", "site", Some(" https://Example.org/ ")))
            .await
            .unwrap();
        assert_eq!(kept.scope_id.as_deref(), Some("https://example.org"));
        for scope_id in [
            None,
            Some(""),
            Some("example.org"),
            Some("https://example.org/login"),
            Some("https://someone@example.org"),
            Some("https://example.org/?next=1"),
            Some("file:///etc"),
        ] {
            let error = manager
                .create_secret(scoped("password", "site", scope_id))
                .await
                .expect_err("not one site");
            assert!(
                error.to_string().contains("https://example.org"),
                "{scope_id:?}: {error}"
            );
        }
    }

    fn login(name: &str) -> CreateSecretRequest {
        CreateSecretRequest {
            name: name.into(),
            ..scoped("password", "global", None)
        }
    }

    /// `manager` making the changes an agent asks for in a conversation.
    async fn for_an_agent(storage: &SqliteStorage, manager: &SecretManager) -> SecretManager {
        use swage_storage::{SessionStore, TopicStore};
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let ctx = swage_tool::context::MockToolContext::new("agent", session.id.to_string());
        manager.made_for(ConfigChangeCaller::from_tool("secret", &ctx).unwrap())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_belongs_to_one_login() {
        let _guard = with_secret_env().await;
        let manager = SecretManager::new(Arc::new(SqliteStorage::in_memory().unwrap()));
        manager.create_secret(login("Mail")).await.unwrap();
        let post = manager.create_secret(login("post")).await.unwrap();
        let taken = manager.create_secret(login(" mail ")).await.unwrap_err();
        assert!(taken.to_string().contains("already a login"), "{taken}");
        let taken = manager
            .change_secret(
                post.id,
                ChangeSecretRequest {
                    name: "MAIL".into(),
                    details: LoginDetails::default(),
                },
            )
            .await
            .unwrap_err();
        assert!(taken.to_string().contains("already a login"), "{taken}");
        // A credential Swage presents itself is asked for by no name.
        manager
            .create_secret(CreateSecretRequest {
                name: "mail".into(),
                ..scoped("provider_key", "global", None)
            })
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_changes_no_limit_and_removes_nothing_the_person_gave() {
        let _guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let agent = for_an_agent(&storage, &manager).await;
        let mail = manager.create_secret(login("mail")).await.unwrap();
        let with = |details| ChangeSecretRequest {
            name: "mail".into(),
            details,
        };
        let purpose = LoginDetails {
            purpose: Some(" fetching mail ".into()),
            ..LoginDetails::default()
        };
        let changed = agent.change_secret(mail.id, with(purpose)).await.unwrap();
        assert_eq!(changed.details.purpose.as_deref(), Some("fetching mail"));
        for limit in [
            LoginDetails {
                agents: Some(vec!["post".into()]),
                ..LoginDetails::default()
            },
            LoginDetails {
                waits_for_yes: true,
                ..LoginDetails::default()
            },
            LoginDetails {
                kept_until: Some(KeptUntil::Date {
                    at: Utc::now() + chrono::Duration::days(1),
                }),
                ..LoginDetails::default()
            },
        ] {
            let refused = agent
                .change_secret(mail.id, with(limit.clone()))
                .await
                .unwrap_err();
            assert!(refused.to_string().contains("Settings"), "{refused}");
            manager.change_secret(mail.id, with(limit)).await.unwrap();
            manager
                .change_secret(mail.id, with(LoginDetails::default()))
                .await
                .unwrap();
        }
        assert!(agent.remove_secret(mail.id).await.is_err());
        manager.remove_secret(mail.id).await.unwrap();
        assert!(manager.list_secrets().await.unwrap().secrets.is_empty());

        let own = agent
            .create_secret(CreateSecretRequest {
                owner_kind: AGENT_OWNER.into(),
                ..login("scratch")
            })
            .await
            .unwrap();
        agent.remove_secret(own.id).await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_that_has_reached_its_end_is_not_used_and_then_not_kept() {
        let _guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let until = |at| {
            Some(KeptUntil::Date {
                at: Utc::now() + chrono::Duration::hours(at),
            })
        };
        let mut request = login("mail");
        request.details.kept_until = until(-1);
        let refused = manager.create_secret(request.clone()).await.unwrap_err();
        assert!(refused.to_string().contains("already passed"), "{refused}");

        request.details.kept_until = until(1);
        let mail = manager.create_secret(request).await.unwrap();
        manager.remove_ended().await.unwrap();
        manager.resolve(&mail.reference).await.unwrap();

        // Its hour passes.
        storage
            .set_secret_details(
                mail.id,
                "mail".into(),
                LoginDetails {
                    kept_until: until(-1),
                    ..LoginDetails::default()
                },
                ConfigChangeCaller::OPERATOR_HTTP.secret_change_maker(),
            )
            .await
            .unwrap();
        assert!(manager.usable_logins().await.unwrap().is_empty());
        let refused = manager.resolve(&mail.reference).await.unwrap_err();
        assert!(
            refused.to_string().contains("kept only until now"),
            "{refused}"
        );
        manager.remove_ended().await.unwrap();
        assert!(storage.get_secret(mail.id).await.unwrap().is_none());
        let removed = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.event_kind == "removed")
            .expect("its removal is on record");
        assert_eq!(removed.metadata["name"], "mail");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_setup_key_is_used_as_the_code_that_holds_now() {
        let _guard = with_secret_env().await;
        let manager = SecretManager::new(Arc::new(SqliteStorage::in_memory().unwrap()));
        let key = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"; // RFC 6238 test key. gitleaks:allow
        let codes = manager
            .create_secret(CreateSecretRequest {
                value: Some(key.into()),
                ..scoped(ONE_TIME_CODES, "global", None)
            })
            .await
            .unwrap();
        let masked = manager.storage.registered_secret_values();
        for given in [
            manager
                .resolve_for_site(&codes.reference, None, "https://example.org")
                .await
                .unwrap()
                .value,
            manager.login_value(codes.id, None).await.unwrap().value,
        ] {
            assert!(
                given.len() == 6 && given.bytes().all(|digit| digit.is_ascii_digit()),
                "a code and not the key"
            );
            assert!(masked.holds_any(&given), "a code given is masked too");
        }
        let no_key = manager
            .create_secret(CreateSecretRequest {
                name: "no key".into(),
                value: Some("not a key!".into()),
                ..scoped(ONE_TIME_CODES, "global", None)
            })
            .await
            .unwrap_err();
        assert!(!no_key.to_string().contains("not a key!"), "{no_key}");
    }

    /// The commands stand for a password manager's own, each login a file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_is_kept_in_the_password_store_the_person_names() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let file = format!("'{}'/\"$SWAGE_LOGIN_ID\"", root.path().display());
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone()).storing_in(&LoginsConfig {
            save_command: format!("cat > {file}"),
            read_command: format!("cat {file}; echo"),
            remove_command: format!("rm {file}"),
        });
        let mail = manager.create_secret(login("mail")).await.unwrap();
        assert_eq!(mail.backend_kind, COMMAND_BACKEND);
        let kept = root.path().join(mail.id.to_string());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "the-value");
        assert_eq!(
            storage.get_managed_secret_value(mail.id).await.unwrap(),
            None,
            "Swage keeps no copy"
        );
        assert_eq!(
            manager.resolve(&mail.reference).await.unwrap().value,
            "the-value"
        );
        assert!(
            manager
                .known_values()
                .await
                .unwrap()
                .contains(&"the-value".to_owned()),
            "it is blanked from records like any other"
        );

        let rotated = manager
            .rotate_secret(
                mail.id,
                RotateSecretRequest {
                    value: Some("another-value".into()),
                    external_reference: None,
                    metadata: None,
                },
            )
            .await
            .unwrap();
        assert!(!kept.exists());
        let entry = rotated.metadata["kept_with"]["entry_id"].as_str().unwrap();
        let kept = root.path().join(entry);
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "another-value");
        assert_eq!(
            manager.resolve(&mail.reference).await.unwrap().value,
            "another-value"
        );
        assert!(manager.list_secrets().await.unwrap().problems.is_empty());
        let removed = manager.remove_secret(mail.id).await.unwrap();
        assert_eq!(removed.value_left_in, None);
        assert!(!kept.exists());

        // What Swage presents for itself stays where it can always read it.
        let key = manager
            .create_secret(scoped("provider_key", "global", None))
            .await
            .unwrap();
        assert_eq!(key.backend_kind, MANAGED_BACKEND);

        let broken = SecretManager::new(storage.clone()).storing_in(&LoginsConfig {
            save_command: "exit 3".into(),
            read_command: "exit 3".into(),
            remove_command: "exit 3".into(),
        });
        let refused = broken.create_secret(login("post")).await.unwrap_err();
        assert!(refused.to_string().contains("password store"), "{refused}");
        assert_eq!(storage.list_secrets().await.unwrap().len(), 1);
    }

    /// The person has moved to another store, whose commands do not reach what
    /// the first one holds.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_value_left_in_the_persons_store_is_said_to_be_there() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let store = |folder: &str| {
            let file = format!("'{}/{folder}/'$SWAGE_LOGIN_ID", root.path().display());
            std::fs::create_dir(root.path().join(folder)).unwrap();
            LoginsConfig {
                save_command: format!("cat > {file}"),
                read_command: format!("cat {file}"),
                remove_command: format!("rm {file}"),
            }
        };
        let first = SecretManager::new(storage.clone()).storing_in(&store("first"));
        let mail = first.create_secret(login("mail")).await.unwrap();
        let bank = first.create_secret(login("bank")).await.unwrap();
        let second = SecretManager::new(storage.clone()).storing_in(&store("second"));

        let removed = second.remove_secret(mail.id).await.unwrap();
        let left = removed.value_left_in.expect("its value is still there");
        let command = left.split_once(": ").unwrap().1;
        let read = std::process::Command::new("sh")
            .args(["-c", command])
            .output()
            .unwrap();
        assert_eq!(read.stdout, b"the-value", "{left}");

        let notices = second.list_secrets().await.unwrap().problems;
        assert_eq!(notices.len(), 1);
        assert!(notices[0].detail.contains(&mail.id.to_string()));
        second.remove_secret(notices[0].secret_id).await.unwrap();
        assert!(root.path().join("first").join(mail.id.to_string()).exists());

        // The other comes to its end with nobody there to be told.
        storage
            .set_secret_details(
                bank.id,
                "bank".into(),
                LoginDetails {
                    kept_until: Some(KeptUntil::Date {
                        at: Utc::now() - chrono::Duration::hours(1),
                    }),
                    ..LoginDetails::default()
                },
                ConfigChangeCaller::OPERATOR_HTTP.secret_change_maker(),
            )
            .await
            .unwrap();
        second.remove_ended().await.unwrap();
        assert!(second.usable_logins().await.unwrap().is_empty());
        let problems = second.list_secrets().await.unwrap().problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].kind, SecretProblemKind::LeftInOwnStore);
        assert!(
            problems[0].detail.contains(&bank.id.to_string()),
            "{problems:?}"
        );
        // With the commands that reach it back, it goes, and its value too.
        first.remove_ended().await.unwrap();
        assert!(storage.list_secrets().await.unwrap().is_empty());
        assert!(!root.path().join("first").join(bank.id.to_string()).exists());
    }

    /// Two conversations can ask for one login, and the person can answer both
    /// while their password store is still saving the first.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_login_has_a_name_that_several_are_given_at_once() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        let kept = format!("'{}/'$SWAGE_LOGIN_ID", root.path().display());
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let post = manager.create_secret(login("post")).await.unwrap();
        let manager = manager.storing_in(&LoginsConfig {
            save_command: format!(
                "touch '{}'; until [ -e '{}' ]; do sleep 0.01; done; cat > {kept}",
                at("saving").display(),
                at("go").display()
            ),
            read_command: format!("cat {kept}"),
            remove_command: format!("rm {kept}"),
        });
        let store = |name: &str| {
            let (manager, request) = (manager.clone(), login(name));
            tokio::spawn(async move { manager.create_secret(request).await })
        };

        let first = store("mail");
        while !at("saving").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let second = store(" Mail ");
        let renaming = manager.clone();
        let renamed = tokio::spawn(async move {
            let request = ChangeSecretRequest {
                name: "MAIL".into(),
                details: LoginDetails::default(),
            };
            renaming.change_secret(post.id, request).await
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        std::fs::write(at("go"), "").unwrap();

        let mail = first.await.unwrap().unwrap();
        for refused in [second.await.unwrap(), renamed.await.unwrap()] {
            let refused = refused.expect_err("another login has the name");
            assert!(refused.to_string().contains("already a login"), "{refused}");
        }
        let named: Vec<_> = storage
            .list_secrets()
            .await
            .unwrap()
            .into_iter()
            .filter(|login| same_login_name(&login.name, "mail"))
            .map(|login| login.id)
            .collect();
        assert_eq!(named, [mail.id]);
    }

    /// Logins are removed one after another, and each may wait on the person's
    /// password store.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_kept_for_longer_while_others_are_removed_is_kept() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        let kept = format!("'{}/'$SWAGE_LOGIN_ID", root.path().display());
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone()).storing_in(&LoginsConfig {
            save_command: format!("cat > {kept}"),
            read_command: format!("cat {kept}"),
            remove_command: format!(
                "touch '{}'; until [ -e '{}' ]; do sleep 0.01; done; rm {kept}",
                at("removing").display(),
                at("go").display()
            ),
        });
        let until = |hours| LoginDetails {
            kept_until: Some(KeptUntil::Date {
                at: Utc::now() + chrono::Duration::hours(hours),
            }),
            ..LoginDetails::default()
        };
        let mut logins = Vec::new();
        for name in ["mail", "bank"] {
            let stored = manager.create_secret(login(name)).await.unwrap();
            let maker = ConfigChangeCaller::OPERATOR_HTTP.secret_change_maker();
            storage
                .set_secret_details(stored.id, name.into(), until(-1), maker)
                .await
                .unwrap();
            logins.push(stored);
        }
        let keep_longer = |login: &SecretResponse| {
            let (manager, id) = (manager.clone(), login.id);
            let request = ChangeSecretRequest {
                name: login.name.clone(),
                details: until(24),
            };
            tokio::spawn(async move { manager.change_secret(id, request).await })
        };

        let removing = manager.clone();
        let removal = tokio::spawn(async move { removing.remove_ended().await });
        while !at("removing").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        keep_longer(&logins[1]).await.unwrap().unwrap();
        let too_late = keep_longer(&logins[0]);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        std::fs::write(at("go"), "").unwrap();
        removal.await.unwrap().unwrap();

        let bank = manager.resolve(&logins[1].reference).await;
        assert_eq!(bank.expect("it was to be kept").value, "the-value");
        // Nobody is told that one is kept which was already going.
        assert!(too_late.await.unwrap().is_err());
        assert!(storage.get_secret(logins[0].id).await.unwrap().is_none());
    }

    /// Listing the logins runs none of the person's commands: their store
    /// would ask to be unlocked whenever the page is opened.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_persons_store_is_read_as_the_gateway_starts_and_by_no_listing() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let at = root.path().display();
        let commands = LoginsConfig {
            save_command: format!("cat > '{at}/'$SWAGE_LOGIN_ID"),
            read_command: format!("echo read >> '{at}/reads'; cat '{at}/'$SWAGE_LOGIN_ID"),
            remove_command: format!("rm '{at}/'$SWAGE_LOGIN_ID"),
        };
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let before = SecretManager::new(storage.clone()).storing_in(&commands);
        before.create_secret(login("mail")).await.unwrap();
        before.create_secret(login("post")).await.unwrap();
        let reads = || {
            std::fs::read_to_string(root.path().join("reads"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        assert!(before.list_secrets().await.unwrap().problems.is_empty());
        // Each was looked for once, before it was saved.
        assert_eq!(reads(), 2);

        let stopping = CancellationToken::new();
        stopping.cancel();
        before
            .clone()
            .stopping_on(stopping)
            .read_other_stores()
            .await;
        assert_eq!(reads(), 2, "shutdown starts no unlocks");
        std::fs::remove_file(root.path().join("reads")).unwrap();

        // A gateway starting knows no value yet.
        let masked = storage.registered_secret_values();
        masked.replace(Vec::new());
        before.read_other_stores().await;
        assert_eq!(reads(), 2);
        assert!(masked.holds_any("it printed the-value"));

        // A store that stays locked is asked once.
        std::fs::remove_file(root.path().join("reads")).unwrap();
        for entry in std::fs::read_dir(root.path()).unwrap() {
            std::fs::remove_file(entry.unwrap().path()).unwrap();
        }
        before.read_other_stores().await;
        assert_eq!(reads(), 1);
        assert!(masked.holds_any("it printed the-value"));
    }

    /// What nobody notices until a login fails is on the page: a value that
    /// the person's store no longer prints, and one too short to blank.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_in_the_persons_store_can_need_attention() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let file = format!("'{}/'$SWAGE_LOGIN_ID", root.path().display());
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage).storing_in(&LoginsConfig {
            save_command: format!("cat > {file}"),
            read_command: format!("cat {file}"),
            remove_command: format!("rm {file}"),
        });
        let mail = manager.create_secret(login("mail")).await.unwrap();
        manager
            .create_secret(CreateSecretRequest {
                value: Some("ab1".into()),
                ..login("short")
            })
            .await
            .unwrap();
        let problems = async || {
            let mut problems: Vec<_> = manager
                .list_secrets()
                .await
                .unwrap()
                .problems
                .into_iter()
                .map(|problem| (problem.name, problem.kind))
                .collect();
            problems.sort_by(|a, b| a.0.cmp(&b.0));
            problems
        };
        let short = ("short".to_owned(), SecretProblemKind::TooShortToHide);
        assert_eq!(problems().await, std::slice::from_ref(&short));

        let kept = root.path().join(mail.id.to_string());
        std::fs::rename(&kept, root.path().join("away")).unwrap();
        manager.resolve(&mail.reference).await.unwrap_err();
        let unreadable = ("mail".to_owned(), SecretProblemKind::Unreadable);
        assert_eq!(problems().await, [unreadable, short.clone()]);

        std::fs::rename(root.path().join("away"), &kept).unwrap();
        manager.resolve(&mail.reference).await.unwrap();
        assert_eq!(problems().await, std::slice::from_ref(&short));

        std::fs::write(&kept, "\r\n").unwrap();
        manager.read_other_stores().await;
        manager.refresh_registered_values().await;
        assert!(
            manager
                .storage
                .registered_secret_values()
                .holds_any("the-value")
        );
        assert!(manager.resolve(&mail.reference).await.is_err());
        assert_eq!(
            problems().await,
            [("mail".to_owned(), SecretProblemKind::Unreadable), short]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_local_write_failure_never_discards_the_live_password_store_entry() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let file = format!("'{}/'$SWAGE_LOGIN_ID", root.path().display());
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone()).storing_in(&LoginsConfig {
            save_command: format!("cat > {file}"),
            read_command: format!("cat {file}"),
            remove_command: format!("rm {file}"),
        });
        let agent = for_an_agent(&storage, &manager).await;
        let mail = agent
            .create_secret(CreateSecretRequest {
                owner_kind: AGENT_OWNER.into(),
                ..login("mail")
            })
            .await
            .unwrap();
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TEMP TRIGGER refuse_create BEFORE INSERT ON secrets
                     BEGIN SELECT RAISE(ABORT, 'write failed'); END;
                     CREATE TEMP TRIGGER refuse_transfer BEFORE UPDATE OF owner_kind ON secrets
                     BEGIN SELECT RAISE(ABORT, 'write failed'); END;
                     CREATE TEMP TRIGGER refuse_removal BEFORE DELETE ON secrets
                     BEGIN SELECT RAISE(ABORT, 'write failed'); END;",
                )
            })
            .await
            .unwrap();
        assert!(manager.create_secret(login("bank")).await.is_err());
        let replacement = RotateSecretRequest {
            value: Some("persons-value".into()),
            external_reference: None,
            metadata: None,
        };
        assert!(manager.rotate_secret(mail.id, replacement).await.is_err());
        assert!(manager.remove_secret(mail.id).await.is_err());
        let current = manager.resolve(&mail.reference).await.unwrap();
        assert_eq!(current.value, "the-value");
        assert_eq!(current.record.owner_kind, AGENT_OWNER);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        assert!(manager.list_secrets().await.unwrap().problems.is_empty());
    }

    /// A save can write its input and then fail. A removal can fail even
    /// when the entry is already gone, as with a missing pass entry.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_replacement_keeps_the_previous_value_and_owner() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let at = root.path().display();
        let store = LoginsConfig {
            save_command: format!("cat > '{at}/'$SWAGE_LOGIN_ID && test ! -e '{at}/fail'"),
            read_command: format!("cat '{at}/'$SWAGE_LOGIN_ID"),
            remove_command: format!("echo $SWAGE_LOGIN_ID >> '{at}/attempts'; exit 1"),
        };
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone()).storing_in(&store);
        let agent = for_an_agent(&storage, &manager).await;
        let mail = agent
            .create_secret(CreateSecretRequest {
                owner_kind: AGENT_OWNER.into(),
                ..login("mail")
            })
            .await
            .unwrap();
        let replace = |value: Option<&str>| RotateSecretRequest {
            value: value.map(str::to_owned),
            external_reference: None,
            metadata: None,
        };
        assert!(manager.rotate_secret(mail.id, replace(None)).await.is_err());
        assert!(!root.path().join("attempts").exists());

        std::fs::write(root.path().join("fail"), "").unwrap();
        assert!(
            manager
                .rotate_secret(mail.id, replace(Some("new-value")))
                .await
                .is_err()
        );
        let old = manager.resolve(&mail.reference).await.unwrap();
        assert_eq!(old.record.owner_kind, AGENT_OWNER);
        assert_eq!(old.value, "the-value");
        let restarted = SecretManager::new(storage.clone()).storing_in(&store);
        let notices = restarted.list_secrets().await.unwrap().problems;
        assert_eq!(notices.len(), 1);
        let notice = &notices[0];
        assert_ne!(notice.secret_id, mail.id);
        assert_eq!(notice.kind, SecretProblemKind::LeftInOwnStore);
        assert!(!notice.detail.contains("new-value"));
        assert!(agent.remove_secret(notice.secret_id).await.is_err());
        restarted.remove_secret(notice.secret_id).await.unwrap();

        std::fs::remove_file(root.path().join("fail")).unwrap();
        let changed = restarted
            .rotate_secret(mail.id, replace(Some("persons-value")))
            .await
            .unwrap();
        assert_eq!(changed.owner_kind, PERSON_OWNER);
        assert_eq!(
            restarted.resolve(&mail.reference).await.unwrap().value,
            "persons-value"
        );
        assert!(agent.remove_secret(mail.id).await.is_err());
        let notices = restarted.list_secrets().await.unwrap().problems;
        assert_eq!(notices.len(), 1);
        assert!(notices[0].detail.contains(&mail.id.to_string()));
        restarted.remove_secret(notices[0].secret_id).await.unwrap();
        let entry = changed.metadata["kept_with"]["entry_id"].as_str().unwrap();
        std::fs::remove_file(root.path().join(entry)).unwrap();
        let removed = restarted.remove_secret(mail.id).await.unwrap();
        assert!(removed.value_left_in.unwrap().contains(entry));
        assert!(storage.get_secret(mail.id).await.unwrap().is_none());
        restarted.remove_ended().await.unwrap();
        assert_eq!(restarted.list_secrets().await.unwrap().problems.len(), 1);
        assert_eq!(
            std::fs::read_to_string(root.path().join("attempts"))
                .unwrap()
                .lines()
                .count(),
            3
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expiry_releases_a_missing_entry_once_and_leaves_its_address() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let at = root.path().display();
        let store = LoginsConfig {
            save_command: format!("cat > '{at}/'$SWAGE_LOGIN_ID"),
            read_command: format!("cat '{at}/'$SWAGE_LOGIN_ID"),
            remove_command: format!("echo attempt >> '{at}/attempts'; rm '{at}/'$SWAGE_LOGIN_ID"),
        };
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone()).storing_in(&store);
        let mail = manager.create_secret(login("mail")).await.unwrap();
        std::fs::remove_file(root.path().join(mail.id.to_string())).unwrap();
        storage
            .set_secret_details(
                mail.id,
                "mail".into(),
                LoginDetails {
                    kept_until: Some(KeptUntil::Date {
                        at: Utc::now() - chrono::Duration::hours(1),
                    }),
                    ..Default::default()
                },
                ConfigChangeCaller::OPERATOR_HTTP.secret_change_maker(),
            )
            .await
            .unwrap();
        for _ in 0..2 {
            manager.remove_ended().await.unwrap();
            let list = manager.list_secrets().await.unwrap();
            assert!(list.secrets.is_empty());
            assert_eq!(list.problems.len(), 1);
            assert!(list.problems[0].detail.contains(&mail.id.to_string()));
        }
        assert_eq!(
            std::fs::read_to_string(root.path().join("attempts")).unwrap(),
            "attempt\n"
        );
    }

    /// The command that reads can stay as it was while the others go to
    /// another store, which has nothing under the login's id.
    #[tokio::test(flavor = "multi_thread")]
    async fn another_command_to_remove_with_is_not_taken_to_reach_an_older_login() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let file = format!("'{}/'$SWAGE_LOGIN_ID", root.path().display());
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let before = LoginsConfig {
            save_command: format!("cat > {file}"),
            read_command: format!("cat {file}"),
            remove_command: format!("rm {file}"),
        };
        let first = SecretManager::new(storage.clone()).storing_in(&before);
        let mail = first.create_secret(login("mail")).await.unwrap();
        let second = SecretManager::new(storage).storing_in(&LoginsConfig {
            remove_command: "true".into(),
            ..before
        });
        let removed = second.remove_secret(mail.id).await.unwrap();
        assert!(root.path().join(mail.id.to_string()).exists());
        assert!(removed.value_left_in.is_some(), "the person is told");
    }

    /// Commands that go by the login's name have one place for a login and
    /// its replacement. Reading a place with nothing in it prints nothing.
    fn named_store(root: &std::path::Path) -> LoginsConfig {
        let file = format!("'{}/'\"$SWAGE_LOGIN_NAME\"", root.display());
        LoginsConfig {
            save_command: format!("cat > {file}"),
            read_command: format!("[ ! -e {file} ] || cat {file}"),
            remove_command: format!("rm {file}"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_that_would_write_over_what_the_persons_store_has_is_refused() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone()).storing_in(&named_store(root.path()));
        std::fs::write(root.path().join("bank"), "the-persons-own").unwrap();
        let refused = manager.create_secret(login("bank")).await.unwrap_err();
        assert!(refused.to_string().contains("SWAGE_LOGIN_ID"), "{refused}");
        let bank = std::fs::read_to_string(root.path().join("bank")).unwrap();
        assert_eq!(bank, "the-persons-own");

        let mail = manager.create_secret(login("mail")).await.unwrap();
        let replacement = RotateSecretRequest {
            value: Some("another-value".into()),
            external_reference: None,
            metadata: None,
        };
        let refused = manager
            .rotate_secret(mail.id, replacement)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("nothing was changed"),
            "{refused}"
        );
        assert_eq!(
            manager.resolve(&mail.reference).await.unwrap().value,
            "the-value"
        );
        assert!(manager.list_secrets().await.unwrap().problems.is_empty());

        // A login called something else here is still found, and removed, by
        // the name it was saved under.
        manager
            .change_secret(
                mail.id,
                ChangeSecretRequest {
                    name: "post".into(),
                    details: LoginDetails::default(),
                },
            )
            .await
            .unwrap();
        assert_eq!(
            manager.resolve(&mail.reference).await.unwrap().value,
            "the-value"
        );
        let removed = manager.remove_secret(mail.id).await.unwrap();
        assert_eq!(removed.value_left_in, None);
        assert!(!root.path().join("mail").exists());
    }

    fn renamed(name: &str) -> ChangeSecretRequest {
        ChangeSecretRequest {
            name: name.into(),
            details: LoginDetails::default(),
        }
    }

    fn new_value(value: &str) -> RotateSecretRequest {
        RotateSecretRequest {
            value: Some(value.into()),
            external_reference: None,
            metadata: None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_renamed_logins_old_password_goes_when_it_is_given_a_new_one() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let store = named_store(root.path());
        let manager = SecretManager::new(storage.clone()).storing_in(&store);
        let mail = manager.create_secret(login("mail")).await.unwrap();
        manager
            .change_secret(mail.id, renamed("post"))
            .await
            .unwrap();
        manager
            .rotate_secret(mail.id, new_value("another-value"))
            .await
            .unwrap();
        assert!(!root.path().join("mail").exists(), "the old one is gone");
        let resolved = manager.resolve(&mail.reference).await.unwrap();
        assert_eq!(resolved.value, "another-value");
        assert!(manager.list_secrets().await.unwrap().problems.is_empty());

        // Where the old one cannot be removed, the person is told of it.
        let stuck = SecretManager::new(storage).storing_in(&LoginsConfig {
            remove_command: "exit 1".into(),
            ..store
        });
        let bank = stuck.create_secret(login("bank")).await.unwrap();
        stuck
            .change_secret(bank.id, renamed("savings"))
            .await
            .unwrap();
        stuck
            .rotate_secret(bank.id, new_value("another-value"))
            .await
            .unwrap();
        let problems = stuck.list_secrets().await.unwrap().problems;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].name.contains("bank"), "{problems:?}");
    }

    /// With the old password already gone from the store, the new one can
    /// stand where it did.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_password_saved_where_the_old_one_was_is_not_removed_as_the_old_one() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage).storing_in(&named_store(root.path()));
        let mail = manager.create_secret(login("mail")).await.unwrap();
        std::fs::remove_file(root.path().join("mail")).unwrap();
        manager
            .rotate_secret(mail.id, new_value("another-value"))
            .await
            .unwrap();
        let resolved = manager.resolve(&mail.reference).await.unwrap();
        assert_eq!(resolved.value, "another-value");

        // Another login has since been saved under the name this one had.
        manager
            .change_secret(mail.id, renamed("post"))
            .await
            .unwrap();
        std::fs::remove_file(root.path().join("mail")).unwrap();
        let other = manager.create_secret(login("mail")).await.unwrap();
        manager
            .rotate_secret(mail.id, new_value("a-third-value"))
            .await
            .unwrap();
        let resolved = manager.resolve(&other.reference).await.unwrap();
        assert_eq!(resolved.value, "the-value");
        manager.remove_secret(mail.id).await.unwrap();
        let resolved = manager.resolve(&other.reference).await.unwrap();
        assert_eq!(resolved.value, "the-value");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_read_with_the_persons_own_command_is_found_after_a_rename() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        for name in ["mail", "post"] {
            std::fs::write(root.path().join(name), format!("the {name} password")).unwrap();
        }
        let read = format!("cat '{}/'\"$SWAGE_LOGIN_NAME\"", root.path().display());
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let registered = CreateSecretRequest {
            backend_kind: COMMAND_BACKEND.into(),
            value: None,
            external_reference: Some(read.clone()),
            ..login("mail")
        };
        let mail = manager.create_secret(registered.clone()).await.unwrap();
        manager
            .change_secret(mail.id, renamed("post"))
            .await
            .unwrap();
        let resolved = manager.resolve(&mail.reference).await.unwrap();
        assert_eq!(resolved.value, "the mail password");

        // Told where to read it anew, Swage goes by what it is called now.
        let from = RotateSecretRequest {
            value: None,
            external_reference: Some(read),
            metadata: None,
        };
        manager.rotate_secret(mail.id, from).await.unwrap();
        let resolved = manager.resolve(&mail.reference).await.unwrap();
        assert_eq!(resolved.value, "the post password");

        // Nothing would read a value given with one.
        for (backend_kind, from) in [
            (COMMAND_BACKEND, "true"),
            (ENV_BACKEND, "BANK"),
            (FILE_BACKEND, "/bank"),
        ] {
            let refused = manager
                .create_secret(CreateSecretRequest {
                    name: "bank".into(),
                    backend_kind: backend_kind.into(),
                    external_reference: Some(from.into()),
                    value: Some("the-value".into()),
                    ..registered.clone()
                })
                .await
                .unwrap_err()
                .to_string();
            assert!(!refused.contains("the-value"), "{refused}");
        }
        assert_eq!(storage.list_secrets().await.unwrap().len(), 1);
    }

    /// GnuPG saves without its key and reads only with it, so an entry of the
    /// person's own can be written over while it cannot be read.
    #[tokio::test(flavor = "multi_thread")]
    async fn nothing_is_saved_where_the_persons_store_cannot_say_what_it_has() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let at = root.path().display();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let named = named_store(root.path());
        let locked = LoginsConfig {
            read_command: format!("[ ! -e '{at}/locked' ] || exit 2; {}", named.read_command),
            ..named
        };
        std::fs::write(root.path().join("bank"), "the-persons-own").unwrap();
        std::fs::write(root.path().join("locked"), "").unwrap();
        let manager = SecretManager::new(storage.clone()).storing_in(&locked);
        let refused = manager.create_secret(login("bank")).await.unwrap_err();
        for words in ["could not", "SWAGE_LOGIN_ID"] {
            assert!(refused.to_string().contains(words), "{refused}");
        }
        let bank = std::fs::read_to_string(root.path().join("bank")).unwrap();
        assert_eq!(bank, "the-persons-own");
        let listed = manager.list_secrets().await.unwrap();
        assert!(listed.secrets.is_empty() && listed.problems.is_empty());

        // Where every save has a place of its own, there is nothing to lose.
        let file = format!("'{at}/'$SWAGE_LOGIN_ID");
        let by_the_id = SecretManager::new(storage).storing_in(&LoginsConfig {
            save_command: format!("cat > {file}"),
            read_command: format!("[ ! -e '{at}/locked' ] || exit 2; cat {file}"),
            remove_command: format!("rm {file}"),
        });
        by_the_id.create_secret(login("bank")).await.unwrap();
    }

    /// The store can ask to be unlocked for the old entry while the login is
    /// replaced from elsewhere.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_failure_to_read_an_old_entry_says_nothing_of_the_one_in_its_place() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let at = root.path().display();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage).storing_in(&LoginsConfig {
            save_command: format!("cat > '{at}/'$SWAGE_LOGIN_ID"),
            read_command: format!(
                "if [ -e '{at}/slow' ]; then rm '{at}/slow'; touch '{at}/reading'; \
                 until [ -e '{at}/go' ]; do sleep 0.01; done; fi; cat '{at}/'$SWAGE_LOGIN_ID"
            ),
            remove_command: format!("rm '{at}/'$SWAGE_LOGIN_ID"),
        });
        let mail = manager.create_secret(login("mail")).await.unwrap();
        std::fs::write(root.path().join("slow"), "").unwrap();
        let reading = {
            let (manager, reference) = (manager.clone(), mail.reference.clone());
            tokio::spawn(async move { manager.resolve(&reference).await })
        };
        crate::test_support::observe_until(async || {
            root.path().join("reading").exists().then_some(())
        })
        .await
        .expect("the old entry is being read");
        manager
            .rotate_secret(
                mail.id,
                RotateSecretRequest {
                    value: Some("another-value".into()),
                    external_reference: None,
                    metadata: None,
                },
            )
            .await
            .unwrap();
        std::fs::write(root.path().join("go"), "").unwrap();
        assert!(reading.await.unwrap().is_err());
        let problems = manager.list_secrets().await.unwrap().problems;
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(
            manager.resolve(&mail.reference).await.unwrap().value,
            "another-value"
        );
    }

    /// A person's own script may go by the id with nothing in the settings to
    /// say so, or may go by the name. Neither has the login in use removed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_replacement_through_the_persons_script_removes_only_the_old_entry() {
        use std::os::unix::fs::PermissionsExt;

        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let script = root.path().join("store.sh");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nfile='{}/'$SWAGE_LOGIN_ID\ncase $1 in\n\
                 save) cat > \"$file\";;\nread) [ ! -e \"$file\" ] || cat \"$file\";;\nremove) rm \"$file\";;\nesac\n",
                root.path().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let command = |doing: &str| format!("sh '{}' {doing}", script.display());
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage).storing_in(&LoginsConfig {
            save_command: command("save"),
            read_command: command("read"),
            remove_command: command("remove"),
        });
        let mail = manager.create_secret(login("mail")).await.unwrap();
        manager
            .rotate_secret(
                mail.id,
                RotateSecretRequest {
                    value: Some("another-value".into()),
                    external_reference: None,
                    metadata: None,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            manager.resolve(&mail.reference).await.unwrap().value,
            "another-value"
        );
        assert!(!root.path().join(mail.id.to_string()).exists());
        assert!(manager.list_secrets().await.unwrap().problems.is_empty());
    }

    /// The login has gone from Swage by then, so what the store may still hold
    /// is on the page.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_removal_that_waits_to_be_unlocked_ends_with_the_gateway() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let at = root.path().display();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let stopping = CancellationToken::new();
        let manager = SecretManager::new(storage.clone())
            .storing_in(&LoginsConfig {
                save_command: format!("cat > '{at}/'$SWAGE_LOGIN_ID"),
                read_command: format!("cat '{at}/'$SWAGE_LOGIN_ID"),
                remove_command: format!("touch '{at}/asked'; : $SWAGE_LOGIN_ID; exec sleep 600"),
            })
            .stopping_on(stopping.clone());
        let mail = manager.create_secret(login("mail")).await.unwrap();
        let stop = async {
            crate::test_support::observe_until(async || {
                root.path().join("asked").exists().then_some(())
            })
            .await
            .expect("the store is asked");
            stopping.cancel();
        };
        let (removed, ()) = tokio::time::timeout(crate::test_support::HANG_BOUND, async {
            tokio::join!(manager.remove_secret(mail.id), stop)
        })
        .await
        .expect("the removal is given up");
        assert!(removed.unwrap().value_left_in.is_some());
        assert!(storage.list_secrets().await.unwrap().is_empty());
        let problems = manager.list_secrets().await.unwrap().problems;
        assert_eq!(problems.len(), 1);
        assert_eq!(problems[0].kind, SecretProblemKind::LeftInOwnStore);
    }

    /// As when it runs out of time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_that_is_given_up_on_leaves_nothing_of_its_own_running() {
        let _guard = with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let started = root.path().join("started");
        let manager = SecretManager::new(Arc::new(SqliteStorage::in_memory().unwrap())).storing_in(
            &LoginsConfig {
                save_command: format!(
                    "cat > '{}/'$SWAGE_LOGIN_ID; sleep 60 & echo $! > '{}'; wait",
                    root.path().display(),
                    started.display()
                ),
                read_command: "true".into(),
                remove_command: "true".into(),
            },
        );
        let child = {
            let saving = manager.create_secret(login("mail"));
            tokio::pin!(saving);
            loop {
                let written = std::fs::read_to_string(&started).unwrap_or_default();
                if let Ok(id) = written.trim().parse::<u32>() {
                    break id;
                }
                tokio::select! {
                    saved = &mut saving => panic!("it waits for its child: {saved:?}"),
                    () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
                }
            }
        };
        let restarted = SecretManager::new(manager.storage.clone());
        let list = restarted.list_secrets().await.unwrap();
        assert!(list.secrets.is_empty());
        assert_eq!(list.problems.len(), 1);
        assert_eq!(list.problems[0].kind, SecretProblemKind::LeftInOwnStore);
        let running = || {
            // One that has ended and that nobody has waited for is still listed.
            std::fs::read_to_string(format!("/proc/{child}/stat"))
                .is_ok_and(|stat| !stat.contains(") Z "))
        };
        for _ in 0..100 {
            if !running() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the command's child is still running");
    }

    /// A schedule that runs once is over as soon as it has fired, and the run
    /// it fired is what asks for the login.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_is_stored_for_a_one_off_schedule_while_its_run_is_at_work() {
        use swage_storage::model::{NewSchedule, NewScheduleRun, ScheduleRunUpdate};
        use swage_storage::{ScheduleRunState, ScheduleRunTrigger, ScheduleStore, TopicStore};

        let _guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let general = storage.general_scope().await.unwrap();
        let schedule = storage
            .create_schedule(NewSchedule {
                id: Uuid::new_v4(),
                message: "send it".into(),
                status: swage_storage::ScheduleStatus::Completed,
                kind: swage_storage::ScheduleKind::OneShot,
                expression: "2026-12-24T12:00:00Z".into(),
                session_policy: swage_storage::SessionPolicy::Fresh {
                    topic_id: Some(general.id),
                    agent_id: "agent".into(),
                },
                creator: swage_storage::ScheduleCreator::User,
                delivery_routing: json!({}),
                gate: None,
                script: None,
                next_run_at: None,
                last_run_at: None,
                limits_handed_on: None,
            })
            .await
            .unwrap();
        let run = storage
            .create_schedule_run(NewScheduleRun::pending(
                schedule.id,
                ScheduleRunTrigger::Tick,
                None,
            ))
            .await
            .unwrap();
        let kept_for_it = |name| {
            let mut request = login(name);
            request.details.kept_until = Some(KeptUntil::Schedule {
                schedule_id: schedule.id,
            });
            request
        };
        manager.create_secret(kept_for_it("mail")).await.unwrap();
        storage
            .update_schedule_run(
                run.id,
                ScheduleRunUpdate {
                    state: Some(ScheduleRunState::Completed),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        manager
            .create_secret(kept_for_it("post"))
            .await
            .expect_err("nothing of it will run again");
    }

    /// What was allowed about a login is kept with that login, under the name
    /// it has now, and goes with nothing else of the name it had.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_name_keeps_what_was_allowed_about_the_login_that_has_it() {
        use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
        use swage_storage::ApprovalStore;

        let _guard = with_secret_env().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let manager = SecretManager::new(storage.clone());
        let mail = manager.create_secret(login("mail")).await.unwrap();
        let key = manager
            .create_secret(CreateSecretRequest {
                name: "mail".into(),
                ..scoped("provider_key", "global", None)
            })
            .await
            .unwrap();
        let record = storage.get_secret(mail.id).await.unwrap().unwrap();
        storage
            .remember_answer(
                RememberedAnswer {
                    subject: QuestionSubject::for_resource(&crate::login::resource(&record)),
                    remembered_for: RememberedFor::Everywhere,
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
        for (id, name) in [(key.id, "the provider"), (mail.id, "post")] {
            manager
                .change_secret(
                    id,
                    ChangeSecretRequest {
                        name: name.into(),
                        details: LoginDetails::default(),
                    },
                )
                .await
                .unwrap();
        }
        let kept = storage.every_remembered_answer().await.unwrap();
        assert_eq!(kept.len(), 1);
        let record = storage.get_secret(mail.id).await.unwrap().unwrap();
        assert_eq!(record.name, "post");
        assert_eq!(
            kept[0].answer.subject,
            QuestionSubject::for_resource(&crate::login::resource(&record))
        );
    }
}
