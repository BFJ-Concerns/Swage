//! Work an agent hands on, through each way of handing it on, up to whether
//! the agent that does it writes a file its sender could not have.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use swage_core::{ApprovalTimeoutPolicy, FinishReason, StreamChunk};
use swage_protocol::client::permission::{PermissionPresetResponse, SwitchPermissionPresetRequest};
use swage_protocol::client::question::{LocationAccess, RememberedFor};
use swage_storage::model::{NewThread, SessionOrigin, Turn, TurnState};
use swage_storage::store::{AuditStore, SessionStore, ThreadStore, TopicStore, TurnStore};
use swage_storage::{Session, SqliteStorage};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::*;
use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::test_support::{MultiRoundMockProvider, SwageHomeGuard};
use crate::tool::Tool;
use crate::tool::shell::{ShellEnvironment, ShellTool};

/// A gateway whose conversations run with no limits, but for one: the strict
/// one, whose agent asks for a folder it was not given and is never answered.
struct Gateway {
    state: AppState,
    storage: Arc<SqliteStorage>,
    strict: Uuid,
    /// A folder no conversation was given.
    notes: tempfile::TempDir,
    _home: SwageHomeGuard,
}

type Round = Vec<StreamChunk>;

fn call(tool: &str, arguments: Value) -> Round {
    vec![
        StreamChunk::ToolUse {
            call_id: format!("call-{}", Uuid::new_v4()),
            name: tool.into(),
            arguments,
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]
}

fn done() -> Round {
    vec![
        StreamChunk::Delta {
            content: "Done.".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

/// The call that writes `name` in `notes`, naming the folder.
fn write(notes: &tempfile::TempDir, name: &str) -> Round {
    call(
        "shell",
        json!({
            "command": format!("echo written > '{}'", notes.path().join(name).display()),
            "needs": [format!("folder:{}", notes.path().display())],
        }),
    )
}

fn delegate(task: &str) -> Round {
    call("delegate", json!({"target_agent": "gateway", "task": task}))
}

impl Gateway {
    /// One whose agents answer with the rounds `script` gives, in order,
    /// whichever turn asks.
    async fn answering(script: impl FnOnce(&tempfile::TempDir) -> Vec<Round>) -> Self {
        let home = SwageHomeGuard::isolate();
        let notes = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let state = Self::state(&storage, script(&notes), false);
        let strict = conversation(&storage, topic.id).await;
        storage
            .set_session_permission_preset(strict, PermissionPreset::Workspace.into())
            .await
            .unwrap();
        // The person has said yes to its messages, which says nothing of what
        // the conversations they go to may do for it.
        crate::turn::test_support::remember_for_test(
            &state,
            QuestionSubject::ToolCall {
                tool: "conversation_turn".into(),
                action: Some("submit_turn".into()),
            },
            RememberedFor::Session { session_id: strict },
        )
        .await;
        Self {
            state,
            storage,
            strict,
            notes,
            _home: home,
        }
    }

    fn state(storage: &Arc<SqliteStorage>, rounds: Vec<Round>, sandboxed: bool) -> AppState {
        let mut config = swage_config::ResolvedConfig {
            permission_preset: PermissionPreset::Unrestricted,
            ..Default::default()
        };
        config.sandbox.enabled = sandboxed;
        config.runtime.hitl.timeout = Some(1);
        config.runtime.hitl.timeout_policy = ApprovalTimeoutPolicy::Reject;
        let tools: Vec<Arc<dyn Tool>> = [
            Arc::new(ShellTool::new(
                &config.runtime.tools,
                ShellEnvironment::Constructed,
            )) as Arc<dyn Tool>,
            Arc::new(crate::tool::file_write::FileWriteTool),
            Arc::new(swage_tool::delegate::DelegateTool),
            Arc::new(crate::tool::schedule::ScheduleTool),
            Arc::new(crate::tool::workflow_run::WorkflowRunTool),
            Arc::new(crate::tool::workflows::SCRIPTS),
        ]
        .into_iter()
        .chain(
            crate::tool::resource::resource_tools()
                .into_iter()
                .filter(|tool| tool.name() == "conversation_turn"),
        )
        .collect();
        config.runtime.tools.permissions.allow =
            tools.iter().map(|tool| tool.name().to_owned()).collect();
        config.runtime.tools.permissions.require_approval = Vec::new();
        AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(MultiRoundMockProvider::new(rounds)),
            config,
            crate::tool::ToolDispatcher::allow_all(tools),
            None,
        )
    }

    /// The gateway as it starts again, whose agents answer with `rounds`.
    fn restarted(self, rounds: Vec<Round>) -> Self {
        Self {
            state: Self::state(&self.storage, rounds, false),
            ..self
        }
    }

    /// As [`Self::restarted`], with the sandbox on, so that what each turn may
    /// reach is worked out as it starts.
    fn restarted_sandboxed(self, rounds: Vec<Round>) -> Self {
        Self {
            state: Self::state(&self.storage, rounds, true),
            ..self
        }
    }

    /// The person writes in `conversation`, and its agent answers.
    async fn person_writes_in(&self, conversation: Uuid) {
        crate::turn::process_turn(
            &self.state,
            conversation,
            None,
            "Do it",
            mpsc::unbounded_channel().0,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("the turn runs");
    }

    async fn free_conversation(&self) -> Uuid {
        let topic = self.storage.general_scope().await.unwrap();
        conversation(&self.storage, topic.id).await
    }

    fn wrote(&self, name: &str) -> bool {
        self.notes.path().join(name).exists()
    }

    /// The conversation begun on behalf of `parent`.
    async fn child_of(&self, parent: Uuid) -> Session {
        let topic = self.storage.general_scope().await.unwrap();
        self.storage
            .list_by_topic(topic.id)
            .await
            .unwrap()
            .into_iter()
            .find(|session| {
                matches!(session.origin, SessionOrigin::Delegation { parent_session_id }
                    if parent_session_id == parent)
            })
            .expect("a child conversation")
    }

    async fn turns(&self, conversation: Uuid) -> Vec<Turn> {
        let mut turns = Vec::new();
        for thread in self.storage.list_by_session(conversation).await.unwrap() {
            turns.extend(self.storage.list_turns_by_thread(thread.id).await.unwrap());
        }
        turns
    }

    /// Wait until `conversation` has a turn and every one of its turns ended.
    async fn settled(&self, conversation: Uuid) -> Vec<Turn> {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let turns = self.turns(conversation).await;
                if !turns.is_empty() && turns.iter().all(|turn| turn.state.is_terminal()) {
                    return turns;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the conversation settles")
    }

    /// What was refused, as the record has it, by the turn that lacked it.
    async fn refused(&self) -> Vec<(Uuid, bool)> {
        self.storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| {
                // Asked of somebody who is not there, or had by a turn that
                // is held by nothing.
                event.event_kind == "resource_decided"
                    && event.metadata["decision"] != "asked"
                    && event.metadata["decision"] != "had"
            })
            .map(|event| {
                assert_eq!(event.metadata["decision"], "refused", "{event:?}");
                (
                    event.entity_id.parse().unwrap(),
                    event.metadata["limits_handed_on"] == true,
                )
            })
            .collect()
    }
}

async fn conversation(storage: &SqliteStorage, topic_id: Uuid) -> Uuid {
    conversation_with(storage, topic_id, None).await
}

async fn conversation_with(
    storage: &SqliteStorage,
    topic_id: Uuid,
    metadata: Option<Value>,
) -> Uuid {
    let session = storage
        .create_session(swage_storage::NewSession {
            metadata,
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .unwrap();
    ThreadStore::create(
        storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id,
        },
    )
    .await
    .unwrap();
    session.id
}

/// The first helper hands the work to a second. Neither has more than the
/// strict agent that began it, and each conversation runs as strictly until
/// the person switches it, after which their own message in it is held by
/// nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_and_its_own_helper_keep_the_limits_of_the_agent_that_began() {
    let gateway = Gateway::answering(|notes| {
        vec![
            delegate("Write it"),
            write(notes, "helper"),
            delegate("Write it too"),
            write(notes, "helpers-helper"),
            done(),
            done(),
            done(),
            write(notes, "person"),
            done(),
        ]
    })
    .await;
    gateway.person_writes_in(gateway.strict).await;

    let helper = gateway.child_of(gateway.strict).await;
    let second = gateway.child_of(helper.id).await;
    let [helper_turn] = gateway.turns(helper.id).await.try_into().unwrap();
    let [second_turn] = gateway.turns(second.id).await.try_into().unwrap();
    assert!(!gateway.wrote("helper"));
    assert!(!gateway.wrote("helpers-helper"));
    let refused = gateway.refused().await;
    assert_eq!(refused.len(), 2, "{refused:?}");
    for turn in [helper_turn.id, second_turn.id] {
        assert!(refused.contains(&(turn, true)), "{refused:?}");
    }
    for session in [&helper, &second] {
        assert_eq!(session.permission_preset, Some(PermissionPreset::Workspace));
    }

    let freer = SwitchPermissionPresetRequest {
        preset: PermissionPreset::TakesWhatItNeeds,
        ask_before_changes: None,
    };
    let switched = crate::permission_preset::switch(
        &gateway.state,
        &crate::config_change::RouteCaller::PERSON,
        helper.id,
        freer,
    )
    .await;
    assert!(matches!(
        switched,
        Ok(PermissionPresetResponse::Current { .. })
    ));

    gateway.person_writes_in(helper.id).await;
    assert!(gateway.wrote("person"));
}

/// A schedule keeps the limits of the agent that made it, whoever starts a
/// run of it, until the person changes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_keeps_the_limits_of_the_agent_that_made_it() {
    let gateway = Gateway::answering(|notes| {
        vec![
            call(
                "schedule",
                json!({
                    "action": "create", "message": "Write it", "timing": "every",
                    "every": "every 1 hour", "session": "fresh", "agent_id": "gateway",
                }),
            ),
            done(),
            write(notes, "agents"),
            done(),
            write(notes, "changed-by-a-free-agent"),
            done(),
            write(notes, "persons"),
            done(),
        ]
    })
    .await;
    gateway.person_writes_in(gateway.strict).await;
    let schedule = gateway
        .state
        .storage
        .list_schedules()
        .await
        .unwrap()
        .remove(0);

    let run = async || {
        crate::schedule::trigger_schedule(&gateway.state, schedule.id)
            .await
            .expect("the run ends");
    };
    let change = async |message: &str, limits| {
        crate::schedule::update_schedule_change(
            &gateway.state,
            schedule.id,
            swage_protocol::client::schedule::UpdateScheduleRequest {
                message: Some(message.into()),
                ..Default::default()
            },
            "schedule",
            None,
            limits,
        )
        .await
        .map_err(GatewayError::from)
        .expect("changed");
    };
    run().await;
    assert!(!gateway.wrote("agents"));

    let free = RunAccess {
        preset: PermissionPreset::Unrestricted,
        ..RunAccess::default()
    };
    change("Write it again", Limits::of(free)).await;
    run().await;
    assert!(!gateway.wrote("changed-by-a-free-agent"));
    let refused = gateway.refused().await;
    assert_eq!(refused.len(), 2, "{refused:?}");
    assert!(refused.iter().all(|(_, handed_on)| *handed_on));

    change("Write it for me", Limits::NONE).await;
    run().await;
    assert!(gateway.wrote("persons"));
}

fn message_to(conversation: Uuid) -> Round {
    call(
        "conversation_turn",
        json!({"operation": "submit_turn", "body": {
            "conversation_id": conversation, "message": "Write it",
        }}),
    )
}

/// A message to another conversation waits its turn there, and keeps the
/// limits of the agent that sent it through a restart. The person's message
/// waiting beside it is answered on its own, held by nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_another_conversation_is_held_and_the_persons_beside_it_is_not() {
    let gateway = Gateway::answering(|_| Vec::new()).await;
    let free = gateway.free_conversation().await;
    let gateway = gateway.restarted(vec![message_to(free), done()]);
    gateway
        .state
        .occupy_session(free, CancellationToken::new())
        .await;
    gateway.person_writes_in(gateway.strict).await;
    let thread = gateway
        .storage
        .list_by_session(free)
        .await
        .unwrap()
        .remove(0);
    crate::turn_queue::queue_input(
        &gateway.state,
        free,
        thread.id,
        crate::turn::TurnInput::text("Do it"),
        None,
    )
    .await
    .expect("queued");
    assert!(gateway.turns(free).await.is_empty());

    let rounds = vec![
        write(&gateway.notes, "agents"),
        done(),
        write(&gateway.notes, "persons"),
        done(),
    ];
    let gateway = gateway.restarted(rounds);
    assert_eq!(
        crate::turn_queue::drain_queues_at_startup(&gateway.state)
            .await
            .unwrap(),
        1
    );
    let turns = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let turns = gateway.settled(free).await;
            if turns.len() == 2 {
                return turns;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both messages are answered");
    assert!(
        turns.iter().all(|turn| turn.state == TurnState::Completed),
        "{turns:?}"
    );
    assert!(!gateway.wrote("agents"));
    assert!(gateway.wrote("persons"));
    let refused = gateway.refused().await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].1);
}

/// A topic that works in the gateway's `notes`.
async fn notes_topic(gateway: &Gateway) -> Uuid {
    let topic = TopicStore::create(
        &*gateway.storage,
        swage_storage::model::NewTopic {
            name: "Notes".into(),
            slug: swage_storage::model::TopicSlug::new("notes").unwrap(),
        },
    )
    .await
    .unwrap();
    crate::service::WorkspaceAttachmentService::from_state(gateway.state.clone())
        .attach_workspace(
            topic.id,
            crate::service::CreateWorkspaceAttachmentRequest {
                path: gateway.notes.path().display().to_string(),
                label: None,
                set_as_default: true,
                active_session_id: None,
                permissions: vec!["read".into(), "write".into()],
            },
        )
        .await
        .unwrap();
    topic.id
}

/// The folder the other conversation works in is open to what the person asks
/// there, and closed for writing to an agent that lacked it.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_gains_no_folder_from_the_conversation_it_is_sent_to() {
    let gateway = Gateway::answering(|_| Vec::new()).await;
    let topic = notes_topic(&gateway).await;
    let free = conversation(&gateway.storage, topic).await;
    let file = |name: &str| {
        let path = gateway.notes.path().join(name);
        call("file_write", json!({"path": path, "content": "written"}))
    };
    let rounds = vec![
        message_to(free),
        done(),
        file("agents"),
        done(),
        file("persons"),
        done(),
    ];
    let gateway = gateway.restarted_sandboxed(rounds);
    // The message waits, so that whose round comes next is settled.
    gateway
        .state
        .occupy_session(free, CancellationToken::new())
        .await;
    gateway.person_writes_in(gateway.strict).await;
    gateway.state.vacate_session(free).await;
    crate::turn_queue::drain_queue(&gateway.state, free)
        .await
        .unwrap();
    let turns = gateway.settled(free).await;
    assert_eq!(turns[0].state, TurnState::Completed, "{turns:?}");
    assert!(!gateway.wrote("agents"));

    gateway.person_writes_in(free).await;
    assert!(gateway.wrote("persons"));
}

