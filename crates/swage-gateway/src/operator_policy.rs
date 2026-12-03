//! Storage for decisions reserved to the operator.
//!
//! In the protected pairing directory each installation credential
//! `gateway-<key>` has a sibling directory `gateway-<key>.policy/`.
//!
//! * `install.toml`, `topic-<uuid>.toml` and the corresponding
//!   `*-agent-<digest>.toml` hold each scope's authored overrides. Topic
//!   identity survives a rename. Agent ids are hashed as UTF-8 so they can
//!   never introduce a path component.
//! * `authority.sqlite3` owns session presets, their session/topic/agent
//!   bindings, pending relaxation confirmations and the answers that allow
//!   later calls to proceed. Confirming, remembering and switching belong
//!   in one transaction. SQLite creates its WAL, SHM and rollback journal
//!   beside this database (`authority.sqlite3-wal`, `-shm`, `-journal`).
//!   Keep backups here and use in-memory SQLite temporary storage.
//!
//! An explicit grant of the data root still reaches `swage.db`, ordinary
//! configuration and memory. Audit events there describe policy changes.
//! Decisions use only the protected records, including the scope in which an
//! answer applies. Ordinary config layers, session rows, pending questions
//! and audit snapshots cannot supply or select a relaxation. Apply the same
//! rule to every setting that can weaken a check, including skip-permissions
//! and consent to degraded execution.
//!
//! # Supervisor handoff
//!
//! Before enabling pairing, the installation supervisor resolves the data
//! root and operator directory from trusted launch state. It provisions
//! the policy directory (operator-owned, 0700) and database (0600), pins
//! the directory, and verifies that its entire tree and its ancestor names
//! stay protected against replacement for the lifetime of the gateway. This
//! includes files created later by atomic rename or SQLite. Database files
//! and sidecars must be private, regular, singly linked files here. Raw exports
//! must exclude them even through hard links and bind mounts. A managed export of
//! an ancestor must reserve the subtree, its aliases and ancestor names.
//! Worker views and inherited descriptors must uphold those exclusions for
//! native calls, processes and relaxed placements alike.
//!
//! These checks extend the pairing store's exclusion of operator credentials,
//! profiles and control endpoints. The supervisor delivers a readable
//! directory descriptor to its authenticated gateway generation alongside the
//! reserved listener. Enable bootstrap only after the gateway has matched the
//! descriptor, opened the private database and installed the protected readers
//! for startup and turns. A failed handoff leaves pairing disabled.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use swage_client::pairing::operator::OperatorPairings;
use swage_protocol::client::security_settings::SettingsScope;

use crate::access_gate::operator::OperatorAuthority;

mod database;
#[cfg(target_os = "linux")]
pub(crate) mod git;
pub(crate) mod host_program;
mod layers;

pub(crate) use database::{
    AuthorityDatabase, ChangeWorkspaceGrant, IssuedQuestions, NewWorkspaceGrant,
};
pub(crate) use layers::PolicyLayer;

pub(crate) struct OperatorPolicy {
    pub store: OperatorPolicyStore,
    pub database: AuthorityDatabase,
}

impl OperatorPolicy {
    pub(crate) fn open(store: OperatorPolicyStore) -> io::Result<Self> {
        let database = AuthorityDatabase::open(&store)?;
        Ok(Self { store, database })
    }
}

pub(crate) struct OperatorPolicyStore {
    directory: File,
    path: PathBuf,
}

/// The supervisor provisions this slot for the same canonical installation
/// that the pairing store uses for its bootstrap credential.
pub(crate) fn installation_directory(
    pairings: &OperatorPairings,
    data_root: &Path,
) -> io::Result<PathBuf> {
    let slot = pairings.installation_credential(data_root)?;
    Ok(slot.path().with_extension("policy"))
}

