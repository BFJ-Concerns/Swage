//! One question for one call: where the call itself waits for the person's
//! yes, the question about it says what else it needs a yes for, and that yes
//! gives it all. Each call here is made by an agent at work, and the person
//! answers as they would.

use swage_agent::approval::{ApprovalDecision, ApprovalDecisionValue, ApprovalDecisionValue::*};
use swage_agent::{AgentEvent, HostedToolResult, HostedTurn};
use swage_core::ToolCall;
use swage_storage::ApprovalRequest;
use swage_storage::model::{NewTurn, SessionQuestionDecision, TurnState};

use super::*;

/// The agent of a [`Turn`] at work, and what the person was asked.
struct Working {
    turn: Turn,
    hosted: HostedTurn,
    asked: Arc<Mutex<Vec<ApprovalRequest>>>,
}

impl Turn {
    /// Its agent at work, whose questions the person answers with `answers`,
    /// in order. Nobody attends it where the turn has no person.
    async fn at_work<A>(mut self, answers: A) -> Working
    where
        A: IntoIterator<Item = (ApprovalDecisionValue, AnswerScope), IntoIter: Send + 'static>,
    {
        let state = self.state.clone();
        let session_id = self.ctx.session_id().parse().unwrap();
        let threads = state.storage.list_by_session(session_id).await.unwrap();
        let thread = match threads.into_iter().next() {
            Some(thread) => thread,
            None => swage_storage::ThreadStore::create(
                &*state.storage,
                swage_storage::NewThread {
                    session_id,
                    agent_id: "gateway".into(),
                },
            )
            .await
            .unwrap(),
        };
        let turn = state
            .storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("work".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let mut config = AgentConfig::new("gateway").with_tool_root(
            &self.own,
            self.ctx.allowed_paths().to_vec(),
            ToolRootSource::ManagedScratch,
        );
        config.approval_prompts_enabled = self.ctx.person.is_some();
        let dispatcher = std::mem::replace(
            &mut self.dispatcher,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
        );
        let (event_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let agent = swage_agent::AgentBuilder::new()
            .config(config)
            .provider(Arc::new(MockProvider::new(Vec::new())))
            .storage(state.storage.clone())
            .tool_dispatcher(dispatcher)
            .approval_registrar(crate::turn::build_approval_registrar(
                state.approval_channels.clone(),
            ))
            .build()
            .unwrap();
        let execution = swage_agent::context::TurnExecutionContext {
            session_id,
            thread_id: thread.id,
            turn_id: turn.id,
            topic_id: None,
        };
        let hosted = HostedTurn::new(
            agent,
            execution,
            Vec::new(),
            event_tx,
            tokio_util::sync::CancellationToken::new(),
        );
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let mut answers = answers.into_iter();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let AgentEvent::ApprovalRequired { approval_id, .. } = event else {
                    continue;
                };
                let question = state.storage.get_approval(approval_id).await;
                let question = question.unwrap().unwrap();
                seen.lock().unwrap().push(question.clone());
                let (decision, scope) = answers.next().unwrap_or((Rejected, AnswerScope::Once));
                let answer = ApprovalDecision {
                    alternative: None,
                    decision,
                    scope,
                    reason: None,
                };
                crate::approval_scope::decide_approval(&state, &question, answer)
                    .await
                    .unwrap_or_else(|_| panic!("the answer is taken"));
            }
        });
        Working {
            turn: self,
            hosted,
            asked,
        }
    }
}

impl Working {
    async fn call(&self, tool: &str, arguments: Value) -> HostedToolResult {
        let call = ToolCall {
            call_id: Uuid::new_v4().to_string(),
            name: tool.into(),
            arguments,
        };
        self.hosted
            .call_tool(
                self.hosted.places().next(),
                &call,
                0,
                std::future::pending(),
            )
            .await
            .unwrap()
    }

    async fn value(&self, tool: &str, arguments: Value) -> Value {
        let output = self.call(tool, arguments).await;
        assert!(!output.is_error, "{}", output.content);
        serde_json::from_str(&output.content).unwrap()
    }

    /// What each question said, in order.
    fn asked(&self) -> Vec<String> {
        let asked = self.asked.lock().unwrap();
        asked
            .iter()
            .map(|question| question.prompt.clone())
            .collect()
    }

    async fn end(self) {
        self.turn.end().await;
    }
}

/// The person is asked about each call of `shell`.
fn asks_about_commands(config: &mut swage_config::ResolvedConfig) {
    config.runtime.tools.permissions.require_approval =
        vec![serde_json::from_value(json!("shell")).unwrap()];
}

fn writes(turn: &Turn, name: &str, needs: Value) -> Value {
    let command = format!("echo written > '{}'", turn.notes.join(name).display());
    json!({ "command": command, NEEDS: needs })
}

const ATTENDED: Option<fn() -> Result<AnswerScope, QuestionError>> =
    Some(|| Err(QuestionError::Unavailable));

/// What the folder is called in a question, which may shorten the way to it.
fn folder_name(turn: &Turn) -> String {
    let name = turn.notes.file_name().unwrap();
    name.to_str().unwrap().to_owned()
}