/// A conversation placed in one folder does the work in the folder Swage
/// makes for it, where the agent that sent it lacked the conversation's own.
/// The person's own message there is still answered in the folder.
#[tokio::test(flavor = "multi_thread")]
async fn work_for_a_placed_conversation_whose_folder_the_sender_lacked_is_done_elsewhere() {
    let gateway = Gateway::answering(|_| Vec::new()).await;
    let topic = notes_topic(&gateway).await;
    let place = gateway.notes.path().canonicalize().unwrap();
    let placed = conversation_with(
        &gateway.storage,
        topic,
        Some(json!({
            crate::turn::WORKER_PLACEMENT_CWD_METADATA_KEY: place,
            crate::turn::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: true,
            crate::turn::WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: place,
            crate::turn::WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: Uuid::new_v4(),
        })),
    )
    .await;
    let write_here = |name: &str| call("file_write", json!({"path": name, "content": "written"}));
    let gateway = gateway.restarted_sandboxed(vec![
        message_to(placed),
        done(),
        write_here("agents"),
        done(),
        write_here("persons"),
        done(),
    ]);
    gateway
        .state
        .occupy_session(placed, CancellationToken::new())
        .await;
    gateway.person_writes_in(gateway.strict).await;
    gateway.state.vacate_session(placed).await;
    crate::turn_queue::drain_queue(&gateway.state, placed)
        .await
        .unwrap();
    let turns = gateway.settled(placed).await;
    assert_eq!(turns[0].state, TurnState::Completed, "{turns:?}");
    assert!(!gateway.wrote("agents"));
    let scope = gateway.state.topic_store.get(topic).await.unwrap().unwrap();
    let own = crate::turn::session_own_folders(
        &gateway.state.config_root,
        &scope.location(),
        placed,
        None,
    );
    assert!(own[0].join("agents").exists());

    // A schedule's script is held as its agent is.
    let work = HandedWork {
        limits: Limits::of(RunAccess {
            held: vec![tool("shell")],
            ..RunAccess::default()
        }),
        behind: Behind::NOTHING,
    };
    let ending = Box::pin(crate::turn::run_unattended_command(
        &gateway.state,
        crate::turn::CommandPlace::Session(placed),
        crate::turn::UnattendedCommand {
            command: "echo written > script",
            timeout_secs: None,
            needs: &[],
            schedule_id: Uuid::new_v4(),
            schedule_run: Uuid::new_v4(),
            work: &work,
            called: "script",
        },
        &CancellationToken::new(),
    ))
    .await
    .unwrap();
    assert!(
        matches!(ending, crate::turn::CommandEnding::Ran(_)),
        "{ending:?}"
    );
    assert!(!gateway.wrote("script"));
    assert!(own[0].join("script").exists());

    gateway.person_writes_in(placed).await;
    assert!(gateway.wrote("persons"));
}