impl OperatorPolicyStore {
    /// Adopt the supervisor's verified directory in the operator's gateway.
    pub(crate) fn from_supervisor(
        pairings: &OperatorPairings,
        data_root: &Path,
        directory: File,
    ) -> io::Result<Self> {
        let path = installation_directory(pairings, data_root)?;
        let expected = std::fs::symlink_metadata(&path)?;
        let received = directory.metadata()?;
        // SAFETY: geteuid takes no arguments.
        let owner = unsafe { libc::geteuid() };
        if !expected.is_dir()
            || expected.dev() != received.dev()
            || expected.ino() != received.ino()
            || received.uid() != owner
            || received.mode() & 0o7777 != 0o700
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "policy directory does not match the private installation slot",
            ));
        }
        Ok(Self { directory, path })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn codex_state_dir(&self) -> PathBuf {
        self.path.join("codex-state")
    }

    /// Open in the gateway's verified namespace. Keep this database and its
    /// journals separate from the grantable instance database.
    pub(crate) fn authority_database(&self) -> PathBuf {
        self.path.join("authority.sqlite3")
    }

    // Resolve file operations from the open directory in the gateway's Linux
    // namespace. Only SQLite needs the stable installed path for its sidecars.
    fn pinned_directory(&self) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}", self.directory.as_raw_fd()))
    }

    /// Read just this layer. An absent file inherits. Any other error
    /// prevents the caller from resolving an effective policy.
    pub(crate) fn read_layer(&self, scope: &SettingsScope) -> io::Result<Option<PolicyLayer>> {
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.pinned_directory().join(policy_name(scope)))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Only a missing leaf inherits. Losing access to the directory
                // descriptor through procfs is a storage failure.
                std::fs::metadata(self.pinned_directory())?;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != self.directory.metadata()?.uid()
            || metadata.mode() & 0o7777 != 0o600
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "scoped policy requires a private regular file",
            ));
        }
        let mut body = String::new();
        file.read_to_string(&mut body)?;
        toml::from_str(&body)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// Publish the complete validated layer. For a settings patch the caller
    /// holds the configuration update lock across read, edit and save.
    pub(crate) fn save(
        &self,
        _operator: &OperatorAuthority,
        scope: &SettingsScope,
        policy: &PolicyLayer,
    ) -> io::Result<()> {
        let body = toml::to_string_pretty(policy).map_err(io::Error::other)?;
        let directory = self.pinned_directory();
        let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
        temp.write_all(body.as_bytes())?;
        temp.as_file().sync_all()?;
        temp.persist(directory.join(policy_name(scope)))?;
        self.directory.sync_all()
    }
}

