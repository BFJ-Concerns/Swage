//! Logins as a run uses them: which of the stored ones it may have, and how a
//! program it starts fetches one by name.
//!
//! The logins are the entries of the one secret list that Swage does not
//! present for itself (`crate::secret`). Whether a run may use one is
//! `RunAccess`'s to say, as it is of everything else an agent may use
//! (`swage_tool::run_access`); [`add_to`] tells it what the person decided
//! about each login:
//!
//! - an agent left out of the list a login names cannot have it;
//! - an agent the list names has it, unless the login waits for a yes;
//! - a login that waits for a yes waits, whoever is named;
//! - a login that names nobody is open as far as the run's own permissions go.
//!
//! A program asks with `swage-login <name>` and is answered over a socket that
//! lives as long as the run does ([`LoginServer`]). The socket and the command
//! are the same under the sandbox, under its fallback and with no sandbox, and
//! in a turn nobody attends, so a mail program's password command is written
//! once. Nothing is given once the run has ended.
//!
//! A login kept for one website, one provider or one plugin is given to that
//! and to no program: a program could take it anywhere.

mod program;
pub(crate) mod request;
mod server;

pub use program::{is_invocation, run_program};
pub(crate) use server::LoginServer;

use swage_protocol::client::resource::{RefusedBecause, Resource, ResourceItem};
use swage_storage::SecretRecord;
use swage_tool::run_access::RunAccess;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config_change::ConfigChangeCaller;
use crate::secret::{GLOBAL_SCOPE, SITE_SCOPE, SecretManager, same_login_name};
use crate::state::AppState;

/// The command a program fetches a login with.
pub(crate) const PROGRAM: &str = "swage-login";

/// The variable naming the socket [`PROGRAM`] asks over.
pub(crate) const SOCKET_ENV: &str = "SWAGE_LOGIN_SOCKET";

/// The variable naming the call a program belongs to, where the person allowed
/// that call a login once.
pub(crate) const CALL_ENV: &str = "SWAGE_LOGIN_CALL";

/// How often logins that have reached their end are removed. One is unusable
/// from the moment it ends; this is when its value goes.
const REMOVAL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// Remove each login once its date has come or its conversation or schedule
/// has ended.
pub(crate) fn spawn_removal_loop_until_cancelled(
    state: AppState,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    let stopping = shutdown.clone();
    crate::background_loop::spawn_periodic_loop(
        REMOVAL_INTERVAL,
        shutdown,
        "logins that have reached their end could not be looked for",
        move || remove_ended(state.clone(), stopping.clone()),
    )
}

/// Remove each secret that has reached its end. A key a running provider was
/// built with goes from the provider too, and from every turn under way,
/// which may hold one that no provider set up now sends.
pub(crate) async fn remove_ended(
    state: AppState,
    stopping: CancellationToken,
) -> Result<(), swage_core::GatewayError> {
    remove_ended_following(state, stopping, REMOVAL_INTERVAL).await
}

/// [`remove_ended`], looking for keys that have ended since every `interval`
/// while the removals go on.
async fn remove_ended_following(
    state: AppState,
    stopping: CancellationToken,
    interval: std::time::Duration,
) -> Result<(), swage_core::GatewayError> {
    let secrets = SecretManager::for_changes(&state, ConfigChangeCaller::LOGIN_ENDED)
        .stopping_on(stopping.clone());
    let ended = state.storage.ended_secrets(chrono::Utc::now()).await?;
    if ended.is_empty() {
        return Ok(());
    }
    // On a task of its own: the look below waits for the store as well, and
    // a removal that nothing polled could be handed the store's one connection
    // and never let it go.
    let sweep = tokio::spawn({
        let (secrets, ended) = (secrets.clone(), ended.clone());
        async move { secrets.remove_ended_among(ended).await }
    });
    tokio::pin!(sweep);
    // Follow keys before the first unlock and keep checking at the usual
    // interval while a succession of unlocks holds this sweep up.
    let mut check = ended;
    let mut finished = false;
    let mut followed = std::collections::HashSet::new();
    loop {
        let ended_keys: Vec<_> = check
            .iter()
            .filter(|record| record.material_kind == "provider_key")
            .map(|record| record.id)
            .collect();
        if !ended_keys.is_empty() {
            let keys = crate::provider_keys::ProviderKeys::new(&secrets);
            crate::provider_keys::follow_key_changes(&state, &keys, &stopping).await;
        }
        let mut newly_ended = false;
        for id in ended_keys {
            newly_ended |= followed.insert(id);
        }
        if newly_ended {
            state.note_provider_keys_changed();
        }
        if finished {
            return Ok(());
        }
        tokio::select! {
            biased;
            // It gives up a command it is running and goes no further than the
            // login it is at.
            () = stopping.cancelled() => {
                follow_sweep(sweep.await);
                return Ok(());
            }
            ended = &mut sweep => {
                follow_sweep(ended);
                announce_logins_changed(&state);
                finished = true;
            }
            () = tokio::time::sleep(interval) => {}
        }
        // A key may have expired just as an unlock finished. Do not add
        // the time spent waiting to the next interval.
        check = match state.storage.ended_secrets(chrono::Utc::now()).await {
            Ok(ended) => ended,
            Err(error) => {
                tracing::warn!(%error, "keys that have ended since could not be looked for");
                Vec::new()
            }
        };
    }
}