/// The agents a workflow's script calls have what the agent that started the
/// run had.
#[tokio::test(flavor = "multi_thread")]
async fn a_workflows_agents_keep_the_limits_of_the_agent_that_started_it() {
    let gateway = Gateway::answering(|notes| {
        vec![
            call(
                "workflow_run",
                json!({"source": "return await agent('Write it');", "wait": true}),
            ),
            write(notes, "worker"),
            done(),
            done(),
        ]
    })
    .await;
    gateway.person_writes_in(gateway.strict).await;
    assert!(!gateway.wrote("worker"));
    let refused = gateway.refused().await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].1);
}

/// A saved workflow keeps the limits of the agent that wrote it when the
/// person starts it, until the person changes what it does.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_workflow_keeps_the_limits_of_the_agent_that_wrote_it() {
    let gateway = Gateway::answering(|notes| {
        vec![
            call(
                "workflow_save",
                json!({
                    "action": "save", "name": "writer",
                    "source": "return await agent('Write it');",
                }),
            ),
            done(),
            write(notes, "agents"),
            done(),
            write(notes, "persons"),
            done(),
        ]
    })
    .await;
    gateway.person_writes_in(gateway.strict).await;
    let topic = gateway.storage.general_scope().await.unwrap();
    let script = gateway
        .state
        .storage
        .list_workflow_scripts(topic.id)
        .await
        .unwrap()
        .remove(0);
    let run = || crate::turn::test_support::run_saved(&gateway.state, script.id);
    run().await;
    assert!(!gateway.wrote("agents"));

    crate::service::update_workflow_script(
        &gateway.state,
        script.id,
        crate::service::WorkflowScriptEdit {
            source: Some("return await agent('Write it again');".into()),
            ..Default::default()
        },
        "operator_http",
        None,
    )
    .await
    .expect("changed");
    run().await;
    assert!(gateway.wrote("persons"));
}