fn policy_name(scope: &SettingsScope) -> String {
    match scope {
        SettingsScope::Install => "install.toml".into(),
        SettingsScope::Topic { topic_id } => format!("topic-{topic_id}.toml"),
        SettingsScope::Agent { topic_id, agent_id } => {
            let parent = topic_id.map_or_else(|| "install".into(), |id| format!("topic-{id}"));
            let digest: String = Sha256::digest(agent_id.as_bytes())
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("{parent}-agent-{digest}.toml")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::DirBuilderExt;

    use axum::extract::FromRequestParts;
    use swage_protocol::client::permission::PermissionPreset;
    use swage_protocol::client::question::{
        AnswerScope, QuestionOwner, QuestionPlace, QuestionSubject,
    };
    use swage_storage::{
        SqliteStorage,
        model::{ApprovalState, NewApprovalRequest, SessionQuestionResult},
        store::{SessionStore, TopicStore},
    };
    use uuid::Uuid;

    use super::*;
    use crate::access_gate::operator::OperatorPairing;

    pub(super) fn fixture() -> (tempfile::TempDir, OperatorPairings, PathBuf, PathBuf) {
        let installation = tempfile::tempdir().unwrap();
        let root = installation.path().join("instance");
        std::fs::create_dir(&root).unwrap();
        let pairings = OperatorPairings::provision(&installation.path().join("state")).unwrap();
        let directory = installation_directory(&pairings, &root).unwrap();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        (installation, pairings, root, directory)
    }

    async fn proof() -> OperatorAuthority {
        let (mut parts, _) = axum::http::Request::builder()
            .header(swage_client::pairing::operator::HEADER, "policy fixture")
            .body(())
            .unwrap()
            .into_parts();
        parts
            .extensions
            .insert(OperatorPairing::for_credential("policy fixture"));
        OperatorAuthority::from_request_parts(&mut parts, &())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn resolved_security_uses_the_private_scopes_and_keeps_the_runtime_catalogue() {
        let (_installation, pairings, data, path) = fixture();
        let store =
            OperatorPolicyStore::from_supervisor(&pairings, &data, File::open(&path).unwrap())
                .unwrap();
        assert!(
            OperatorPolicyStore::from_supervisor(&pairings, &data, File::open(&data).unwrap())
                .is_err()
        );
        let operator = proof().await;
        let topic = Uuid::new_v4();
        let scope = SettingsScope::Topic { topic_id: topic };
        let mut layer = PolicyLayer::default();
        layer.overrides.permission_preset = Some(PermissionPreset::ReadOnly);
        store.save(&operator, &scope, &layer).unwrap();
        assert_eq!(
            std::fs::metadata(path.join(policy_name(&scope)))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );

        let mut ordinary = swage_config::ResolvedConfig {
            permission_preset: PermissionPreset::Unrestricted,
            dangerously_skip_permissions: true,
            ..Default::default()
        };
        ordinary.sandbox.enabled = false;
        ordinary.runtime.tools.max_output_bytes = 1234;
        store
            .apply_policy(&mut ordinary, Some(topic), Some("gateway"))
            .unwrap();
        assert_eq!(ordinary.permission_preset, PermissionPreset::ReadOnly);
        assert!(ordinary.sandbox.enabled);
        assert!(!ordinary.dangerously_skip_permissions);
        assert_eq!(ordinary.runtime.tools.max_output_bytes, 1234);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn operator_settings_save_changes_only_the_private_scope_file() {
        use std::sync::Arc;
        use swage_protocol::client::security_settings::SaveSecuritySettingsRequest;

        let (_installation, pairings, data, path) = fixture();
        let ordinary = data.join("config.toml");
        let original = "permission_preset = 'unrestricted'\n";
        std::fs::write(&ordinary, original).unwrap();
        let store =
            OperatorPolicyStore::from_supervisor(&pairings, &data, File::open(&path).unwrap())
                .unwrap();
        let mut config = swage_config::ResolvedConfig::default();
        store.apply_policy(&mut config, None, None).unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let mut state = crate::state::AppState::new_with_config_root(
            storage.clone(),
            storage,
            Arc::new(crate::turn::tests::MockProvider::new(Vec::new())),
            config,
            swage_tool::dispatch::ToolDispatcher::allow_all(Vec::new()),
            None,
            data,
        );
        state.operator_policy = Some(Arc::new(OperatorPolicy::open(store).unwrap()));

        let response = crate::security_settings::save_security_settings(
            &proof().await,
            &state,
            SettingsScope::Install,
            SaveSecuritySettingsRequest {
                permission_preset: Some(Some(PermissionPreset::ReadOnly)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(
            response.effective.permission_preset,
            PermissionPreset::ReadOnly
        );
        assert_eq!(
            state.active_config().permission_preset,
            PermissionPreset::ReadOnly
        );
        assert_eq!(std::fs::read_to_string(ordinary).unwrap(), original);
        assert!(
            std::fs::read_to_string(path.join("install.toml"))
                .unwrap()
                .contains("read_only")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn confirmation_and_remembered_answer_survive_reopen_with_the_protected_preset() {
        let (_installation, pairings, data, path) = fixture();
        let open = || {
            let store =
                OperatorPolicyStore::from_supervisor(&pairings, &data, File::open(&path).unwrap())
                    .unwrap();
            OperatorPolicy::open(store).unwrap()
        };
        let policy = open();
        let ordinary = SqliteStorage::in_memory().unwrap();
        let topic = ordinary.general_scope().await.unwrap();
        let mut session = ordinary
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let place = QuestionPlace {
            session_id: session.id,
            topic_id: None,
        };
        policy
            .database
            .initialise(&session, PermissionPreset::Workspace)
            .unwrap();
        session.permission_preset = Some(PermissionPreset::Unrestricted);
        assert_eq!(
            policy.database.preset(&session).unwrap(),
            Some(PermissionPreset::Workspace)
        );
        let mut changed = session.clone();
        changed.agent_id = "different".into();
        assert!(policy.database.preset(&changed).is_err());

        let request = NewApprovalRequest {
            owner: QuestionOwner::Session(session.id),
            agent_id: session.agent_id.clone(),
            subject: QuestionSubject::Unrestricted,
            offered: QuestionSubject::Unrestricted.offered_scopes(&place),
            tool_name: None,
            tool_arguments: None,
            hook_name: None,
            prompt: "Fixture confirmation".into(),
            context: None,
            timeout_at: None,
            timeout_policy: Default::default(),
        };
        let confirmation = policy
            .database
            .create_confirmation(&session, place, request)
            .unwrap();
        assert!(
            policy
                .database
                .decide_confirmation(&session, confirmation.id, Some(AnswerScope::Topic), None)
                .is_err()
        );
        assert_eq!(
            policy.database.preset(&session).unwrap(),
            Some(PermissionPreset::Workspace)
        );
        assert!(policy.database.answers().unwrap().is_empty());
        assert_eq!(
            policy
                .database
                .decide_confirmation(
                    &session,
                    confirmation.id,
                    Some(AnswerScope::Everywhere),
                    None
                )
                .unwrap(),
            SessionQuestionResult::InTime(())
        );
        drop(policy);

        let reopened = open();
        assert_eq!(
            reopened.database.preset(&session).unwrap(),
            Some(PermissionPreset::Unrestricted)
        );
        assert_eq!(
            reopened
                .database
                .confirmation(confirmation.id)
                .unwrap()
                .unwrap()
                .state,
            ApprovalState::Approved
        );
        assert_eq!(reopened.database.answers().unwrap().len(), 1);
        assert_eq!(
            reopened
                .database
                .decide_confirmation(
                    &session,
                    confirmation.id,
                    Some(AnswerScope::Everywhere),
                    None
                )
                .unwrap(),
            SessionQuestionResult::Closed
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_worker_keeps_its_grant_generation_when_the_operator_relinks() {
        let (_installation, pairings, data, path) = fixture();
        let store =
            OperatorPolicyStore::from_supervisor(&pairings, &data, File::open(&path).unwrap())
                .unwrap();
        let policy = OperatorPolicy::open(store).unwrap();
        let ordinary = SqliteStorage::in_memory().unwrap();
        let topic = ordinary.general_scope().await.unwrap();
        let session = ordinary
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        let attachment = Uuid::new_v4();
        let project = data.join("project");
        let directory = project.join("child");
        policy
            .database
            .attach(NewWorkspaceGrant {
                id: attachment,
                topic: topic.id,
                root: project.to_str().unwrap(),
                label: "Fixture project",
                trusted: true,
                permissions: &["read".into(), "write".into()],
                default: true,
                active_session: None,
            })
            .unwrap();
        let (grant, root, can_write) = policy
            .database
            .workspace_grant_for(topic.id, &directory)
            .unwrap()
            .unwrap();
        let placement = crate::turn::ResolvedWorkerDirectory {
            path: directory.clone(),
            can_write,
            authority_path: root,
            authority_context_id: Uuid::new_v4(),
            workspace_grant: Some(grant),
            special_authority: None,
        };
        policy
            .database
            .initialise_placed(&session, PermissionPreset::Workspace, Some(&placement))
            .unwrap();
        assert_eq!(
            policy.database.session_worker_directory(&session).unwrap(),
            Some(placement)
        );

        let renamed = data.join("moved");
        policy
            .database
            .change_workspace(
                topic.id,
                attachment,
                ChangeWorkspaceGrant::Relink(renamed.to_str().unwrap()),
            )
            .unwrap();
        assert!(
            policy
                .database
                .workspace_grant_for(topic.id, &directory)
                .unwrap()
                .is_none()
        );
        let (replacement, _, _) = policy
            .database
            .workspace_grant_for(topic.id, &renamed)
            .unwrap()
            .unwrap();
        assert_ne!(replacement, grant);
        assert!(policy.database.session_worker_directory(&session).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn issued_question_closes_and_remembers_its_verified_subject_together() {
        use swage_protocol::client::approval::{ApprovalDecision, ApprovalDecisionValue};
        use swage_protocol::client::question::LocationAccess;

        let (_installation, pairings, data, path) = fixture();
        let store =
            OperatorPolicyStore::from_supervisor(&pairings, &data, File::open(&path).unwrap())
                .unwrap();
        let policy = OperatorPolicy::open(store).unwrap();
        let ordinary = SqliteStorage::in_memory().unwrap();
        let topic = ordinary.general_scope().await.unwrap();
        let session = ordinary
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .unwrap();
        policy
            .database
            .initialise(&session, PermissionPreset::Workspace)
            .unwrap();
        let place = QuestionPlace {
            session_id: session.id,
            topic_id: None,
        };
        let subject = QuestionSubject::Location {
            path: data.join("fixture").to_str().unwrap().into(),
            access: LocationAccess::Read,
        };
        let question = policy
            .database
            .issue(
                &session,
                place,
                NewApprovalRequest {
                    owner: QuestionOwner::Turn(Uuid::new_v4()),
                    agent_id: session.agent_id.clone(),
                    offered: subject.offered_scopes(&place),
                    subject: subject.clone(),
                    tool_name: Some("file_read".into()),
                    tool_arguments: Some(serde_json::json!({"path": "fixture"})),
                    hook_name: None,
                    prompt: "Read the fixture file?".into(),
                    context: None,
                    timeout_at: None,
                    timeout_policy: Default::default(),
                },
            )
            .unwrap();
        let decision = ApprovalDecision {
            decision: ApprovalDecisionValue::Approved,
            scope: AnswerScope::Session,
            reason: None,
        };
        let database = &policy.database;
        assert!(
            database
                .decide(None, session.id, question.id, &decision)
                .is_err()
        );
        let operator = proof().await;
        assert!(matches!(
            database
                .decide(Some(&operator), Uuid::new_v4(), question.id, &decision)
                .unwrap(),
            SessionQuestionResult::Closed
        ));
        assert!(database.answers().unwrap().is_empty());
        let SessionQuestionResult::InTime(settled) = database
            .decide(Some(&operator), session.id, question.id, &decision)
            .unwrap()
        else {
            panic!("the issued question should settle");
        };
        assert_eq!(settled.state, ApprovalState::Approved);
        assert_eq!(
            database
                .issued(session.id, question.id)
                .unwrap()
                .unwrap()
                .state,
            ApprovalState::Approved
        );
        let answers = database.answers().unwrap();
        assert_eq!(answers.len(), 1);
        assert_eq!(answers[0].answer.subject, subject);
        assert_eq!(answers[0].approval_id, Some(question.id));
        assert!(matches!(
            database
                .decide(Some(&operator), session.id, question.id, &decision)
                .unwrap(),
            SessionQuestionResult::Closed
        ));
    }
}