/// The question's first paragraph is what the person reads first.
#[track_caller]
fn assert_says(question: &str, said: &[&str]) {
    let first = question.split("\n\n").next().unwrap();
    for said in said {
        assert!(first.contains(said), "{said} is missing from: {question}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_a_command_asks_for_the_folder_it_names_too() {
    type Adjust = fn(&mut swage_config::ResolvedConfig);
    let ways: [(PermissionChoice, Adjust, bool); 4] = [
        (ASKS_BEFORE_CHANGES, |_| {}, true),
        (ASKS_BEFORE_CHANGES, |_| {}, false),
        (
            PermissionPreset::Workspace.into(),
            asks_about_commands,
            false,
        ),
        // The run has no `shell` until the person says it may.
        (
            PermissionPreset::Workspace.into(),
            |config| config.runtime.tools.permissions.allow = vec!["file_read".into()],
            false,
        ),
    ];
    for (at, (choice, adjust, attached)) in ways.into_iter().enumerate() {
        for answer in [Approved, Rejected] {
            let Some(turn) = turn_with(choice, ATTENDED, None, adjust).await else {
                return;
            };
            if attached {
                attach_notes(&turn).await;
            }
            let working = turn.at_work(vec![(answer, AnswerScope::Once)]).await;
            let needs = json!([working.turn.notes_name()]);
            let command = writes(&working.turn, "a", needs);

            let result = working.call("shell", command).await;

            let asked = working.asked();
            assert_eq!(asked.len(), 1, "way {at}: {asked:?} {}", result.content);
            let notes = folder_name(&working.turn);
            assert_says(&asked[0], &[&notes, "until it has finished this turn"]);
            let allowed = answer == Approved;
            assert_eq!(result.is_error, !allowed, "way {at}: {}", result.content);
            assert_eq!(working.turn.notes.join("a").exists(), allowed, "way {at}");
            working.end().await;
        }
    }
}

/// Whatever a command names is asked for with it, all of it in one question.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_a_command_asks_for_everything_it_names() {
    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn_with(
        PermissionPreset::Workspace,
        ATTENDED,
        None,
        asks_about_commands,
    )
    .await
    else {
        return;
    };
    turn.store_login("Mail", "a-stored-password", None, true)
        .await;
    let (listener, service, mut command) = turn.service();
    let connects = command["command"].as_str().unwrap().to_owned();
    let written = turn.notes.join("a");
    command["command"] = json!(format!(
        "{connects} && echo x > '{}' && {ASK_FOR_LOGIN} mail username",
        written.display()
    ));
    command[NEEDS] = json!([turn.notes_name(), service, "login:mail"]);
    let working = turn.at_work(vec![(Approved, AnswerScope::Once)]).await;

    let result = working.call("shell", command).await;

    let asked = working.asked();
    assert_eq!(asked.len(), 1, "{asked:?}");
    let notes = folder_name(&working.turn);
    let said = [
        notes.as_str(),
        "engine.sock",
        "the login “Mail” for this command",
    ];
    assert_says(&asked[0], &said);
    assert!(
        result.content.contains("ada@example.org"),
        "{}",
        result.content
    );
    assert!(written.exists());
    assert!(listener.accept().is_ok());
    working.end().await;
}

/// Leaving Swage's limits is one of the things that waits. The yes is for
/// that command alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_a_command_says_that_it_would_leave_the_limits() {
    let Some(turn) = turn_with(
        PermissionPreset::TakesWhatItNeeds,
        ATTENDED,
        None,
        asks_about_commands,
    )
    .await
    else {
        return;
    };
    let working = turn
        .at_work(vec![(Approved, AnswerScope::Session); 2])
        .await;
    for (name, questions) in [("a", 1), ("b", 2)] {
        let command = writes(&working.turn, name, json!(["unconfined"]));
        let result = working.call("shell", command).await;
        assert!(!result.is_error, "{}", result.content);
        assert!(working.turn.notes.join(name).exists());
        assert_eq!(working.asked().len(), questions);
    }
    // The second is not about the command, which the first allowed for the
    // conversation.
    let asked = working.asked();
    assert_says(&asked[0], &["run this command", "outside Swage’s limits"]);
    assert_says(&asked[1], &["outside Swage’s limits"]);
    assert!(!asked[1].contains("run this command"), "{asked:?}");
    working.end().await;
}

/// A file tool finds for itself that a folder is shut, and the question about
/// the change says so as well.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_about_a_file_asks_for_the_folder_it_is_in_too() {
    let reads = |config: &mut swage_config::ResolvedConfig| {
        config.runtime.tools.permissions.require_approval =
            vec![serde_json::from_value(json!("file_read")).unwrap()];
    };
    let Some(turn) = turn_with(ASKS_BEFORE_CHANGES, ATTENDED, None, |_| {}).await else {
        return;
    };
    let working = turn.at_work(vec![(Approved, AnswerScope::Once)]).await;
    let file = working.turn.notes.join("made");
    let write = json!({ "path": file, "content": "written" });
    let result = working.call("file_write", write).await;
    assert!(!result.is_error, "{}", result.content);
    assert!(file.exists());
    let asked = working.asked();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_says(&asked[0], &["write the file", "read and change"]);
    working.end().await;

    let turn = turn_with(PermissionPreset::Workspace, ATTENDED, None, reads)
        .await
        .unwrap();
    let working = turn.at_work(vec![(Approved, AnswerScope::Once)]).await;
    let file = working.turn.notes.join("kept");
    std::fs::write(&file, "what it holds").unwrap();
    let result = working.call("file_read", json!({ "path": file })).await;
    assert!(
        result.content.contains("what it holds"),
        "{}",
        result.content
    );
    assert_eq!(working.asked().len(), 1);
    working.end().await;
}

/// Where the tool needs no question any more, a folder is asked about by
/// itself, and what was opened for the turn is asked about no more.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_to_the_tool_for_longer_opens_only_what_its_question_said() {
    let Some(turn) = turn_with(
        PermissionPreset::Workspace,
        ATTENDED,
        None,
        asks_about_commands,
    )
    .await
    else {
        return;
    };
    let other = turn.notes.join("other");
    std::fs::create_dir(&other).unwrap();
    let inside = format!("folder:{}", other.display());
    let answers = vec![
        (Approved, AnswerScope::Session),
        (Rejected, AnswerScope::Once),
    ];
    let working = turn.at_work(answers).await;
    let command = |name: &str, needs: &str| writes(&working.turn, name, json!([needs]));

    let first = working.call("shell", command("other/a", &inside)).await;
    assert!(!first.is_error, "{}", first.content);
    let again = working.call("shell", command("other/b", &inside)).await;
    assert!(!again.is_error, "{}", again.content);
    assert_eq!(working.asked().len(), 1);

    let wider = working.turn.notes_name();
    let refused = working.call("shell", command("c", &wider)).await;
    assert!(refused.is_error, "{}", refused.content);
    assert_eq!(working.asked().len(), 2);
    assert!(!working.turn.notes.join("c").exists());
    working.end().await;
}