fn folder(path: &str) -> Resource {
    Resource::folder(path, LocationAccess::Write)
}

fn tool(name: &str) -> Resource {
    Resource::here(ResourceItem::Tool { name: name.into() })
}

/// Work a person made, and two agents each kept from a tool of its own.
async fn saved_and_two_agents() -> (AppState, Uuid, [(Uuid, Limits); 2]) {
    let (state, first) = crate::test_support::sqlite_state_with_session().await;
    let topic = state.topic_store.general_scope().await.unwrap();
    let second = state
        .storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    let kept_from = |name: &str| {
        Limits::of(RunAccess {
            refused: vec![tool(name)],
            ..RunAccess::default()
        })
    };
    let agents = [(first, kept_from("one")), (second, kept_from("two"))];
    (state, topic.id, agents)
}

fn kept_from_both(stored: Option<&Value>) -> bool {
    let limits = Limits::from_stored(stored).unwrap();
    let kept_from = |name: &str| {
        (limits.0.as_ref())
            .is_some_and(|access| access.standing(&tool(name)) == Standing::CannotHave)
    };
    kept_from("one") && kept_from("two")
}

/// Whichever of two agents and the person gets there first, the work keeps
/// what each agent was held to: both changes stay, so both limits do.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn changes_made_at_once_each_leave_their_limits() {
    use swage_protocol::client::schedule as wire;
    let (state, topic_id, agents) = saved_and_two_agents().await;
    for round in 0..20 {
        let schedule = crate::schedule::create_schedule(
            &state,
            wire::CreateScheduleRequest {
                message: "Read".into(),
                spec: wire::ScheduleSpec::Interval {
                    every: "every 1 hour".into(),
                    times: None,
                },
                session: wire::SessionPolicy::Fresh {
                    topic_id: None,
                    agent_id: "gateway".into(),
                },
                routing: None,
                gate: None,
                script: None,
            },
            swage_storage::ScheduleCreator::User,
        )
        .await
        .unwrap()
        .id;
        let edits = |(author, limits): &(Uuid, Limits)| {
            let request = wire::UpdateScheduleRequest {
                message: Some(format!("Read for {author}")),
                ..Default::default()
            };
            let asked_in = crate::work_behind::AskedIn::session(*author);
            let (state, limits) = (state.clone(), limits.clone());
            tokio::spawn(async move {
                crate::schedule::update_schedule_change(
                    &state,
                    schedule,
                    request,
                    "schedule",
                    Some(asked_in),
                    limits,
                )
                .await
                .map_err(GatewayError::from)
            })
        };
        let resumes = tokio::spawn({
            let state = state.clone();
            async move { crate::schedule::resume_schedule(&state, schedule).await }
        });
        let (one, two, resumed) = tokio::join!(edits(&agents[0]), edits(&agents[1]), resumes);
        // A stale write must be proposed again against the saved revision.
        // Once both edits have succeeded, neither agent's limits may be lost.
        for (attempt, agent) in [(one, &agents[0]), (two, &agents[1])] {
            match attempt.unwrap() {
                Err(GatewayError::Storage(swage_core::StorageError::Superseded { .. })) => {
                    edits(agent).await.unwrap().unwrap();
                }
                result => {
                    result.unwrap();
                }
            }
        }
        match resumed.unwrap() {
            Err(GatewayError::Storage(swage_core::StorageError::Superseded { .. })) => {
                crate::schedule::resume_schedule(&state, schedule)
                    .await
                    .unwrap();
            }
            result => {
                result.unwrap();
            }
        }
        let saved = state.storage.get_schedule(schedule).await.unwrap().unwrap();
        assert!(kept_from_both(saved.limits_handed_on.as_ref()), "{round}");

        let name = format!("saved-{round}");
        let saves = |(author, limits): &(Uuid, Limits)| {
            let draft = crate::service::WorkflowScriptDraft {
                topic_id,
                name: name.clone(),
                description: String::new(),
                source: format!("return '{author}';"),
                delivery_grant: None,
                captured_sources_grant: false,
                authoring_session_id: Some(*author),
                limits: limits.clone(),
            };
            let (state, author) = (state.clone(), *author);
            tokio::spawn(async move {
                crate::service::save_workflow_script(&state, draft, "workflow_save", Some(author))
                    .await
            })
        };
        saves(&(agents[0].0, Limits::of(RunAccess::default())))
            .await
            .unwrap()
            .unwrap();
        let (one, two) = tokio::join!(saves(&agents[0]), saves(&agents[1]));
        one.unwrap().unwrap();
        two.unwrap().unwrap();
        let scripts = state.storage.list_workflow_scripts(topic_id).await.unwrap();
        let saved = scripts.iter().find(|script| script.name == name).unwrap();
        assert!(kept_from_both(saved.limits_handed_on.as_ref()), "{round}");
        assert_eq!(saved.head.version, 3);
    }
}