fn follow_sweep(ended: Result<(), tokio::task::JoinError>) {
    if let Err(error) = ended {
        tracing::error!(%error, "removing logins that have reached their end broke off");
    }
}

/// Tell every page that shows logins, or waits for one, to read them again.
pub(crate) fn announce_logins_changed(state: &AppState) {
    let _ = state
        .broadcast
        .send(swage_protocol::client::websocket::ServerEvent::LoginsChanged);
}

/// `record` as an agent names it and the person is asked about it.
pub(crate) fn resource(record: &SecretRecord) -> Resource {
    Resource::here(ResourceItem::Login {
        name: record.name.clone(),
        id: Some(record.id),
    })
}

/// Whether the person lets the agent `agent_id` use `login`, as far as the
/// agent's own permissions go.
fn admits(login: &SecretRecord, agent_id: &str) -> bool {
    let named = login.details.agents.as_ref();
    named.is_none_or(|agents| agents.iter().any(|agent| agent == agent_id))
}

/// Tell `access` what the person decided about each of `logins` for the agent
/// `agent_id`.
pub(crate) fn add_to(access: &mut RunAccess, logins: &[SecretRecord], agent_id: &str) {
    for login in logins {
        let list = if !admits(login, agent_id) {
            &mut access.refused
        } else if login.details.waits_for_yes {
            &mut access.asks
        } else if login.details.agents.is_some() {
            &mut access.held
        } else {
            continue;
        };
        list.push(resource(login));
    }
}

/// Hold `access`, the account another run handed its work on with, to what the
/// person has decided about each of `logins` since: one they keep from an agent
/// the work came through is ruled out, and one marked since it was handed on
/// waits for a new yes.
pub(crate) fn hold_to(access: &mut RunAccess, logins: &[SecretRecord]) {
    for login in logins {
        let resource = resource(login);
        if access.agents.iter().any(|agent| !admits(login, agent)) {
            access.refused.push(resource);
            continue;
        }
        if access.login_marks.get(&login.id) == Some(&login.times_marked) {
            continue;
        }
        access.held.retain(|held| !held.covers(&resource));
        if login.details.waits_for_yes {
            access.asks.push(resource);
        }
    }
}

/// Why a name finds no login a program can be given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoLogin {
    /// None is stored under the name.
    Unknown,
    /// Several are, from before two logins could not share a name.
    Several,
    /// The one there is belongs to something other than a program.
    KeptFor(String),
}

impl NoLogin {
    pub(crate) fn because(&self) -> RefusedBecause {
        match self {
            Self::Unknown => RefusedBecause::NotFound,
            Self::Several | Self::KeptFor(_) => RefusedBecause::NotOffered,
        }
    }

    /// What a program's person or agent reads.
    pub(crate) fn says(&self, name: &str) -> String {
        match self {
            Self::Unknown => format!("no login called \"{name}\" is stored in Swage"),
            Self::Several => format!(
                "several logins are called \"{name}\", so none was given; the person can rename \
                 them in Settings, under Logins"
            ),
            Self::KeptFor(what) => {
                format!("the login \"{name}\" is kept for {what} alone, so no program is given it")
            }
        }
    }
}

/// A listed reference always means the name after its first `login:`, even
/// if that login goes away. Other names can also be given bare.
pub(crate) fn name_asked_for(asked: &str) -> &str {
    let asked = asked.trim();
    asked.strip_prefix("login:").unwrap_or(asked).trim()
}