/// Work nobody attends leaves the one question, and the yes to it lets the
/// call run when it is made again, however long it was given for.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_left_with_the_person_is_one_and_so_is_its_yes() {
    for scope in [AnswerScope::Once, AnswerScope::Session] {
        let Some(turn) =
            turn_with(PermissionPreset::Workspace, None, None, asks_about_commands).await
        else {
            return;
        };
        let state = turn.state.clone();
        let session_id: Uuid = turn.ctx.session_id().parse().unwrap();
        let command = writes(&turn, "a", json!([turn.notes_name()]));
        let working = turn.at_work(vec![]).await;
        let waits = working.call("shell", command.clone()).await;
        assert!(waits.is_error, "{}", waits.content);

        let left = async || {
            state
                .storage
                .list_pending_by_session(session_id)
                .await
                .unwrap()
        };
        let questions = left().await;
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert_says(&questions[0].prompt, &[&folder_name(&working.turn)]);
        let remember = crate::question::answers_to_remember(
            &state,
            &questions[0],
            &questions[0].subject,
            scope,
        )
        .await
        .unwrap_or_else(|_| panic!("it can be kept"));
        let yes = SessionQuestionDecision::Allow {
            alternative: None,
            scope,
            remember,
            reason: None,
        };
        let decided = state
            .storage
            .decide_session_question(session_id, questions[0].id, yes);
        decided.await.unwrap();

        let result = working.call("shell", command.clone()).await;
        assert!(!result.is_error, "{scope:?}: {}", result.content);
        assert!(working.turn.notes.join("a").exists());
        assert!(left().await.is_empty(), "{scope:?}");
        working.end().await;
    }
}

/// What was opened beside the call waits again once the person lists it,
/// though the work has not taken up their yes yet.
#[tokio::test(flavor = "multi_thread")]
async fn listing_what_a_left_question_said_ends_its_yes() {
    let Some(turn) = turn_with(PermissionPreset::Workspace, None, None, asks_about_commands).await
    else {
        return;
    };
    let state = turn.state.clone();
    let session_id: Uuid = turn.ctx.session_id().parse().unwrap();
    let name = turn.notes_name();
    let command = writes(&turn, "a", json!([name]));
    let working = turn.at_work(vec![]).await;
    working.call("shell", command.clone()).await;
    let left = state.storage.list_pending_by_session(session_id).await;
    let yes = SessionQuestionDecision::Allow {
        alternative: None,
        scope: AnswerScope::Once,
        remember: Vec::new(),
        reason: None,
    };
    let question = left.unwrap().remove(0);
    let decided = state
        .storage
        .decide_session_question(session_id, question.id, yes);
    decided.await.unwrap();

    super::listed::put_on_the_list(&state, &name).await;

    let result = working.call("shell", command).await;
    assert!(result.is_error, "{}", result.content);
    assert!(!working.turn.notes.join("a").exists());
    working.end().await;
}

