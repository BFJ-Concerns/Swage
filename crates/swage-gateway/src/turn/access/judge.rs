//! An optional plugin answers for one request outside the turn's grants.
//! The turn can lose that authority while running, but cannot acquire it.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use swage_agent::{JudgeRequest, JudgeVerdict, Judgement, RequestJudge, RequestedReach};
use swage_protocol::client::resource::{Resource, Standing};
use swage_protocol::client::turn_graph::{StepFiller, TurnSlot};
use swage_protocol::plugin::isolate::{JudgeDecision, JudgeReply};
use tokio::sync::OnceCell;
use uuid::Uuid;

use super::{AppState, RunAccess, TurnAccess};
use crate::plugin::invocation::TurnStop;
use crate::plugin::slot::{ServingTurn, SlotDraw, slot_context, slot_for_draw, slot_variant};
use crate::turn_graph::ActiveGraph;
use crate::turn_graph::steps::StepSecrets;

#[derive(Clone)]
pub(in crate::turn) struct JudgeSlot {
    named: String,
    graph_revision: u32,
    revisions: BTreeMap<String, u32>,
    draw: Arc<OnceCell<SlotDraw>>,
}

impl JudgeSlot {
    pub(in crate::turn) fn selected(
        state: &AppState,
        topic: Option<Uuid>,
        graph: &ActiveGraph,
    ) -> Option<Self> {
        let StepFiller::Plugin { name } = graph.graph.filler_for(TurnSlot::Judge) else {
            return None;
        };
        // A delegated turn need not have a session yet. Capture who may
        // serve now, then draw once for the session at the first request.
        let mut revisions = state
            .plugins
            .variants_of("slot.judge", topic)
            .into_iter()
            .filter_map(|candidate| {
                let (revision, _) = state.plugins.execution_of(&candidate, topic)?;
                Some((candidate, revision))
            })
            .collect::<BTreeMap<_, _>>();
        let (revision, _) = state.plugins.execution_of(&name, topic)?;
        revisions.insert(name.clone(), revision);
        Some(Self {
            named: name,
            graph_revision: graph.revision,
            revisions,
            draw: Arc::default(),
        })
    }

    fn still_enabled(&self, access: &TurnAccess, name: &str) -> bool {
        access
            .state
            .plugins
            .execution_of(name, access.topic_id)
            .is_some_and(|(revision, _)| self.revisions.get(name) == Some(&revision))
    }

    async fn draw(&self, access: &TurnAccess, request: &JudgeRequest) -> &SlotDraw {
        self.draw
            .get_or_init(|| {
                slot_variant(
                    &access.state,
                    &access.config.experimentation,
                    TurnSlot::Judge.as_str(),
                    &self.named,
                    request.session_id,
                    Some(request.turn_id),
                    access.topic_id,
                )
            })
            .await
    }
}

pub(super) fn may_decide_folder(access: &RunAccess, folder: &Resource) -> bool {
    !access.holds_changes() && !access.waits_for_a_yes(folder)
}

impl TurnAccess {
    async fn may_judge(&self, request: &JudgeRequest) -> bool {
        let access = self.now().await;
        if !self.is_configured() {
            return false;
        }
        match &request.reach {
            RequestedReach::Location { path, access: mode } => {
                let folder = Resource::folder(path.clone(), *mode);
                may_decide_folder(&access, &folder) && access.standing(&folder) == Standing::MustAsk
            }
            RequestedReach::NetworkHost { host, .. } => {
                !access.waits_for_a_yes(&Resource::site(host))
            }
        }
    }

    async fn ask_plugin(
        &self,
        judge: &JudgeSlot,
        request: &JudgeRequest,
    ) -> Result<JudgeReply, String> {
        let context = slot_context(
            Some(request.session_id),
            &request.agent_id,
            &self.agent_config.working_directory,
        );
        let draw = judge.draw(self, request).await;
        let mut slot = slot_for_draw(&self.state, draw, &context, self.topic_id, None).await?;
        if judge.revisions.get(&draw.name) != Some(&slot.revision()) || !self.is_configured() {
            return Err("the selected plugin changed".into());
        }
        if let Some(topic_id) = self.topic_id {
            let stop = self
                .state
                .turn_ownership
                .session(request.session_id)
                .stopped_with(request.turn_id)
                .await;
            slot.serve_turn(&ServingTurn {
                turn_id: request.turn_id,
                topic_id,
                graph_revision: judge.graph_revision,
                config: Arc::new(self.config.clone()),
                stop: Some(TurnStop::current(&stop)),
            });
        }
        let input = StepSecrets::mask(
            &self.state,
            serde_json::to_value(request).expect("a judge request serialises"),
        );
        let answer = slot
            .transform(TurnSlot::Judge.as_str(), input.masked())
            .await
            .map_err(|_| "the plugin could not answer")?;
        if answer.read_secret {
            return Err("a plugin that read a login cannot decide a request".into());
        }
        // Serde also accepts a positional struct and a tagged unit variant.
        // The published reply names its fields and gives a decision string.
        if !answer
            .value
            .get("decision")
            .is_some_and(serde_json::Value::is_string)
        {
            return Err("the plugin returned an invalid decision".into());
        }
        let mut reply: JudgeReply = serde_json::from_value(answer.value)
            .map_err(|_| "the plugin returned an invalid decision")?;
        if reply.reason.trim().is_empty() {
            return Err("the plugin gave no reason".into());
        }
        self.state
            .storage
            .registered_secret_values()
            .mask(&mut reply.reason);
        Ok(reply)
    }
}

#[async_trait]
impl RequestJudge for TurnAccess {
    fn is_configured(&self) -> bool {
        let Some(chosen) = &self.taken.judge else {
            return false;
        };
        let graph = self.state.turn_graph.active();
        matches!(graph.graph.filler_for(TurnSlot::Judge), StepFiller::Plugin { name } if name == chosen.named)
            && chosen.still_enabled(self, &chosen.named)
            && chosen.draw.get().is_none_or(|draw| {
                draw.name == chosen.named || chosen.still_enabled(self, &draw.name)
            })
    }

    async fn judge(&self, request: JudgeRequest) -> Judgement {
        let Some(judge) = &self.taken.judge else {
            return Judgement::unavailable("no plugin was chosen");
        };
        let decision = if self.may_judge(&request).await {
            self.ask_plugin(judge, &request).await
        } else {
            Err("this request needs the person's answer".into())
        };
        let mut judgement = match decision {
            Ok(reply) if self.may_judge(&request).await => Judgement {
                verdict: match reply.decision {
                    JudgeDecision::Allow => JudgeVerdict::Allowed,
                    JudgeDecision::Refuse => JudgeVerdict::Refused,
                },
                confident: reply.confident,
                reason: reply.reason,
                judge: None,
            },
            Ok(_) => Judgement::unavailable("permissions changed before the plugin answered"),
            Err(reason) => Judgement::unavailable(reason),
        };
        judgement.judge = judge.draw.get().map(|draw| draw.name.clone());
        judgement
    }
}

#[cfg(test)]
mod tests {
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
                let mut access =
                    TurnAccess::for_tests(&state, session, PermissionPreset::Workspace);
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
}