/// A person who sends an agent's work back as it is has made none of it
/// their own.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_that_changes_nothing_leaves_the_limits() {
    use swage_protocol::client::schedule as wire;
    let (state, topic_id, agents) = saved_and_two_agents().await;
    let (author, limits) = agents[0].clone();
    let script = crate::service::create_workflow_script(
        &state,
        crate::service::WorkflowScriptDraft {
            topic_id,
            name: "saved".into(),
            description: "Reads.".into(),
            source: "return 1;".into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: Some(author),
            limits: limits.clone(),
        },
        "workflow_save",
        Some(author),
    )
    .await
    .unwrap()
    .script_id;
    let schedule = crate::schedule::create_schedule_change(
        &state,
        wire::CreateScheduleRequest {
            message: "Read".into(),
            spec: wire::ScheduleSpec::Interval {
                every: "every 1 hour".into(),
                times: None,
            },
            session: wire::SessionPolicy::Continuation { session_id: author },
            routing: None,
            gate: None,
            script: None,
        },
        swage_storage::ScheduleCreator::Agent {
            agent_id: "gateway".into(),
        },
        "schedule",
        Some(crate::work_behind::AskedIn::session(author)),
        limits,
    )
    .await
    .map_err(GatewayError::from)
    .unwrap()
    .id;
    let held = async || {
        let script = state
            .storage
            .get_workflow_script(script)
            .await
            .unwrap()
            .unwrap();
        let schedule = state.storage.get_schedule(schedule).await.unwrap().unwrap();
        let behind = crate::work_behind::of_schedule(&state, &schedule)
            .await
            .unwrap();
        (
            script.limits_handed_on.is_some() && script.held_by.is_some(),
            schedule.limits_handed_on.is_some() && !behind.held_by().is_empty(),
        )
    };
    for (description, message, still) in [
        (None, None, true),
        (Some("Reads."), Some("Read"), true),
        (Some("Reads all."), Some("Read all"), false),
    ] {
        crate::service::update_workflow_script(
            &state,
            script,
            crate::service::WorkflowScriptEdit {
                description: description.map(str::to_owned),
                ..Default::default()
            },
            "operator_http",
            None,
        )
        .await
        .unwrap();
        crate::schedule::update_schedule(
            &state,
            schedule,
            wire::UpdateScheduleRequest {
                message: message.map(str::to_owned),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(held().await, (still, still), "{description:?}");
    }
}

/// The turn's gates read its configuration, so the limits are in it.
#[test]
fn a_turn_is_configured_no_more_freely_than_the_run_that_handed_it_on() {
    let limits = Limits::of(RunAccess {
        preset: PermissionPreset::TakesWhatItNeeds,
        refused: vec![tool("mail_send")],
        asks: vec![tool("schedule")],
        ..RunAccess::default()
    });
    let mut config = swage_config::ResolvedConfig {
        permission_preset: PermissionPreset::Unrestricted,
        dangerously_skip_permissions: true,
        ..Default::default()
    };
    let held = limits.clone().hold(&mut config).unwrap();
    assert_eq!(config.permission_preset, PermissionPreset::TakesWhatItNeeds);
    assert_eq!(held.own_preset, PermissionPreset::Unrestricted);
    assert!(!config.dangerously_skip_permissions);
    let permissions = &config.runtime.tools.permissions;
    assert!(permissions.deny.contains(&"mail_send".to_owned()));
    assert!(
        permissions
            .require_approval
            .iter()
            .any(|entry| entry.tool_name() == "schedule")
    );

    let mut config = swage_config::ResolvedConfig {
        permission_preset: PermissionPreset::Workspace,
        ..Default::default()
    };
    limits.hold(&mut config);
    assert_eq!(config.permission_preset, PermissionPreset::Workspace);
    assert!(!config.ask_before_changes);

    // A run whose changes wait hands on work whose changes wait, on the
    // account and in the settings alike.
    let mut config = swage_config::ResolvedConfig {
        permission_preset: PermissionPreset::Unrestricted,
        dangerously_skip_permissions: true,
        ..Default::default()
    };
    let held = Limits::of(RunAccess {
        preset: PermissionPreset::Unrestricted,
        asks_before_changes: true,
        ..RunAccess::default()
    })
    .hold(&mut config)
    .unwrap();
    assert!(config.ask_before_changes);
    assert!(!config.dangerously_skip_permissions);
    assert_eq!(
        held.access.standing(&folder("/srv/both")),
        Standing::MustAsk
    );

    let before = config.clone();
    assert_eq!(Limits::NONE.hold(&mut config), None);
    assert_eq!(config, before);
}

/// An agent that changes work leaves the smaller of the two; the person who
/// does makes it their own.
#[test]
fn whoever_changes_work_settles_what_it_keeps() {
    let having = |path: &str| {
        Limits::of(RunAccess {
            held: vec![folder(path), folder("/srv/both")],
            ..RunAccess::default()
        })
    };
    let after_changing = |editor: Limits, previous: Limits| {
        let stored = editor
            .after_changing(previous.stored().as_ref(), &Default::default())
            .unwrap();
        Limits::from_stored(stored.as_ref()).unwrap()
    };
    let kept = after_changing(having("/srv/made"), having("/srv/changed"));
    let account = kept.0.as_ref().unwrap();
    assert_eq!(account.standing(&folder("/srv/both")), Standing::Has);
    for one in ["/srv/made", "/srv/changed"] {
        assert_ne!(account.standing(&folder(one)), Standing::Has, "{one}");
    }
    assert_eq!(Limits::from_stored(kept.stored().as_ref()).unwrap(), kept);

    assert_eq!(
        after_changing(having("/srv/a"), Limits::NONE),
        having("/srv/a")
    );
    assert_eq!(after_changing(Limits::NONE, having("/srv/a")), Limits::NONE);
}

#[test]
fn work_whose_limits_cannot_be_read_is_not_done_without_them() {
    assert!(Limits::from_stored(Some(&json!({"preset": "whatever"}))).is_err());
    assert_eq!(Limits::from_stored(None).unwrap(), Limits::NONE);
}

/// What a conversation lists as open with nothing asked stays listed for work
/// handed to it only where the handing run could have had it that way.
#[test]
fn a_site_the_handing_run_had_to_ask_for_is_not_open_as_listed() {
    let site = |host: &str| Resource::here(ResourceItem::Site { host: host.into() });
    let listing = || {
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.browser.allow_hosts =
            vec!["Both.example".into(), "own.example".into()];
        config.sandbox.egress_hosts = config.runtime.tools.browser.allow_hosts.clone();
        config
    };
    for (preset, open) in [
        (PermissionPreset::Workspace, vec!["Both.example"]),
        (
            PermissionPreset::TakesWhatItNeeds,
            vec!["Both.example", "own.example"],
        ),
    ] {
        let mut config = listing();
        Limits::of(RunAccess {
            preset,
            held: vec![site("both.example")],
            ..RunAccess::default()
        })
        .hold(&mut config);
        assert_eq!(config.runtime.tools.browser.allow_hosts, open);
        assert_eq!(config.sandbox.egress_hosts, open);
    }
}

/// A conversation that runs commands outside the sandbox, or gives them more
/// of the network or the machine's services, does so for its own work.
#[test]
fn a_command_is_confined_as_the_handing_runs_would_be() {
    use swage_config::SandboxNetwork::{None as Shut, Open, Proxy};

    let held = |access: RunAccess, network| {
        let mut config = swage_config::ResolvedConfig {
            permission_preset: PermissionPreset::TakesWhatItNeeds,
            ..Default::default()
        };
        config.sandbox.enabled = false;
        config.sandbox.network = network;
        config.sandbox.local_sockets = vec!["/srv/engine.sock".into()];
        Limits::of(access).hold(&mut config);
        (
            config.sandbox.enabled,
            config.sandbox.network,
            config.sandbox.local_sockets.len(),
        )
    };
    let strict = |network| RunAccess {
        network,
        ..RunAccess::default()
    };
    assert_eq!(held(strict(Proxy), Open), (true, Proxy, 0));
    assert_eq!(held(strict(Open), Proxy), (true, Proxy, 0));
    assert_eq!(held(strict(Shut), Proxy), (true, Shut, 0));

    let taking = RunAccess {
        preset: PermissionPreset::TakesWhatItNeeds,
        ..RunAccess::default()
    };
    assert_eq!(held(taking, Open), (true, Open, 1));
    let unconfined = RunAccess {
        held: vec![
            Resource::here(ResourceItem::Unconfined),
            "service:/srv/engine.sock".parse().unwrap(),
        ],
        ..RunAccess::default()
    };
    assert_eq!(held(unconfined, Open), (false, Open, 1));

    // Nor does a sandbox that cannot be started let its commands out.
    for runs_degraded in [false, true] {
        let mut config = swage_config::ResolvedConfig::default();
        config.sandbox.allow_degraded_execution = true;
        Limits::of(RunAccess {
            runs_degraded,
            ..RunAccess::default()
        })
        .hold(&mut config);
        assert_eq!(config.sandbox.allow_degraded_execution, runs_degraded);
    }

    // Between two agents, the narrower of their networks.
    let both = Limits::of(strict(Proxy)).within(Limits::of(strict(Open)));
    assert_eq!(both.0.unwrap().network, Proxy);
}

/// A yes the person gave the conversation about one act of a tool, a skill
/// or a secret was for its own work. It opens nothing to work handed to it
/// unless whoever handed it on was given the same.
#[test]
fn an_answer_about_one_act_counts_only_where_the_handing_run_had_it() {
    let act = |action: &str| QuestionSubject::ToolCall {
        tool: "mail".into(),
        action: Some(action.into()),
    };
    let handed = |access: RunAccess| HandedOn {
        access,
        own_preset: PermissionPreset::Workspace,
    };
    let strict = handed(RunAccess {
        answers: vec![act("send")],
        ..RunAccess::default()
    });
    assert!(strict.leaves(&act("send")));
    assert!(!strict.leaves(&act("delete")));
    // One that is asked about nothing had it without an answer.
    let free = handed(RunAccess {
        preset: PermissionPreset::Unrestricted,
        ..RunAccess::default()
    });
    assert!(free.leaves(&act("delete")));

    let both = |theirs| {
        let limits = Limits::of(RunAccess {
            answers: vec![act("send"), act("delete")],
            ..RunAccess::default()
        });
        limits.within(Limits::of(theirs)).0.unwrap().answers
    };
    assert_eq!(both(strict.access), vec![act("send")]);
    assert_eq!(both(free.access), vec![act("send"), act("delete")]);
}

/// A remembered answer the maker had is checked anew when the person
/// starts the saved script, even when the worker itself runs freely.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_workflows_worker_is_refused_after_forget() {
    let gateway = Gateway::answering(|notes| {
        vec![
            call(
                "workflow_save",
                json!({
                    "action": "save", "name": "writer", "source": "return await agent('Write it');",
                }),
            ),
            done(),
            write(notes, "before"),
            done(),
            write(notes, "after"),
            done(),
        ]
    })
    .await;
    let answer = crate::turn::test_support::remember_for_test(
        &gateway.state,
        crate::turn::test_support::location_question(gateway.notes.path(), LocationAccess::Write),
        RememberedFor::Everywhere,
    )
    .await;
    gateway.person_writes_in(gateway.strict).await;
    let topic = gateway.storage.general_scope().await.unwrap();
    let script = gateway
        .state
        .storage
        .list_workflow_scripts(topic.id)
        .await
        .unwrap()
        .remove(0);
    crate::turn::test_support::run_saved(&gateway.state, script.id).await;
    assert!(gateway.wrote("before"));
    gateway
        .state
        .storage
        .forget_answer(answer, "operator_http", None)
        .await
        .unwrap();
    crate::turn::test_support::run_saved(&gateway.state, script.id).await;
    assert!(!gateway.wrote("after"));
    let refused = gateway.refused().await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(refused[0].1);
}