fn reviewed_writes() -> [(&'static str, swage_config::ResolvedConfig, bool); 8] {
    use crate::turn::{
        apply_agent_definition, apply_dispatch_bound, apply_task_definition,
        apply_workflow_call_tools,
    };

    let tools = ["file_read".into(), "file_write".into()].into();
    let mut reviewed = sandboxed_turn_config();
    reviewed.runtime.tools.permissions.allow = vec!["*".into()];
    reviewed.runtime.tools.permissions.require_approval =
        vec![swage_config::RequireApprovalEntry::Simple(
            "file_write".into(),
        )];
    let mut narrow = sandboxed_turn_config();
    narrow.runtime.tools.permissions.allow = vec!["file_read".into()];
    let agent = |allow: &[&str]| {
        let definition = serde_json::from_value(json!({
            "id":"scribe", "display_name":"Scribe", "description":"", "instructions":"",
            "tool_permissions":{"allow":allow,"deny":[],"bundles":{}}
        }))
        .unwrap();
        apply_agent_definition(reviewed.clone(), &definition, &reviewed, &tools)
    };
    let task = |allow: &[&str], approvals: &[&str]| {
        serde_json::from_value(json!({
            "id":"edit", "instructions":"", "created_at":chrono::Utc::now(), "updated_at":chrono::Utc::now(),
            "tool_permissions":{"allow":allow,"deny":[],"bundles":{},"require_approval":approvals}
        })).unwrap()
    };
    [
        ("wildcard agent", agent(&["*"]), true),
        ("limited agent", agent(&["file_read"]), false),
        ("empty agent", agent(&[]), false),
        (
            "task narrows",
            apply_task_definition(reviewed.clone(), &task(&["file_read"], &[]), &tools).unwrap(),
            false,
        ),
        (
            "task reviews",
            apply_task_definition(narrow.clone(), &task(&["*"], &["file_write"]), &tools).unwrap(),
            false,
        ),
        (
            "worker reviews",
            apply_dispatch_bound(reviewed.clone(), &narrow, &tools),
            false,
        ),
        (
            "sender reviews",
            apply_dispatch_bound(narrow.clone(), &reviewed, &tools),
            false,
        ),
        (
            "workflow narrows",
            apply_workflow_call_tools(reviewed.clone(), Some(&[]), &tools),
            false,
        ),
    ]
}

/// A tool may be absent from the opening and still be named by a call.
/// Neither side of a handover can drop the other's review by narrowing it.
#[tokio::test(flavor = "multi_thread")]
async fn narrowing_the_starting_tools_keeps_each_review() {
    use PermissionPreset::{TakesWhatItNeeds, Unrestricted, UnrestrictedButAsks, Workspace};
    let cases = reviewed_writes();
    for (preset, skip) in [
        (TakesWhatItNeeds, false),
        (UnrestrictedButAsks, false),
        (Workspace, false),
        (Unrestricted, false),
        (TakesWhatItNeeds, true),
    ] {
        for (source, resolved, offered) in &cases {
            let adjust = |config: &mut swage_config::ResolvedConfig| {
                config.dangerously_skip_permissions = skip;
                config
                    .runtime
                    .tools
                    .permissions
                    .clone_from(&resolved.runtime.tools.permissions);
            };
            let Some(turn) = turn_with(preset, ATTENDED, None, adjust).await else {
                return;
            };
            let case = format!("{source}, {preset:?}, skip={skip}");
            assert_eq!(
                turn.dispatcher.offered_tools().contains("file_write"),
                *offered,
                "{case}"
            );
            let working = turn
                .at_work(vec![
                    (Approved, AnswerScope::Once),
                    (Rejected, AnswerScope::Once),
                ])
                .await;
            let reviews = !skip && preset != Unrestricted;
            for (name, writes) in [("first", true), ("second", !reviews)] {
                let file = working.turn.own.join(name);
                let result = working
                    .call("file_write", json!({"path":file,"content":"saved"}))
                    .await;
                assert_eq!(file.exists(), writes, "{case} {name}: {}", result.content);
                assert_eq!(
                    result.is_error, !writes,
                    "{case} {name}: {}",
                    result.content
                );
            }
            assert_eq!(working.asked().len(), if reviews { 2 } else { 0 }, "{case}");
            working.end().await;
        }
    }
}

/// A command can ask for a tool the agent plans to use afterwards. The
/// permission is for that tool, even though the command raised the question.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_asking_for_another_tool_names_the_tool_it_would_get() {
    for (tool, answer, scope) in [
        ("file_write", Approved, AnswerScope::Once),
        ("mail", Approved, AnswerScope::Session),
        ("file_write", Rejected, AnswerScope::Once),
    ] {
        let Some(turn) = turn_with(PermissionPreset::Workspace, ATTENDED, None, |config| {
            config.runtime.tools.permissions.allow = vec!["shell".into()];
            config.runtime.tools.permissions.require_approval.clear();
        })
        .await
        else {
            return;
        };
        let working = turn.at_work(vec![(answer, scope)]).await;
        let result = working
            .call(
                "shell",
                json!({
                    "command": "echo ready", NEEDS: [format!("tool:{tool}")]
                }),
            )
            .await;
        let allowed = answer == Approved;
        assert_eq!(result.is_error, !allowed, "{}", result.content);
        let questions = working.asked();
        assert_eq!(questions.len(), 1, "{questions:?}");
        let question = &questions[0];
        assert_says(question, &[tool]);
        assert!(!question.contains("run this command"), "{question}");
        assert!(question.contains("turn"), "{question}");
        if allowed {
            let file = working.turn.own.join("later");
            for _ in 0..2 {
                let arguments = if tool == "file_write" {
                    json!({"path":file,"content":"written"})
                } else {
                    json!({})
                };
                let result = working.call(tool, arguments).await;
                assert!(!result.is_error, "{}", result.content);
            }
            assert_eq!(working.asked().len(), 1);
            assert_eq!(file.exists(), tool == "file_write");
        }
        let kept = working
            .turn
            .state
            .storage
            .every_remembered_answer()
            .await
            .unwrap();
        if scope.is_once() {
            assert!(kept.is_empty());
        } else {
            assert_eq!(kept.len(), 1);
            assert_eq!(
                kept[0].answer.subject,
                QuestionSubject::for_resource(&tool_named(tool))
            );
        }
        working.end().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_left_about_another_tool_only_names_the_command_when_it_too_waits() {
    for command_waits in [false, true] {
        let Some(turn) = turn_with(PermissionPreset::Workspace, None, None, |config| {
            config.runtime.tools.permissions.allow = vec!["shell".into()];
            config.runtime.tools.permissions.require_approval.clear();
            if command_waits {
                asks_about_commands(config);
            }
        })
        .await
        else {
            return;
        };
        let working = turn.at_work(Vec::new()).await;
        let result = working
            .call(
                "shell",
                json!({
                    "command": "echo ready", NEEDS: ["tool:file_write"]
                }),
            )
            .await;
        assert!(result.is_error, "{}", result.content);
        let [question] = working
            .turn
            .state
            .storage
            .list_all_pending()
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(question.tool_name.as_deref(), Some("shell"));
        assert_says(&question.prompt, &["file_write"]);
        assert_eq!(
            question.prompt.contains("echo ready"),
            command_waits,
            "{}",
            question.prompt
        );
        working.end().await;
    }
}

fn a_task(instructions: &str, tools: &[&str]) -> Value {
    json!({
        "action": "upsert", "id": "review", "instructions": instructions,
        "tool_permissions": {
            "allow": tools, "deny": [], "bundles": {}, "require_approval": [],
        },
    })
}

/// A call that is asked about as a change, and that also changes what a task
/// or an agent may do, is asked about once, and the question says what the
/// tools would be.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_a_tasks_or_an_agents_tools_asks_once() {
    let asks_about_definitions = |config: &mut swage_config::ResolvedConfig| {
        config.runtime.tools.permissions.require_approval = ["task_definition", "agent_definition"]
            .map(|tool| serde_json::from_value(json!(tool)).unwrap())
            .to_vec();
    };
    type Adjust = fn(&mut swage_config::ResolvedConfig);
    let ways: [(PermissionChoice, Adjust); 2] = [
        (ASKS_BEFORE_CHANGES, |_| {}),
        (PermissionPreset::Workspace.into(), asks_about_definitions),
    ];
    for (choice, adjust) in ways {
        let heron = json!({
            "action": "create", "id": "heron", "display_name": "Heron",
            "description": "Watches the pond.", "instructions": "Watch the pond.",
            "tool_permissions": {"allow": ["file_read"], "deny": [], "bundles": {}},
        });
        let calls = [
            (
                "task_definition",
                a_task("Review it.", &["file_read"]),
                None,
            ),
            (
                "task_definition",
                a_task("Review it.", &["mail"]),
                Some("mail"),
            ),
            ("task_definition", a_task("Review it all.", &["mail"]), None),
            ("agent_definition", heron, None),
            (
                "agent_definition",
                json!({
                    "action": "update", "id": "heron",
                    "tool_permissions": {"allow": ["mail"], "deny": [], "bundles": {}},
                }),
                Some("mail"),
            ),
            (
                "agent_definition",
                json!({"action": "delete", "id": "heron"}),
                Some("every tool"),
            ),
        ];
        let Some(turn) = turn_with(choice, ATTENDED, None, adjust).await else {
            return;
        };
        let answers = vec![(Approved, AnswerScope::Once); calls.len()];
        let working = turn.at_work(answers).await;
        for (at, (tool, call, tools)) in calls.into_iter().enumerate() {
            let result = working.call(tool, call).await;
            assert!(!result.is_error, "{at}: {}", result.content);
            let asked = working.asked();
            assert_eq!(asked.len(), at + 1, "{asked:?}");
            if let Some(tools) = tools {
                assert!(asked[at].contains(tools), "{}", asked[at]);
            }
        }
        working.end().await;
    }
}

/// The no to that one question leaves the tools as they were.
#[tokio::test(flavor = "multi_thread")]
async fn a_no_to_the_one_question_changes_no_tools() {
    let Some(turn) = turn_with(ASKS_BEFORE_CHANGES, ATTENDED, None, |_| {}).await else {
        return;
    };
    let working = turn
        .at_work(vec![
            (Approved, AnswerScope::Once),
            (Rejected, AnswerScope::Once),
        ])
        .await;
    let made = a_task("Review it.", &["file_read"]);
    working.call("task_definition", made.clone()).await;
    let result = working
        .call("task_definition", a_task("Review it.", &["mail"]))
        .await;
    assert!(result.is_error, "{}", result.content);
    let storage = working.turn.state.storage.clone();
    let kept = storage.get_task_definition("review").await.unwrap();
    assert_eq!(
        kept.unwrap().tool_permissions.unwrap(),
        made["tool_permissions"]
    );
    assert_eq!(working.asked().len(), 2);
    working.end().await;
}

/// A yes is for the tools the question named. Where somebody else's change
/// has the call come to other tools by the time it runs, the person is asked
/// about those.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_is_for_the_tools_its_question_named() {
    let heron = |topic_id, tools: &str| swage_storage::NewAgentDefinition {
        id: "heron".into(),
        topic_id,
        display_name: "Heron".into(),
        description: "Watches the pond".into(),
        instructions: "Watch the pond.".into(),
        model_id: None,
        tool_permissions: Some(json!({ "allow": [tools] })),
        skills: Vec::new(),
        output_schema: None,
        output_max_retries: None,
        light_work: false,
    };
    let Some(turn) = turn_with(ASKS_BEFORE_CHANGES, ATTENDED, None, |_| {}).await else {
        return;
    };
    let state = turn.state.clone();
    let topic = state.topic_store.general_scope().await.unwrap().id;
    for definition in [heron(None, "mail"), heron(Some(topic), "file_read")] {
        state
            .storage
            .upsert_agent_definition(definition)
            .await
            .unwrap();
    }
    let changed = state.clone();
    let answers = [Some("shell"), None].into_iter().map(move |tools| {
        // While the first question waits, the agent's other definition
        // changes.
        if let Some(tools) = tools {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(changed.storage.upsert_agent_definition(heron(None, tools)))
            })
            .unwrap();
        }
        (Approved, AnswerScope::Once)
    });
    let working = turn.at_work(answers).await;
    let delete = json!({"action": "delete", "id": "heron", "scope": "topic"});
    let result = working.call("agent_definition", delete).await;
    assert!(!result.is_error, "{}", result.content);
    let asked = working.asked();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert!(asked[0].contains("mail"), "{}", asked[0]);
    assert!(asked[1].contains("shell"), "{}", asked[1]);
    working.end().await;
}