/// The login a program names. A name is matched without regard to case.
pub(crate) fn named<'a>(
    logins: &'a [SecretRecord],
    name: &str,
) -> Result<&'a SecretRecord, NoLogin> {
    let mut found = logins
        .iter()
        .filter(|login| same_login_name(&login.name, name));
    let login = found.next().ok_or(NoLogin::Unknown)?;
    if found.next().is_some() {
        return Err(NoLogin::Several);
    }
    match (login.scope_kind.as_str(), login.scope_id.as_deref()) {
        (GLOBAL_SCOPE, _) => Ok(login),
        (SITE_SCOPE, Some(site)) => Err(NoLogin::KeptFor(site.to_owned())),
        (kind, Some(id)) => Err(NoLogin::KeptFor(format!("the {kind} \"{id}\""))),
        (kind, None) => Err(NoLogin::KeptFor(format!("the {kind}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::permission::PermissionPreset;
    use swage_protocol::client::resource::Standing;
    use swage_protocol::hosting::LoginDetails;

    fn login(name: &str, scope: (&str, Option<&str>), details: LoginDetails) -> SecretRecord {
        let id = uuid::Uuid::new_v4();
        SecretRecord {
            id,
            name: name.into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: scope.0.into(),
            scope_id: scope.1.map(str::to_owned),
            reference: format!("secret://managed/{id}"),
            external_reference: None,
            metadata: serde_json::json!({}),
            status: "active".into(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            revoked_at: None,
            details,
            times_marked: 0,
            ended_at: None,
            last_used_at: None,
        }
    }

    fn for_agents(agents: Option<&[&str]>, waits_for_yes: bool) -> LoginDetails {
        LoginDetails {
            agents: agents.map(|agents| agents.iter().map(|agent| (*agent).to_owned()).collect()),
            waits_for_yes,
            ..LoginDetails::default()
        }
    }

    #[test]
    fn who_may_use_a_login_is_what_the_person_said_of_it() {
        let logins = [
            login("open", (GLOBAL_SCOPE, None), for_agents(None, false)),
            login(
                "mine",
                (GLOBAL_SCOPE, None),
                for_agents(Some(&["post"]), false),
            ),
            login(
                "others",
                (GLOBAL_SCOPE, None),
                for_agents(Some(&["bank"]), false),
            ),
            login(
                "nobodys",
                (GLOBAL_SCOPE, None),
                for_agents(Some(&[]), false),
            ),
            login("marked", (GLOBAL_SCOPE, None), for_agents(None, true)),
            login(
                "mine-marked",
                (GLOBAL_SCOPE, None),
                for_agents(Some(&["post"]), true),
            ),
        ];
        use Standing::{CanTake, CannotHave, Has, MustAsk};
        for (preset, expected) in [
            (
                PermissionPreset::TakesWhatItNeeds,
                [CanTake, Has, CannotHave, CannotHave, MustAsk, MustAsk],
            ),
            (
                PermissionPreset::Workspace,
                [MustAsk, Has, CannotHave, CannotHave, MustAsk, MustAsk],
            ),
            (
                PermissionPreset::UnrestrictedButAsks,
                [Has, Has, CannotHave, CannotHave, MustAsk, MustAsk],
            ),
        ] {
            let mut access = RunAccess {
                preset,
                ..RunAccess::default()
            };
            add_to(&mut access, &logins, "post");
            let standings = logins
                .iter()
                .map(|login| access.standing(&resource(login)))
                .collect::<Vec<_>>();
            assert_eq!(standings, expected, "{preset:?}");
        }
    }

    #[test]
    fn a_name_finds_the_one_login_a_program_may_be_given() {
        let any = LoginDetails::default;
        let logins = [
            login("Mail", (GLOBAL_SCOPE, None), any()),
            login("twice", (GLOBAL_SCOPE, None), any()),
            login("Twice", (GLOBAL_SCOPE, None), any()),
            login("shop", (SITE_SCOPE, Some("https://shop.example")), any()),
            login("main", ("provider", Some("main")), any()),
        ];
        assert_eq!(named(&logins, " mail ").unwrap().name, "Mail");
        assert_eq!(named(&logins, "post").unwrap_err(), NoLogin::Unknown);
        assert_eq!(named(&logins, "twice").unwrap_err(), NoLogin::Several);
        for (name, kept_for) in [("shop", "https://shop.example"), ("main", "provider")] {
            let says = named(&logins, name).unwrap_err().says(name);
            assert!(says.contains(kept_for), "{says}");
        }
    }

    #[test]
    fn a_program_may_name_a_login_as_an_agent_is_shown_it() {
        let any = LoginDetails::default;
        let logins = [
            login("work mail", (GLOBAL_SCOPE, None), any()),
            login("login:odd", (GLOBAL_SCOPE, None), any()),
            login("odd", (GLOBAL_SCOPE, None), any()),
            login("login:lone", (GLOBAL_SCOPE, None), any()),
        ];
        for (asked, name) in [
            ("work mail", "work mail"),
            (" login:work mail ", "work mail"),
            ("login:odd", "odd"),
            ("login:login:odd", "login:odd"),
            ("login:lone", "lone"),
            ("login:login:lone", "login:lone"),
            ("login::mail", ":mail"),
            ("odd", "odd"),
            ("login:post", "post"),
        ] {
            assert_eq!(name_asked_for(asked), name, "{asked}");
        }
        for login in &logins {
            let shown = resource(login).to_string();
            assert_eq!(name_asked_for(&shown), login.name);
        }
    }

    /// A store with `names` in it, each a login whose time has come.
    async fn with_ended_logins(
        names: impl IntoIterator<Item = String>,
    ) -> (AppState, std::sync::Arc<swage_storage::SqliteStorage>) {
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            std::sync::Arc::new(crate::test_support::MockProvider::new(Vec::new())),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        for name in names {
            let login = state
                .secret_manager
                .create_secret(crate::secret::CreateSecretRequest {
                    name: name.clone(),
                    material_kind: "password".into(),
                    owner_kind: "operator".into(),
                    backend_kind: "managed".into(),
                    scope_kind: "global".into(),
                    scope_id: None,
                    metadata: None,
                    value: Some(format!("the password of {name}")),
                    external_reference: None,
                    details: LoginDetails::default(),
                })
                .await
                .unwrap();
            // None is stored with an end that has come.
            state
                .storage
                .set_secret_details(
                    login.id,
                    name,
                    LoginDetails {
                        kept_until: Some(swage_storage::KeptUntil::Date {
                            at: chrono::Utc::now() - chrono::Duration::hours(1),
                        }),
                        ..Default::default()
                    },
                    ConfigChangeCaller::OPERATOR_HTTP.secret_change_maker(),
                )
                .await
                .unwrap();
        }
        (state, storage)
    }

    /// The removals go on beside a look for what has ended since, while
    /// other work keeps the store busy.
    #[tokio::test(flavor = "multi_thread")]
    async fn removing_ended_logins_never_keeps_the_store_from_others() {
        let _env = crate::secret::tests::with_secret_env().await;
        let (state, storage) = with_ended_logins((0..5).map(|n| format!("login {n}"))).await;
        let busy = tokio::spawn(async move {
            loop {
                storage
                    .with_conn(|_| {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                        Ok(())
                    })
                    .await
                    .unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        });
        tokio::time::timeout(
            crate::test_support::HANG_BOUND,
            remove_ended_following(
                state.clone(),
                CancellationToken::new(),
                std::time::Duration::from_millis(1),
            ),
        )
        .await
        .expect("the store goes on answering")
        .unwrap();
        busy.abort();
        assert!(state.storage.list_secrets().await.unwrap().is_empty());
    }

    /// A login goes with the record that says so, or stays.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_login_is_not_removed_without_its_record() {
        let _env = crate::secret::tests::with_secret_env().await;
        let (state, storage) = with_ended_logins(["mail".to_owned()]).await;
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER unrecorded BEFORE INSERT ON audit_events
                     WHEN NEW.event_kind = 'removed' BEGIN SELECT RAISE(ABORT, 'no'); END;",
                )
            })
            .await
            .unwrap();
        let _ = remove_ended(state.clone(), CancellationToken::new()).await;
        assert_eq!(state.storage.list_secrets().await.unwrap().len(), 1);

        storage
            .with_conn(|conn| conn.execute_batch("DROP TRIGGER unrecorded;"))
            .await
            .unwrap();
        remove_ended(state.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert!(state.storage.list_secrets().await.unwrap().is_empty());
        let events = state.storage.list_audit_events().await.unwrap();
        let removed: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == "removed")
            .collect();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].metadata["name"], "mail");
        assert_eq!(removed[0].metadata["why"], "kept only until now");
    }
}
