//! An optional plugin answers for one request outside the turn's grants.
//! The turn can lose that authority while running, but cannot acquire it.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use swage_agent::{JudgeRequest, JudgeVerdict, Judgement, RequestJudge, RequestedReach};
use swage_protocol::client::resource::{Resource, Standing};
use swage_protocol::client::turn_graph::{StepFiller, TurnSlot};
use swage_protocol::plugin::isolate::{JudgeDecision, JudgeReply};
use swage_provider::live_work::LiveWork;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{AppState, RunAccess, TurnAccess};
use crate::plugin::invocation::TurnStop;
use crate::plugin::judge::JudgeGrant;
use crate::plugin::slot::{ServingTurn, SlotDraw, slot_context, slot_for_draw, slot_variant_from};
use crate::turn_graph::ActiveGraph;
use crate::turn_graph::steps::StepSecrets;

#[derive(Clone)]
pub(in crate::turn) struct JudgeSlot {
    named: String,
    graph_revision: u32,
    grants: BTreeMap<String, Arc<JudgeGrant>>,
    execution: CancellationToken,
    work: LiveWork,
    draw: Arc<OnceCell<SlotDraw>>,
}

impl JudgeSlot {
    pub(in crate::turn) fn selected(
        state: &AppState,
        topic: Option<Uuid>,
        graph: &ActiveGraph,
        stop: &TurnStop,
    ) -> Option<Self> {
        let StepFiller::Plugin { name } = graph.graph.filler_for(TurnSlot::Judge) else {
            return None;
        };
        let grants = state.plugins.judges(&name, topic, &stop.withdrawal)?;
        Some(Self {
            named: name,
            graph_revision: graph.revision,
            grants,
            execution: stop.execution.clone(),
            work: LiveWork::current().unwrap_or_default(),
            draw: Arc::default(),
        })
    }

    fn active(&self) -> bool {
        let name = self.draw.get().map_or(&self.named, |draw| &draw.name);
        !self.execution.is_cancelled() && !self.grants[name].withdrawn.is_cancelled()
    }

    async fn draw(&self, access: &TurnAccess, request: &JudgeRequest) -> Result<&SlotDraw, String> {
        self.draw
            .get_or_try_init(|| async {
                let candidates = self
                    .grants
                    .iter()
                    .filter(|(_, grant)| grant.candidate)
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>();
                let draw = slot_variant_from(
                    &access.state,
                    &access.config.experimentation,
                    TurnSlot::Judge.as_str(),
                    &self.named,
                    request.session_id,
                    Some(request.turn_id),
                    &candidates,
                )
                .await;
                if let (Some(variant), Some(reason)) = (&draw.refused_variant, &draw.refusal) {
                    crate::experimentation::record_not_served(
                        access.state.storage.as_ref(),
                        "slot.judge",
                        variant,
                        Some(&draw.name),
                        reason,
                        crate::experimentation::SelectionContext {
                            session_id: Some(request.session_id),
                            turn_id: Some(request.turn_id),
                            call_id: None,
                        },
                    )
                    .await
                    .map_err(|_| "the change of judge could not be recorded".to_owned())?;
                }
                Ok(draw)
            })
            .await
    }
}

pub(super) fn may_decide_folder(access: &RunAccess, folder: &Resource) -> bool {
    !access.holds_changes() && !access.waits_for_a_yes(folder)
}

impl TurnAccess {
    fn judge_slot(&self) -> Option<&JudgeSlot> {
        match self.delegated_session.get() {
            Some(child) => child.judge.as_ref(),
            None => self.taken.judge.as_ref(),
        }
    }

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
        let draw = judge.draw(self, request).await?;
        let grant = &judge.grants[&draw.name];
        let mut slot = slot_for_draw(&self.state, draw, &context, self.topic_id, None).await?;
        if grant.revision != slot.revision() || !self.is_configured() {
            return Err("the selected plugin changed".into());
        }
        if let Some(topic_id) = self.topic_id {
            slot.serve_turn(&ServingTurn {
                turn_id: request.turn_id,
                topic_id,
                graph_revision: judge.graph_revision,
                config: Arc::new(self.config.clone()),
                stop: Some(TurnStop {
                    execution: grant.withdrawn.clone(),
                    withdrawal: grant.withdrawn.clone(),
                }),
            });
        }
        let input = StepSecrets::mask(
            &self.state,
            serde_json::to_value(request).expect("a judge request serialises"),
        );
        // Dropping the invocation cancels both the wait for the isolate
        // and a running handler. Its provider calls see withdrawal directly.
        let answer = tokio::select! {
            biased;
            () = grant.withdrawn.cancelled() => return Err("the request was stopped".into()),
            answer = slot.transform(TurnSlot::Judge.as_str(), input.masked()) =>
                answer.map_err(|_| "the plugin could not answer")?,
        };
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
        self.judge_slot().is_some_and(JudgeSlot::active)
    }

    async fn judge(&self, request: JudgeRequest) -> Judgement {
        let Some(judge) = self.judge_slot() else {
            return Judgement::unavailable("no plugin was chosen");
        };
        if !self.may_judge(&request).await {
            return Judgement::unavailable("this request needs the person's answer");
        }
        let decision = tokio::select! {
            biased;
            () = judge.execution.cancelled() => Err("the turn was stopped".into()),
            () = judge.grants[&judge.named].withdrawn.cancelled() => Err("the request was stopped".into()),
            result = judge.work.clone().within(self.ask_plugin(judge, &request)) => result,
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
mod tests;
