//! An optional plugin answers for one request outside the turn's grants.
//! The turn can lose that authority while running, but cannot acquire it.

use std::sync::Arc;

use async_trait::async_trait;
use swage_agent::{JudgeRequest, JudgeVerdict, Judgement, RequestJudge, RequestedReach};
use swage_protocol::client::resource::{Resource, Standing};
use swage_protocol::client::turn_graph::{StepFiller, TurnSlot};
use swage_protocol::plugin::isolate::{JudgeDecision, JudgeReply};
use uuid::Uuid;

use super::{AppState, RunAccess, TurnAccess};
use crate::plugin::invocation::TurnStop;
use crate::plugin::slot::{ServingTurn, slot_context, slot_for_plugin};
use crate::turn_graph::ActiveGraph;
use crate::turn_graph::steps::StepSecrets;

#[derive(Clone)]
pub(in crate::turn) struct JudgeSlot {
    name: String,
    revision: u32,
    graph_revision: u32,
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
        let (revision, _) = state.plugins.execution_of(&name, topic)?;
        Some(Self {
            name,
            revision,
            graph_revision: graph.revision,
        })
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
        let mut slot = slot_for_plugin(&self.state, &judge.name, &context, self.topic_id)?;
        if slot.revision() != judge.revision {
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
        JudgeSlot::selected(&self.state, self.topic_id, &self.state.turn_graph.active())
            .is_some_and(|current| {
                current.name == chosen.name && current.revision == chosen.revision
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
        judgement.judge = Some(judge.name.clone());
        judgement
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_protocol::client::permission::PermissionPreset;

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
        let judgement = access
            .judge(JudgeRequest {
                session_id,
                turn_id: Uuid::new_v4(),
                agent_id: "agent".into(),
                tool_name: "egress".into(),
                arguments: serde_json::json!({"host": "news.example.org", "port": 443}),
                justification: None,
                task: Some(format!("Check the news for {secret}")),
                reach: RequestedReach::NetworkHost {
                    host: "news.example.org".into(),
                    port: 443,
                },
            })
            .await;
        assert_eq!(judgement.verdict, JudgeVerdict::Allowed, "{judgement:?}");
        assert!(judgement.reason.starts_with("checking "));
        assert!(!judgement.reason.contains(secret));
    }
}
