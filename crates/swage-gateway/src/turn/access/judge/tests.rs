use super::*;
use swage_protocol::client::permission::PermissionPreset;

fn request(session_id: Uuid) -> JudgeRequest {
    JudgeRequest {
        session_id,
        turn_id: Uuid::new_v4(),
        agent_id: "agent".into(),
        tool_name: "egress".into(),
        arguments: serde_json::json!({"host": "news.example.org", "port": 443}),
        justification: None,
        task: None,
        reach: RequestedReach::NetworkHost {
            host: "news.example.org".into(),
            port: 443,
        },
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_draws_its_judge_once_and_only_an_enabled_choice_can_answer() {
    use swage_config::model::ExperimentLocationConfig;
    for enabled in [true, false] {
        let (state, session) = crate::test_support::sqlite_state_with_session().await;
        crate::fixtures::install_judge(
            &state,
            r#"{decision: "refuse", confident: true, reason: "no extra sites"}"#,
        )
        .await;
        let turn = || {
            let mut access = TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
            access.config.experimentation.locations.insert(
                "slot.judge".into(),
                ExperimentLocationConfig {
                    enabled,
                    forced_variant: Some("allow-news".into()),
                },
            );
            access
        };
        let earlier = turn();
        crate::fixtures::install_judge_plugin(
            &state,
            "allow-news",
            r#"{decision: "allow", confident: true, reason: "news requested"}"#,
            true,
        )
        .await;
        let access = turn();
        let site = request(session);
        let first = access.judge(site.clone()).await;
        let (verdict, name, reason) = if enabled {
            (JudgeVerdict::Allowed, "allow-news", "forced")
        } else {
            (JudgeVerdict::Refused, "request-review", "disabled")
        };
        assert_eq!(first.verdict, verdict, "{first:?}");
        assert_eq!(first.judge.as_deref(), Some(name));
        assert_eq!(turn().judge(request(session)).await.verdict, verdict);
        let draws = state
            .storage
            .list_audit_events_by_session(session)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| {
                event.event_kind == "variant_selected" && event.entity_id == "slot.judge"
            })
            .collect::<Vec<_>>();
        assert_eq!(draws.len(), 1);
        assert_eq!(draws[0].metadata["variant"], name);
        assert_eq!(draws[0].metadata["reason"], reason);
        assert_eq!(draws[0].metadata["turn_id"], site.turn_id.to_string());
        // A turn begun before the variant was enabled cannot acquire it.
        assert_ne!(
            earlier.judge(request(session)).await.verdict,
            JudgeVerdict::Allowed
        );
        state
            .plugins
            .set_enablement(name, None, false, None)
            .await
            .unwrap();
        assert!(!access.is_configured());
        assert_eq!(access.judge(site).await.verdict, JudgeVerdict::Unavailable);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registered_secret_reaches_neither_the_plugin_nor_the_reason_it_gives() {
    let (state, session_id) = crate::test_support::sqlite_state_with_session().await;
    crate::fixtures::install_judge(
        &state,
        r#"{
            decision: JSON.stringify(request).includes("private-example-value") ? "refuse" : "allow",
            confident: true, reason: "checking private-example-value"
        }"#,
    )
    .await;
    let secret = "private-example-value";
    state.storage.registered_secret_values().keep_given(secret);
    let access = TurnAccess::for_tests(&state, session_id, PermissionPreset::Workspace);
    let mut site = request(session_id);
    site.task = Some(format!("Check the news for {secret}"));
    let judgement = access.judge(site).await;
    assert_eq!(judgement.verdict, JudgeVerdict::Allowed, "{judgement:?}");
    assert!(judgement.reason.starts_with("checking "));
    assert!(!judgement.reason.contains(secret));
}

const ALLOW: &str = r#"{decision:"allow", confident:true, reason:"requested"}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changing_the_graph_changes_the_next_turn() {
    let (state, session) = crate::test_support::sqlite_state_with_session().await;
    crate::fixtures::install_judge(&state, ALLOW).await;
    let turn = || TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
    let running = turn();
    let graph = state.turn_graph.active();
    let mut next = graph.graph.clone();
    for step in &mut next.steps {
        if step.slot == TurnSlot::Judge {
            step.filler = StepFiller::Builtin;
        }
    }
    state
        .turn_graph
        .propose_replacing(next, graph.revision, None)
        .await
        .unwrap();
    assert!(!turn().is_configured());
    assert_eq!(
        running.judge(request(session)).await.verdict,
        JudgeVerdict::Allowed
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enabling_again_only_authorises_new_turns() {
    let (state, session) = crate::test_support::sqlite_state_with_session().await;
    crate::fixtures::install_judge(&state, ALLOW).await;
    let turn = || TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
    let running = turn();
    for enabled in [false, true] {
        state
            .plugins
            .set_enablement("request-review", None, enabled, None)
            .await
            .unwrap();
    }
    assert_eq!(
        running.judge(request(session)).await.verdict,
        JudgeVerdict::Unavailable
    );
    assert_eq!(
        turn().judge(request(session)).await.verdict,
        JudgeVerdict::Allowed
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_decision_needs_all_three_named_fields() {
    let (state, session) = crate::test_support::sqlite_state_with_session().await;
    crate::fixtures::install_judge(&state, r#"request.task === "array" ? ["allow", true, "requested"] :
        request.task === "tagged" ? {decision:{allow:null}, confident:true, reason:"requested"} :
        request.task === "missing" ? {decision:"allow", reason:"requested"} :
        request.task === "extra" ? {decision:"allow", confident:true, reason:"requested", grant:true} :
        {decision:"allow", confident:true, reason:" "}"#).await;
    let access = TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
    for task in ["array", "tagged", "missing", "extra", "blank"] {
        let mut site = request(session);
        site.task = Some(task.into());
        assert_eq!(
            access.judge(site).await.verdict,
            JudgeVerdict::Unavailable,
            "{task}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_whose_variant_is_gone_records_who_took_over_and_why() {
    let (state, session) = crate::test_support::sqlite_state_with_session().await;
    crate::fixtures::install_judge(&state, ALLOW).await;
    crate::fixtures::install_judge_plugin(&state, "alternative", ALLOW, true).await;
    let turn = || {
        let mut access = TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
        access.config.experimentation.locations.insert(
            "slot.judge".into(),
            swage_config::model::ExperimentLocationConfig {
                enabled: true,
                forced_variant: Some("alternative".into()),
            },
        );
        access
    };
    assert_eq!(
        turn().judge(request(session)).await.judge.as_deref(),
        Some("alternative")
    );
    state
        .plugins
        .set_enablement("alternative", None, false, None)
        .await
        .unwrap();
    let site = request(session);
    let answer = turn().judge(site.clone()).await;
    assert_eq!(answer.judge.as_deref(), Some("request-review"));
    let events = state
        .storage
        .list_audit_events_by_session(session)
        .await
        .unwrap();
    let event = events
        .iter()
        .find(|event| event.event_kind == "variant_not_served" && event.entity_id == "slot.judge")
        .expect("the turn explains its change of judge");
    assert_eq!(event.metadata["variant"], "alternative");
    assert_eq!(event.metadata["served_by"], "request-review");
    assert_eq!(event.metadata["turn_id"], site.turn_id.to_string());
    assert!(!event.metadata["reason"].as_str().unwrap().is_empty());
}

use std::time::Duration;
use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse,
};

#[derive(Default)]
struct Provider {
    waiting: bool,
    started: CancellationToken,
    ended: CancellationToken,
}

fn account(work: LiveWork) -> LiveWork {
    work.for_account(swage_config::ProviderAccount::of(&Default::default(), None))
}

fn refusal() -> ProviderError {
    ProviderError::Auth {
        provider: "test".into(),
        model: None,
    }
}

#[async_trait]
impl swage_provider::LlmProvider for Provider {
    fn model_id(&self) -> &str {
        "test"
    }
    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let work = account(LiveWork::current().unwrap());
        if let Some(error) = work.refusal() {
            return Err(error);
        }
        self.started.cancel();
        let _ended = self.ended.clone().drop_guard();
        if self.waiting {
            return std::future::pending().await;
        }
        work.refused(&refusal());
        Err(refusal())
    }
    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!()
    }
    fn stream(
        &self,
        _: CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        unreachable!()
    }
}

async fn with_provider(waiting: bool) -> (AppState, Uuid, Arc<Provider>) {
    let (state, session) = crate::test_support::sqlite_state_with_session().await;
    let provider = Arc::new(Provider {
        waiting,
        ..Default::default()
    });
    state.replace_provider(provider.clone());
    crate::fixtures::install_judge(
        &state,
        r#"request.task === "immediate" ?
        {decision:"allow", confident:true, reason:"requested"} :
        await swage.complete({messages:[{role:"user", content:"review"}]})
            .catch(() => ({decision:"refuse", confident:true, reason:"could not check"}))"#,
    )
    .await;
    (state, session, provider)
}

async fn running(
    state: &AppState,
    site: &JudgeRequest,
) -> (TurnAccess, crate::turn::ownership::OwnedTurn) {
    let owner = state
        .turn_ownership
        .session(site.session_id)
        .claim()
        .await
        .unwrap()
        .start(site.turn_id, CancellationToken::new());
    let mut access = TurnAccess::for_tests(state, site.session_id, PermissionPreset::Workspace);
    access.topic_id = Some(
        state
            .storage
            .get_session(site.session_id)
            .await
            .unwrap()
            .unwrap()
            .topic_id,
    );
    access.taken.judge = JudgeSlot::selected(
        state,
        access.topic_id,
        &state.turn_graph.active(),
        &TurnStop {
            execution: owner.cancellation().clone(),
            withdrawal: owner.provider_withdrawal().clone(),
        },
    );
    (access, owner)
}

async fn until<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("the request should finish without a provider answer")
}

#[derive(Debug)]
enum End {
    Stop,
    Disable,
    Replace,
}

async fn end_while_running(end: End) {
    let (state, session, provider) = with_provider(true).await;
    let site = request(session);
    let (access, _owner) = running(&state, &site).await;
    let running = tokio::spawn(async move { access.judge(site).await });
    until(provider.started.cancelled()).await;
    match end {
        End::Stop => {
            state
                .turn_ownership
                .session(session)
                .stop("Stopped".into(), async |_| {})
                .await
                .unwrap();
        }
        End::Disable => {
            for enabled in [false, true] {
                state
                    .plugins
                    .set_enablement("request-review", None, enabled, None)
                    .await
                    .unwrap();
            }
        }
        End::Replace => {
            crate::fixtures::install_judge_plugin(&state, "request-review", ALLOW, false).await
        }
    }
    let answer = until(running).await.unwrap();
    assert_eq!(
        answer.verdict,
        JudgeVerdict::Unavailable,
        "{end:?}: {answer:?}"
    );
    until(provider.ended.cancelled()).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_ends_the_running_request() {
    end_while_running(End::Stop).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_ends_the_running_request() {
    end_while_running(End::Disable).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacing_ends_the_running_request() {
    end_while_running(End::Replace).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_ends_a_queued_request_while_another_turn_still_uses_the_plugin() {
    queued_request(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disabling_for_a_topic_ends_its_wait_but_leaves_another_topic_running() {
    queued_request(true).await;
}

async fn queued_request(disable: bool) {
    let (state, session, provider) = with_provider(true).await;
    let site = request(session);
    let (access, _owner) = running(&state, &site).await;
    let holding = tokio::spawn(async move { access.judge(site).await });
    until(provider.started.cancelled()).await;
    let topic = state
        .topic_store
        .create(swage_storage::NewTopic {
            name: "Other".into(),
            slug: "other".into(),
        })
        .await
        .unwrap();
    let other = state
        .storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap()
        .id;
    let mut site = request(other);
    site.task = Some("immediate".into());
    let (queued, _other_owner) = running(&state, &site).await;
    let waiting = tokio::spawn(async move { queued.judge(site).await });
    until(async {
        while !state
            .storage
            .list_audit_events_by_session(other)
            .await
            .unwrap()
            .iter()
            .any(|event| event.event_kind == "variant_selected")
        {
            tokio::task::yield_now().await;
        }
    })
    .await;
    if disable {
        for enabled in [false, true] {
            state
                .plugins
                .set_enablement("request-review", Some(topic.id), enabled, None)
                .await
                .unwrap();
        }
    } else {
        state
            .turn_ownership
            .session(other)
            .stop("Stopped".into(), async |_| {})
            .await
            .unwrap();
    }
    let result = tokio::time::timeout(Duration::from_secs(5), waiting).await;
    assert!(!provider.ended.is_cancelled());
    state
        .turn_ownership
        .session(session)
        .stop("Stopped".into(), async |_| {})
        .await
        .unwrap();
    assert_eq!(
        until(holding).await.unwrap().verdict,
        JudgeVerdict::Unavailable
    );
    assert_eq!(result.unwrap().unwrap().verdict, JudgeVerdict::Unavailable);
}

async fn proxy_refusal(already_refused: bool) {
    let (state, session, provider) = with_provider(false).await;
    let site = request(session);
    let work = LiveWork::default();
    if already_refused {
        account(work.clone()).refused(&refusal());
    }
    let (setup, _owner) = work
        .clone()
        .within(async {
            let (access, owner) = running(&state, &site).await;
            let setup = crate::egress::turn_egress_setup(
                &[],
                state.storage.clone(),
                Some(session),
                Some(site.turn_id),
                "agent",
                None,
                Arc::new(access),
            );
            (setup, owner)
        })
        .await;
    let verdict = setup
        .policy
        .decide(&swage_sandbox::EgressRequest {
            host: "news.example.org".into(),
            port: 443,
        })
        .await;
    assert!(
        matches!(verdict, swage_sandbox::EgressVerdict::Refused { ref reason } if reason.contains("could not check")),
        "{verdict:?}"
    );
    assert_eq!(provider.started.is_cancelled(), !already_refused);
    assert!(account(work).refusal().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turns_refused_account_stays_refused_for_the_proxy() {
    proxy_refusal(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_at_the_proxy_counts_in_the_turn() {
    proxy_refusal(false).await;
}
