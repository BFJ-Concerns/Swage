//! A steer waits in Codex's input queue. Only when Codex drains it for
//! sampling does it complete a userMessage item with our client id. Even
//! then it can stop before sampling. Wait for the next upstream response,
//! on this same turn, before taking anything out of Swage's queue.

use std::collections::{HashMap, HashSet};

use super::super::inputs::Candidate;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use swage_agent::HostedTurn;
use swage_agent::request_input::InputOffer;
use swage_codex::{AppServerClient, ServerEvent};
use swage_core::ContentPart;
use uuid::Uuid;

use super::Heard;

struct Sent {
    offer: InputOffer,
    input: Vec<Value>,
}

#[derive(Default)]
pub(super) struct Steering {
    // Older versions may accept the RPC and drop client ids. Prove this
    // turn supports correlation before advertising or offering anything.
    opening: Option<Uuid>,
    pub(super) ready: bool,
    waiting: HashMap<Uuid, Sent>,
    responses: HashSet<String>,
}

impl Steering {
    pub(super) fn begin(&mut self, turn: &HostedTurn, params: &mut Value) {
        *self = Self::default();
        if turn.request_inputs().next().is_some() {
            let id = Uuid::new_v4();
            self.opening = Some(id);
            params["clientUserMessageId"] = json!(id);
        }
    }

    pub(super) async fn send(
        &mut self,
        client: &AppServerClient,
        thread: &str,
        turn: &str,
        candidate: Candidate,
        storage: &std::sync::Arc<dyn swage_storage::Storage>,
    ) -> Option<BoxFuture<'static, ()>> {
        let id = candidate.offer.origin.message_id();
        let candidate = Sent {
            offer: candidate.offer,
            input: candidate
                .parts
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => json!({"type":"text","text":text}),
                    ContentPart::ImageUrl { url } => json!({"type":"image","url":url}),
                })
                .collect(),
        };
        let params = json!({
            "threadId":thread, "expectedTurnId":turn,
            "clientUserMessageId":id, "input":candidate.input,
        });
        // Queue the frames in source order. A refusal, timeout or a lost
        // reply must never lead to resubmission on this turn.
        let Ok(asked) = client.ask("turn/steer", params) else {
            super::super::inputs::refused(storage.as_ref(), &candidate.offer).await;
            tracing::warn!("Codex could not be sent a correction");
            return None;
        };
        let storage = storage.clone();
        let offer = candidate.offer.clone();
        self.waiting.insert(id, candidate);
        let expected = turn.to_owned();
        Some(Box::pin(async move {
            match asked.answered().await {
                Ok(answer) if answer["turnId"] == expected => {}
                Err(swage_codex::ClientError::Rpc { .. } | swage_codex::ClientError::Withdrawn) => {
                    super::super::inputs::refused(storage.as_ref(), &offer).await;
                }
                _ => {
                    tracing::debug!("Codex did not acknowledge the correction for the running turn")
                }
            }
        }))
    }

    /// Called only for the thread and turn we started, never its agents.
    pub(super) fn note(&mut self, event: &ServerEvent, tell: &mut dyn FnMut(Heard)) {
        let params = &event.params;
        match event.method.as_str() {
            "item/completed" => {
                let item = &params["item"];
                if item["type"] != "userMessage" || item["id"].as_str().is_none_or(str::is_empty) {
                    return;
                }
                let Some(id) = item["clientId"]
                    .as_str()
                    .and_then(|id| id.parse::<Uuid>().ok())
                else {
                    return;
                };
                if self.opening == Some(id) {
                    self.ready = true;
                    return;
                }
                if let Some(candidate) = self.waiting.get(&id)
                    && candidate.matches(&item["content"])
                {
                    tell(Heard::InputTaken(candidate.offer.clone()));
                    self.waiting.remove(&id);
                }
            }
            "rawResponse/completed" if self.ready => {
                if let Some(id) = params["responseId"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    && self.responses.insert(id.to_owned())
                {
                    tell(Heard::InputsAnswered {
                        request_id: id.to_owned(),
                        sequence: self.responses.len(),
                    });
                }
            }
            _ => {}
        }
    }
}

impl Sent {
    /// Codex adds presentation fields such as text_elements. When it
    /// uploads an image it replaces that slot's URL with a file id, so
    /// the client id and position identify the image in that case.
    fn matches(&self, content: &Value) -> bool {
        content.as_array().is_some_and(|parts| {
            parts.len() == self.input.len()
                && self.input.iter().zip(parts).all(|(sent, got)| {
                    sent["type"] == got["type"]
                        && match sent["type"].as_str() {
                            Some("text") => sent["text"] == got["text"],
                            Some("image") => {
                                sent["url"] == got["url"]
                                    || (got["url"].is_null()
                                        && got["fileId"].as_str().is_some_and(|id| !id.is_empty()))
                            }
                            _ => false,
                        }
                })
        })
    }
}