/// Same fresh-yes behaviour for an agent `update` and a task `upsert`:
/// when another edit lands while the first question waits, the person is asked
/// again against the new stored record and approving that second question
/// completes the write; a further change after the second yes is still refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_fresh_yes_completes_agent_update_and_task_upsert_unless_changed_again() {
    use swage_storage::{NewAgentDefinition, NewTaskDefinition};

    let Some(turn) = turn_with(ASKS_BEFORE_CHANGES, ATTENDED, None, |_| {}).await else {
        return;
    };
    let state = turn.state.clone();

    let finch = |instructions: &str, tools: &str| NewAgentDefinition {
        id: "finch".into(),
        topic_id: None,
        display_name: "Finch".into(),
        description: "Reads notes.".into(),
        instructions: instructions.into(),
        model_id: None,
        tool_permissions: Some(json!({ "allow": [tools], "deny": [], "bundles": {} })),
        skills: Vec::new(),
        output_schema: None,
        output_max_retries: None,
        light_work: false,
    };
    state
        .storage
        .upsert_agent_definition(finch("Original instructions.", "file_read"))
        .await
        .unwrap();

    // 1. Agent update: stored definition changes while Question 1 waits;
    //    approving Question 2 completes the update.
    let changed = state.clone();
    let answers = [Some(("Changed mid-wait.", "mail")), None]
        .into_iter()
        .map(move |edit| {
            if let Some((instr, tools)) = edit {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(changed.storage.upsert_agent_definition(finch(instr, tools)))
                })
                .unwrap();
            }
            (Approved, AnswerScope::Once)
        });
    let working = turn.at_work(answers).await;
    let update = json!({
        "action": "update",
        "id": "finch",
        "scope": "global",
        "tool_permissions": { "allow": ["shell"], "deny": [], "bundles": {} },
    });
    let result = working.call("agent_definition", update.clone()).await;
    assert!(!result.is_error, "{}", result.content);
    let asked = working.asked();
    assert_eq!(asked.len(), 2, "{asked:?}");
    let stored = state
        .storage
        .list_agent_definitions(None)
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.id == "finch")
        .unwrap();
    assert_eq!(stored.instructions, "Changed mid-wait.");
    assert_eq!(
        stored.tool_permissions,
        Some(json!({ "allow": ["shell"], "deny": [], "bundles": {} }))
    );
    working.end().await;

    // 2. Agent update: a further change after Question 2 is still refused.
    let Some(turn2) = turn_with(ASKS_BEFORE_CHANGES, ATTENDED, None, |_| {}).await else {
        return;
    };
    let state2 = turn2.state.clone();
    state2
        .storage
        .upsert_agent_definition(finch("Before Q1.", "file_read"))
        .await
        .unwrap();
    let changed2 = state2.clone();
    let answers2 = [
        Some(("After Q1.", "mail")),
        Some(("After Q2.", "web_search")),
    ]
    .into_iter()
    .map(move |edit| {
        if let Some((instr, tools)) = edit {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(
                    changed2
                        .storage
                        .upsert_agent_definition(finch(instr, tools)),
                )
            })
            .unwrap();
        }
        (Approved, AnswerScope::Once)
    });
    let working2 = turn2.at_work(answers2).await;
    let refused = working2.call("agent_definition", update).await;
    assert!(
        refused.is_error,
        "change after Q2 must be refused: {}",
        refused.content
    );
    assert!(
        refused.content.contains("saved meanwhile"),
        "{}",
        refused.content
    );
    let stored2 = state2
        .storage
        .list_agent_definitions(None)
        .await
        .unwrap()
        .into_iter()
        .find(|d| d.id == "finch")
        .unwrap();
    assert_eq!(stored2.instructions, "After Q2.");
    working2.end().await;

    // 3. Task upsert: stored task changes while Question 1 waits;
    //    approving Question 2 completes the upsert.
    let Some(turn3) = turn_with(ASKS_BEFORE_CHANGES, ATTENDED, None, |_| {}).await else {
        return;
    };
    let state3 = turn3.state.clone();
    let audit = |model: Option<&str>, tools: &str| NewTaskDefinition {
        id: "audit".into(),
        instructions: "Audit notes.".into(),
        model_id: model.map(str::to_owned),
        tool_permissions: Some(json!({
            "allow": [tools], "deny": [], "bundles": {}, "require_approval": []
        })),
        output_schema: None,
        output_max_retries: None,
    };
    state3
        .storage
        .upsert_task_definition(audit(None, "file_read"))
        .await
        .unwrap();
    let changed3 = state3.clone();
    let answers3 = [Some((Some("local:first"), "mail")), None]
        .into_iter()
        .map(move |edit| {
            if let Some((model, tools)) = edit {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current()
                        .block_on(changed3.storage.upsert_task_definition(audit(model, tools)))
                })
                .unwrap();
            }
            (Approved, AnswerScope::Once)
        });
    let working3 = turn3.at_work(answers3).await;
    let upsert = json!({
        "action": "upsert",
        "id": "audit",
        "instructions": "New audit.",
        "tool_permissions": {
            "allow": ["shell"], "deny": [], "bundles": {}, "require_approval": []
        },
    });
    let result3 = working3.call("task_definition", upsert.clone()).await;
    assert!(!result3.is_error, "{}", result3.content);
    let asked3 = working3.asked();
    assert_eq!(asked3.len(), 2, "{asked3:?}");
    assert!(
        asked3[1].contains("Model: cleared"),
        "second question should reflect the newly stored model being cleared: {}",
        asked3[1]
    );
    let stored_task = state3
        .storage
        .get_task_definition("audit")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_task.instructions, "New audit.");
    working3.end().await;

    // 4. Task upsert: a further change after Question 2 is still refused.
    let Some(turn4) = turn_with(ASKS_BEFORE_CHANGES, ATTENDED, None, |_| {}).await else {
        return;
    };
    let state4 = turn4.state.clone();
    state4
        .storage
        .upsert_task_definition(audit(None, "file_read"))
        .await
        .unwrap();
    let changed4 = state4.clone();
    let answers4 = [
        Some((Some("local:first"), "mail")),
        Some((Some("local:second"), "web_search")),
    ]
    .into_iter()
    .map(move |edit| {
        if let Some((model, tools)) = edit {
            tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current()
                    .block_on(changed4.storage.upsert_task_definition(audit(model, tools)))
            })
            .unwrap();
        }
        (Approved, AnswerScope::Once)
    });
    let working4 = turn4.at_work(answers4).await;
    let refused4 = working4.call("task_definition", upsert).await;
    assert!(
        refused4.is_error,
        "task change after Q2 must be refused: {}",
        refused4.content
    );
    assert!(
        refused4.content.contains("saved meanwhile"),
        "{}",
        refused4.content
    );
    working4.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn impossible_needs_alongside_a_reviewed_tool_are_refused_without_asking() {
    let Some(turn) = turn_with(PermissionPreset::Workspace, ATTENDED, None, |config| {
        asks_about_commands(config);
        config.runtime.tools.permissions.deny = vec!["file_write".into()];
    })
    .await
    else {
        return;
    };
    let working = turn.at_work(vec![(Approved, AnswerScope::Once)]).await;
    // Naming a denied tool or an unreadable resource alongside a reviewed tool
    // must be refused before asking the person to approve a call that cannot run.
    let denied = working
        .call(
            "shell",
            json!({ "command": "echo hi", NEEDS: ["tool:file_write"] }),
        )
        .await;
    assert!(denied.is_error, "{}", denied.content);
    assert!(
        working.asked().is_empty(),
        "must not ask when a named need cannot be had: {:?}",
        working.asked()
    );

    let invalid = working
        .call(
            "shell",
            json!({ "command": "echo hi", NEEDS: ["not-a-valid-resource"] }),
        )
        .await;
    assert!(invalid.is_error, "{}", invalid.content);
    assert!(
        working.asked().is_empty(),
        "must not ask when needs cannot be parsed: {:?}",
        working.asked()
    );
    working.end().await;
}

