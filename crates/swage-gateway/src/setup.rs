//! What a new install asks before it is used: how its agents run.
//!
//! The question waits from an install's first start until the person answers
//! or skips it on the page, and either writes a way of running into the
//! install's configuration. An install that says nothing goes on meaning
//! what [`PermissionPreset::default`] does, so the answer is what makes the
//! choice the person's.
//!
//! Only a new install is asked. A gateway records what it finds of this
//! machine's sandbox at every first start ([`crate::host_sandbox`]), so a
//! store holding such a record was in use before, by this release or an
//! earlier one. That the question waits, and that it was answered, are
//! records in the same audit trail and are kept nowhere else.

use axum::Json;
use axum::extract::State;
use swage_core::GatewayError;
use swage_protocol::client::permission::{AnswerSetupRequest, PermissionPreset, SetupResponse};
use swage_protocol::client::security_settings::{SaveSecuritySettingsRequest, SettingsScope};
use swage_storage::{AuditEvent, AuditEventFilter, NewAuditEvent};

use crate::config_change::ConfigChangeCaller;
use crate::error::ApiError;
use crate::security_settings::{read_security_settings, save_under_lock};
use crate::state::AppState;

const ENTITY_KIND: &str = "setup";
const ENTITY_ID: &str = "install";
const WAITING: &str = "setup_waiting";
const ANSWERED: &str = "setup_answered";

/// Leave the question waiting where this is a new install's first start and
/// its configuration does not already say how its agents run. Called before
/// the start records what it found of the machine's sandbox.
pub(crate) async fn ask_a_new_install(state: &AppState) -> Result<(), GatewayError> {
    let used_before = last_event(state, crate::host_sandbox::ENTITY_KIND)
        .await?
        .is_some();
    if used_before
        || last_event(state, ENTITY_KIND).await?.is_some()
        || install_says(state)
            .await
            .map_err(|error| GatewayError::ConfigError(error.to_string()))?
    {
        return Ok(());
    }
    record(
        state,
        WAITING,
        "This install waits to be told how its agents run",
    )
    .await
}

/// `GET /api/setup` — whether the question still waits, what it offers first
/// and how agents run now.
pub async fn get_setup(State(state): State<AppState>) -> Result<Json<SetupResponse>, ApiError> {
    Ok(Json(SetupResponse {
        waiting: waiting(&state).await?,
        offered_first: PermissionPreset::NEW_INSTALL,
        in_force: state.active_config().permission_preset,
    }))
}

/// `POST /api/setup` — write the person's answer, or what was offered first
/// where they skipped the question, into the install's configuration.
pub async fn answer_setup(
    State(state): State<AppState>,
    Json(request): Json<AnswerSetupRequest>,
) -> Result<Json<SetupResponse>, ApiError> {
    // A second window can answer or skip while the first is saving.
    // Check again when it is our turn and record the answer before
    // another writer can change the install's choice.
    let writer = state.config_updates.lock().await;
    if !waiting(&state).await? {
        return Err(ApiError::conflict(format!(
            "How agents run has already been chosen: “{}”. Change it in Settings, under Security.",
            state.active_config().permission_preset.describe()
        )));
    }
    let preset = request
        .permission_preset
        .unwrap_or(PermissionPreset::NEW_INSTALL);
    save_under_lock(
        &state,
        &writer,
        SettingsScope::Install,
        SaveSecuritySettingsRequest {
            permission_preset: Some(Some(preset)),
            ..Default::default()
        },
        ConfigChangeCaller::OPERATOR_HTTP,
    )
    .await?;
    let summary = if request.permission_preset.is_some() {
        format!(
            "Agents run with “{}”, as chosen at setup",
            preset.describe()
        )
    } else {
        format!(
            "Agents run with “{}”: the question at setup was skipped",
            preset.describe()
        )
    };
    record(&state, ANSWERED, &summary).await?;
    drop(writer);
    get_setup(State(state)).await
}

async fn waiting(state: &AppState) -> Result<bool, ApiError> {
    let asked = last_event(state, ENTITY_KIND)
        .await?
        .is_some_and(|event| event.event_kind == WAITING);
    Ok(asked && !install_says(state).await?)
}

/// Whether the install's own configuration names a way of running.
async fn install_says(state: &AppState) -> Result<bool, ApiError> {
    let install = read_security_settings(state, SettingsScope::Install).await?;
    Ok(install.overrides.permission_preset.is_some())
}

async fn last_event(
    state: &AppState,
    entity_kind: &str,
) -> Result<Option<AuditEvent>, GatewayError> {
    let events = state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            entity_kind: Some(entity_kind.into()),
            limit: 1,
            ..Default::default()
        })
        .await?;
    Ok(events.into_iter().next())
}