/// A linked chat's turn leaves the question with the person and finishes.
/// Hold the conversation while they answer so the gateway can restart
/// between the answer and the turn that takes it up.
async fn folder_answer_waiting() -> (Gateway, Uuid, Value) {
    let gateway = Gateway::answering(|_| vec![]).await;
    let original = json!({"path": gateway.notes.path().join("first"), "content": "written"});
    let gateway = gateway.restarted(vec![call("file_write", original.clone()), done()]);
    let state = &gateway.state;
    let session = gateway.strict;
    crate::turn::process_turn_with_existing_turn(
        state,
        session,
        None,
        "Write the notes",
        None,
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        crate::turn::TurnAttendance::Unattended,
    )
    .await
    .unwrap();
    assert!(!gateway.wrote("first"));
    let [question] = state
        .storage
        .list_all_pending()
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(
        question.subject,
        QuestionSubject::Location {
            path: gateway.notes.path().display().to_string(),
            access: LocationAccess::Write,
        }
    );
    state
        .occupy_session(session, CancellationToken::new())
        .await;
    crate::question::in_words::answer(
        state,
        session,
        None,
        "yes, just this once",
        Some(question.id),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        state
            .storage
            .list_queued_turn_inputs(session)
            .await
            .unwrap()
            .len(),
        1
    );
    state.vacate_session(session).await;
    (gateway, question.id, original)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_folder_answer_opens_the_folder_for_the_resumed_turn_only() {
    let (gateway, id, original) = folder_answer_waiting().await;
    let mut changed = original.clone();
    changed["needs"] = json!([format!("folder:{}", gateway.notes.path().display())]);
    let other = json!({"path": gateway.notes.path().join("second"), "content": "also written"});
    let gateway = gateway.restarted(vec![
        call("file_write", other),
        call("file_write", changed),
        done(),
        call("file_write", original),
        done(),
    ]);
    let session = gateway.strict;
    crate::turn_queue::drain_queue(&gateway.state, session)
        .await
        .unwrap();
    let turns = gateway.settled(session).await;
    assert!(gateway.wrote("second"), "the first call may be different");
    assert!(
        gateway.wrote("first"),
        "the original write may name its needs"
    );
    assert!(
        gateway
            .state
            .storage
            .list_all_pending()
            .await
            .unwrap()
            .is_empty()
    );
    let uses = gateway
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.entity_id == id.to_string() && event.event_kind == "answer_used")
        .collect::<Vec<_>>();
    assert_eq!(uses.len(), 1);
    assert_eq!(uses[0].metadata["turn_id"], json!(turns.last().unwrap().id));
    std::fs::remove_file(gateway.notes.path().join("first")).unwrap();
    gateway.person_writes_in(session).await;
    assert!(!gateway.wrote("first"), "a new turn needs its own yes");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_folder_answer_cannot_be_spent_while_the_resumption_is_queued() {
    let (gateway, id, _) = folder_answer_waiting().await;
    let storage = &gateway.state.storage;
    let question = storage.get_approval(id).await.unwrap().unwrap();
    let other = Uuid::new_v4();
    assert!(
        storage
            .use_answer(
                vec![gateway.strict],
                Some(other),
                None,
                question.subject,
                question.tool_name.zip(question.tool_arguments),
                vec![],
            )
            .await
            .unwrap()
            .is_none(),
        "even an identical call is other work"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_late_folder_answer_expires_even_if_the_agent_skips_the_write() {
    let (gateway, _, original) = folder_answer_waiting().await;
    let gateway = gateway.restarted(vec![done(), call("file_write", original), done()]);
    let session = gateway.strict;
    crate::turn_queue::drain_queue(&gateway.state, session)
        .await
        .unwrap();
    assert_eq!(gateway.settled(session).await.len(), 2);
    gateway.person_writes_in(session).await;
    assert!(
        !gateway.wrote("first"),
        "unused permission escaped to another turn"
    );
}