/// When approval is triggered by `have_tool` (`reviewed == false`, e.g. an
/// ungranted tool under Workspace without command review) or
/// `have_granted_tool` (`reviewed == false`, a granted tool added to the ask
/// list mid-turn), impossible or malformed `needs` must still be refused
/// without asking the person.
#[tokio::test(flavor = "multi_thread")]
async fn impossible_needs_alongside_an_unreviewed_tool_asking_for_itself_are_refused_without_asking()
 {
    // 1. `have_tool` with `reviewed == false`: ungranted `shell` under Workspace
    //    with command review off asks for itself; denied/malformed `needs` must
    //    be refused before asking.
    let Some(turn) = turn_with(PermissionPreset::Workspace, ATTENDED, None, |config| {
        config.runtime.tools.permissions.allow.clear();
        config.runtime.tools.permissions.require_approval.clear();
        config.runtime.tools.permissions.deny = vec!["file_write".into()];
    })
    .await
    else {
        return;
    };
    let working = turn.at_work(vec![(Approved, AnswerScope::Once)]).await;
    for needs in [json!(["tool:file_write"]), json!(["not-a-valid-resource"])] {
        let result = working
            .call("shell", json!({ "command": "echo hi", NEEDS: needs }))
            .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            working.asked().is_empty(),
            "have_tool(!reviewed) must not ask when needs cannot be had: {:?}",
            working.asked()
        );
    }
    // Without bad `needs`, the same unreviewed ungranted tool does ask.
    let valid = working.call("shell", json!({ "command": "echo hi" })).await;
    assert!(!valid.is_error, "{}", valid.content);
    assert_eq!(working.asked().len(), 1);
    working.end().await;

    // 2. `have_granted_tool` with `reviewed == false`: `shell` was granted at
    //    turn start with command review off, then added to `require_approval`
    //    mid-turn so `granted_tool_waits` asks for it.
    let Some(turn) = turn_with(PermissionPreset::Workspace, ATTENDED, None, |config| {
        config.runtime.tools.permissions.allow = vec!["shell".into()];
        config.runtime.tools.permissions.require_approval.clear();
        config.runtime.tools.permissions.deny = vec!["file_write".into()];
    })
    .await
    else {
        return;
    };
    let working = turn.at_work(vec![(Approved, AnswerScope::Once)]).await;
    let change: swage_protocol::client::security_settings::SaveSecuritySettingsRequest =
        serde_json::from_value(json!({ "require_approval": ["shell"] })).unwrap();
    crate::security_settings::save_security_settings(
        &working.turn.state,
        swage_protocol::client::security_settings::SettingsScope::Install,
        change,
        crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
    )
    .await
    .unwrap();
    for needs in [json!(["tool:file_write"]), json!(["not-a-valid-resource"])] {
        let result = working
            .call("shell", json!({ "command": "echo hi", NEEDS: needs }))
            .await;
        assert!(result.is_error, "{}", result.content);
        assert!(
            working.asked().is_empty(),
            "have_granted_tool(!reviewed) must not ask when needs cannot be had: {:?}",
            working.asked()
        );
    }
    // Without bad `needs`, the same unreviewed granted tool does ask.
    let valid = working.call("shell", json!({ "command": "echo hi" })).await;
    assert!(!valid.is_error, "{}", valid.content);
    assert_eq!(working.asked().len(), 1);
    working.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn installed_program_folder_question_warns_about_private_places_inside_it() {
    let Some(turn) = turn_with(PermissionPreset::Workspace, ATTENDED, None, |_| {}).await else {
        return;
    };
    let data_root_parent = turn
        .state
        .config_root
        .parent()
        .expect("config_root has a parent")
        .to_path_buf();
    let working = turn.at_work(Vec::new()).await;
    let reach = working
        .turn
        .reach
        .as_ref()
        .expect("sandboxed turn has granted reach");
    let action = crate::turn::access::program::ProgramAction::new(
        &working.hosted,
        reach.as_ref(),
        "shell",
        "call-1",
        json!({"command": "ls"}),
        &tokio_util::sync::CancellationToken::new(),
        &swage_tool::admission::Admission::default(),
    )
    .expect("shell is registered");
    let folder = Resource::folder(data_root_parent.to_string_lossy(), LocationAccess::Read);
    action.tell(&[folder]).await.unwrap().unwrap();
    let waiting = reach
        .access()
        .waiting_among(
            &[Resource::folder(
                data_root_parent.to_string_lossy(),
                LocationAccess::Read,
            )],
            NamingCall {
                tool: working
                    .hosted
                    .dispatcher()
                    .unwrap()
                    .registry()
                    .get("shell")
                    .unwrap()
                    .as_ref(),
                arguments: &json!({"command": "ls"}),
                ctx: &working.hosted.action_context("call-1"),
                here: true,
            },
        )
        .await
        .expect("folder waits for yes");
    assert_eq!(waiting.len(), 1);
    let note = waiting[0].note.as_deref().unwrap_or("");
    assert!(
        note.contains("Swage's own data root"),
        "expected private place warning for installed program action, got: {note:?}"
    );
    working.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn listed_tool_question_says_allow_once_is_for_one_call_only() {
    let Some(turn) = turn_with(PermissionPreset::Workspace, ATTENDED, None, |config| {
        config.runtime.tools.permissions.allow = vec!["shell".into()];
        config.runtime.tools.permissions.require_approval =
            vec![serde_json::from_value(json!("file_write")).unwrap()];
    })
    .await
    else {
        return;
    };
    let working = turn.at_work(vec![(Rejected, AnswerScope::Once)]).await;
    let _ = working
        .call(
            "shell",
            json!({ "command": "echo hi", NEEDS: ["tool:file_write"] }),
        )
        .await;
    let questions = working.asked();
    assert_eq!(questions.len(), 1, "{questions:?}");
    assert!(
        questions[0].contains("one call only"),
        "expected listed tool prompt to say one call only, got: {}",
        questions[0]
    );
    working.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn listing_surface_during_a_turn_keeps_a_remembered_yes_to_one_action() {
    let Some(turn) = turn_with(
        PermissionPreset::TakesWhatItNeeds,
        ATTENDED,
        None,
        |config| {
            config.runtime.tools.permissions.allow = vec!["surface".into()];
        },
    )
    .await
    else {
        return;
    };
    let working = turn
        .at_work([
            (Approved, AnswerScope::Session),
            (Rejected, AnswerScope::Once),
        ])
        .await;
    listed::save(&working.turn.state, json!({"require_approval":["surface"]})).await;
    for _ in 0..2 {
        let result = working.call("surface_read", json!({})).await;
        assert!(!result.is_error, "{}", result.content);
    }
    let result = working
        .call("surface_write", json!({"action":"create","title":"Plan"}))
        .await;
    assert!(result.is_error, "{}", result.content);
    let asked: Vec<_> = working
        .asked
        .lock()
        .unwrap()
        .iter()
        .map(|q| q.subject.clone())
        .collect();
    assert_eq!(
        asked,
        ["list_surfaces", "create_surface"].map(|action| QuestionSubject::ToolCall {
            tool: "surface".into(),
            action: Some(action.into())
        })
    );
    working.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_sees_the_workflow_answers_its_session_can_give() {
    let Some(turn) = turn_with(PermissionPreset::TakesWhatItNeeds, None, None, |config| {
        config.runtime.tools.permissions.allow = [
            "program",
            "workflow_run",
            "workflow_run_status",
            "workflow_hold",
        ]
        .map(String::from)
        .into();
    })
    .await
    else {
        return;
    };
    let working = turn.at_work([]).await;
    let source = r#"await hold({content:"Publish?",verdicts:["yes","no"]});"#;
    let run = working
        .value("workflow_run", json!({"source":source,"wait":true}))
        .await;
    assert_eq!(run["questions"][0]["may_answer"], "yourself", "{run}");
    for python in [false, true] {
        let read = working
            .value(
                "program",
                json!({"python":python,"tool":"workflow_inspect","args":{"run_id":run["id"]}}),
            )
            .await;
        assert_eq!(
            read["runs"][0]["questions"][0]["may_answer"], "yourself",
            "{read}"
        );
    }
    working.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_gets_full_surface_changes_without_closed_notes() {
    let Some(turn) = turn_with(PermissionPreset::TakesWhatItNeeds, None, None, |config| {
        config.runtime.tools.permissions.allow =
            ["program", "surface_write"].map(String::from).into();
    })
    .await
    else {
        return;
    };
    let working = turn.at_work([]).await;
    let call = async |args: Value| {
        working
            .value("program", json!({"tool":"surface_write","args":args}))
            .await
    };
    let created = call(json!({"action":"create","title":"Plan"})).await;
    let page = &created["id"];
    let added = call(json!({"action":"append","surface_id":page,"source":"Draft"})).await;
    assert_eq!(added["module"]["source"], "Draft");
    let module = &added["module"]["id"];
    let note =
        call(json!({"action":"add_note","surface_id":page,"module_id":module,"note":"Settled"}))
            .await;
    call(json!({"action":"resolve_note","surface_id":page,"note_id":note["id"]})).await;
    let changed = call(json!({"action":"rename","surface_id":page,"title":"Changed"})).await;
    assert_eq!(changed["modules"][0]["source"], "Draft");
    assert_eq!(changed["modules"][0]["annotations"], json!([]));
    working.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn listing_a_workflow_read_during_the_turn_withholds_it_from_the_start() {
    let Some(turn) = turn_with(PermissionPreset::TakesWhatItNeeds, None, None, |config| {
        config.runtime.tools.permissions.allow = ["workflow_run", "workflow_run_status"]
            .map(String::from)
            .into();
    })
    .await
    else {
        return;
    };
    let working = turn.at_work([]).await;
    listed::save(
        &working.turn.state,
        json!({"require_approval":["workflow_run_status"]}),
    )
    .await;
    let source = r#"await hold({content:"Sensitive question",verdicts:["yes","no"]});"#;
    let run = working
        .value("workflow_run", json!({"source":source,"wait":true}))
        .await;
    assert_eq!(run["state"], "parked", "{run}");
    assert!(run.get("questions").is_none(), "{run}");
    working.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn joined_reader_keeps_the_next_page_but_asks_again_after_one_yes() {
    let Some(turn) = turn_with(
        PermissionPreset::TakesWhatItNeeds,
        ATTENDED,
        None,
        |config| {
            config.runtime.tools.permissions.allow = vec!["material_read".into()];
            config.runtime.tools.permissions.require_approval =
                vec![serde_json::from_value(json!("docs_read")).unwrap()];
        },
    )
    .await
    else {
        return;
    };
    let working = turn
        .at_work([(Approved, AnswerScope::Once), (Rejected, AnswerScope::Once)])
        .await;
    let first = working
        .call(
            "reference_read",
            json!({"reference":"first-session","max_output_bytes":32}),
        )
        .await;
    assert!(!first.is_error, "{}", first.content);
    // The answer about the call precedes the result.
    let first: Value = first
        .content
        .lines()
        .find_map(|line| serde_json::from_str(line).ok())
        .unwrap_or_else(|| panic!("{}", first.content));
    let next = &first["follow_up"];
    assert_eq!(next["tool"], "reference_read", "{first}");
    assert_eq!(next["arguments"]["offset_bytes"], 32);
    let refused = working
        .call("reference_read", next["arguments"].clone())
        .await;
    assert!(refused.is_error);
    assert_eq!(working.asked().len(), 2);
    working.end().await;
}