async fn record(state: &AppState, event_kind: &str, summary: &str) -> Result<(), GatewayError> {
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: format!("setup-{}", uuid::Uuid::new_v4()),
            session_id: None,
            entity_kind: ENTITY_KIND.into(),
            entity_id: ENTITY_ID.into(),
            event_kind: event_kind.into(),
            summary: summary.into(),
            metadata: serde_json::json!({}),
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::{SqliteStorage, Storage, TopicStore};

    use super::*;

    fn gateway(
        storage: &Arc<SqliteStorage>,
        root: &std::path::Path,
        config: swage_config::ResolvedConfig,
    ) -> AppState {
        AppState::new_with_config_root(
            Arc::clone(storage) as Arc<dyn Storage>,
            Arc::clone(storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.to_path_buf(),
        )
    }

    /// Start a gateway on `root` as startup does, as far as setup goes.
    async fn start(storage: &Arc<SqliteStorage>, root: &std::path::Path) -> AppState {
        let state = gateway(storage, root, Default::default());
        ask_a_new_install(&state).await.unwrap();
        crate::host_sandbox::record_probe(
            &state,
            &crate::host_sandbox::HostSandbox::Available,
            &[],
        )
        .await
        .unwrap();
        state
    }

    fn fixture() -> (Arc<SqliteStorage>, tempfile::TempDir) {
        (
            Arc::new(SqliteStorage::in_memory().unwrap()),
            tempfile::tempdir().unwrap(),
        )
    }

    async fn is_waiting(state: &AppState) -> bool {
        get_setup(State(state.clone())).await.unwrap().0.waiting
    }

    async fn answer(state: &AppState, preset: Option<PermissionPreset>) -> Result<(), ApiError> {
        answer_setup(
            State(state.clone()),
            Json(AnswerSetupRequest {
                permission_preset: preset,
            }),
        )
        .await
        .map(|_| ())
    }

    async fn written(state: &AppState) -> Option<PermissionPreset> {
        read_security_settings(state, SettingsScope::Install)
            .await
            .unwrap()
            .overrides
            .permission_preset
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_install_asks_until_it_is_answered_and_never_again() {
        let (storage, root) = fixture();
        assert!(is_waiting(&start(&storage, root.path()).await).await);
        // Left unanswered, the question outlives a restart.
        let state = start(&storage, root.path()).await;
        assert!(is_waiting(&state).await);
        assert_eq!(written(&state).await, None);

        answer(&state, Some(PermissionPreset::TakesWhatItNeeds))
            .await
            .unwrap();
        assert!(!is_waiting(&state).await);
        assert_eq!(
            written(&state).await,
            Some(PermissionPreset::TakesWhatItNeeds)
        );
        assert_eq!(
            state.active_config().permission_preset,
            PermissionPreset::TakesWhatItNeeds
        );
        answer(&state, None)
            .await
            .expect_err("an answered question takes no second answer");
        // The window that came second is shown what the first one chose.
        let now = get_setup(State(state.clone())).await.unwrap().0;
        assert_eq!(now.in_force, PermissionPreset::TakesWhatItNeeds);

        // Going back to saying nothing is the person's choice, not a new
        // install.
        std::fs::remove_file(root.path().join("config.toml")).unwrap();
        assert!(!is_waiting(&start(&storage, root.path()).await).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_one_window_can_answer_setup_even_when_the_other_skips() {
        for other in [None, Some(PermissionPreset::Unrestricted)] {
            let (storage, root) = fixture();
            let state = start(&storage, root.path()).await;
            let choice = PermissionPreset::TakesWhatItNeeds;
            let (first, second) = tokio::join!(answer(&state, Some(choice)), answer(&state, other));
            let (accepted, refused) = match (first, second) {
                (Ok(()), Err(error)) => (choice, error),
                (Err(error), Ok(())) => (other.unwrap_or(PermissionPreset::NEW_INSTALL), error),
                replies => panic!("expected one setup answer and one conflict, got {replies:?}"),
            };
            assert_eq!(refused.status(), axum::http::StatusCode::CONFLICT);
            assert_eq!(written(&state).await, Some(accepted));
            assert_eq!(state.active_config().permission_preset, accepted);
            assert!(!is_waiting(&state).await);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn skipping_setup_cannot_replace_a_choice_being_saved_in_security() {
        let (storage, root) = fixture();
        let state = start(&storage, root.path()).await;
        let choice = PermissionPreset::TakesWhatItNeeds;
        let save = crate::security_settings::save_security_settings(
            &state,
            SettingsScope::Install,
            SaveSecuritySettingsRequest {
                permission_preset: Some(Some(choice)),
                ..Default::default()
            },
            ConfigChangeCaller::OPERATOR_HTTP,
        );
        // The Settings window starts its save first.
        let (saved, skipped) = tokio::join!(biased; save, answer(&state, None));
        saved.unwrap();
        assert_eq!(
            skipped.unwrap_err().status(),
            axum::http::StatusCode::CONFLICT
        );
        assert_eq!(written(&state).await, Some(choice));
        assert_eq!(state.active_config().permission_preset, choice);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn skipping_the_question_writes_what_was_offered_first() {
        let (storage, root) = fixture();
        let state = start(&storage, root.path()).await;
        let offered = get_setup(State(state.clone())).await.unwrap().0;
        assert_eq!(offered.offered_first, PermissionPreset::NEW_INSTALL);
        answer(&state, None).await.unwrap();
        assert_eq!(written(&state).await, Some(PermissionPreset::NEW_INSTALL));
        assert!(!is_waiting(&state).await);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_install_in_use_or_already_configured_is_not_asked() {
        let (storage, root) = fixture();
        // As an earlier release left its store: started, and never asked.
        let earlier = gateway(&storage, root.path(), Default::default());
        crate::host_sandbox::record_probe(
            &earlier,
            &crate::host_sandbox::HostSandbox::Available,
            &[],
        )
        .await
        .unwrap();
        assert!(!is_waiting(&start(&storage, root.path()).await).await);

        let (storage, root) = fixture();
        std::fs::write(
            root.path().join("config.toml"),
            "permission_preset = \"unrestricted\"\n",
        )
        .unwrap();
        assert!(!is_waiting(&start(&storage, root.path()).await).await);
    }
}
