//! The model-call site's added steps. Each step before the model call
//! receives a round's messages as a [`ModelRequest`](swage_agent::ModelRequest)
//! and returns the messages the round sends; each step after it receives
//! the round's reply as a [`ModelReply`] and returns the reply the turn goes
//! on with. The runtime decides when a round is visited and what a step may
//! return there (`swage_agent::model_call`); this adapter runs the captured
//! revision's steps on each side in order through the shared step runner,
//! checks each return with [`accept_request`] or [`accept_reply`], and
//! records each visit with what the step was given beside what it returned.
//! A step on either side is handed its value with registered secret values
//! masked, as every added step is (`super::steps`).
//!
//! A call the steps after the model call leave on a tool other than the one
//! the model named, or add, goes on with every registered secret value in
//! its arguments masked, however many steps it passed through, and the
//! turn's [`ModelChoices`] remembers it, so the hooks and steps at dispatch
//! measure a call against the model's own choice rather than a step's.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_agent::model_call::{
    ModelCallSteps, ModelReply, ReplyCalls, accept_reply, accept_request_value, model_request,
};
use swage_core::ChatMessage;
use swage_protocol::client::turn_graph::{StepPosition, TurnSlot};
use swage_tool::context::{SerializableToolContext, ToolOutputLocation};
use uuid::Uuid;

use super::ActiveGraph;
use super::execution::StepInvocation;
use super::steps::{StepRunner, StepSource, StepTurn};
use crate::state::AppState;

pub(crate) struct ModelCallSite {
    graph: Arc<ActiveGraph>,
    runner: StepRunner,
    serves_after: bool,
    choices: ModelChoices,
    image_context: SerializableToolContext,
}

/// The tool the model named for each call a step after the model call
/// moved to another tool, or `None` for a call a step added, by call id:
/// one turn's record of its latest round, shared by its model-call site and
/// its dispatch. A round's reply replaces the record, so a later round that
/// reuses a call id is read by what that round's steps did.
#[derive(Clone, Default)]
pub(crate) struct ModelChoices(Arc<Mutex<HashMap<String, Option<String>>>>);

impl ModelChoices {
    /// Note each call in `sent` that is not the model's own call in
    /// `model`, in place of an earlier round's, and answer their ids.
    pub(crate) fn note(&self, model: &ModelReply, sent: &ModelReply) -> Vec<String> {
        let mut choices = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        choices.clear();
        let mut moved = Vec::new();
        for call in &sent.tool_calls {
            let chosen = model
                .tool_calls
                .iter()
                .find(|given| given.call_id == call.call_id)
                .map(|given| given.name.clone());
            if chosen.as_deref() != Some(call.name.as_str()) {
                choices.insert(call.call_id.clone(), chosen);
                moved.push(call.call_id.clone());
            }
        }
        moved
    }

    /// The tool the model chose for the call `call_id`, raised at dispatch
    /// as `raised`: `None` where a step added the call.
    pub(crate) fn chosen(&self, call_id: Option<&str>, raised: &str) -> Option<String> {
        let choices = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match call_id.and_then(|id| choices.get(id)) {
            Some(chosen) => chosen.clone(),
            None => Some(raised.to_owned()),
        }
    }
}

impl ModelCallSite {
    /// The steps around `turn`'s model calls, or `None` when its revision
    /// adds none on either side.
    pub(crate) fn for_turn(
        state: &AppState,
        graph: &Arc<ActiveGraph>,
        turn: &StepTurn<'_>,
        choices: &ModelChoices,
        output_directory: &Path,
    ) -> Option<Arc<dyn ModelCallSteps>> {
        let serves = |position| {
            graph
                .graph
                .steps_at(TurnSlot::ModelCall, position)
                .next()
                .is_some()
        };
        let serves_after = serves(StepPosition::After);
        if !serves_after && !serves(StepPosition::Before) {
            return None;
        }
        Some(Arc::new(Self {
            graph: Arc::clone(graph),
            runner: StepRunner::for_turn(state, TurnSlot::ModelCall.as_str(), turn),
            serves_after,
            choices: choices.clone(),
            image_context: SerializableToolContext {
                file_reader: None,
                write_limits: None,
                agent_id: String::new(),
                session_id: turn.session_id.to_string(),
                working_directory: output_directory.to_owned(),
                tool_output_directory: Some(ToolOutputLocation {
                    directory: output_directory.to_owned(),
                }),
                allowed_paths: vec![],
                user_info: None,
                call_id: None,
                tool_call_record_id: None,
                turn_id: Some(turn.turn_id),
                result_images_carried: None,
            },
        }))
    }
}

#[async_trait]
impl ModelCallSteps for ModelCallSite {
    async fn before(&self, round: usize, mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        for step in self
            .graph
            .graph
            .steps_at(TurnSlot::ModelCall, StepPosition::Before)
        {
            let input =
                serde_json::to_value(model_request(&messages)).expect("a model request serialises");
            let returned = self
                .runner
                .transform_with_record(
                    StepInvocation {
                        graph_revision: self.graph.revision,
                        step,
                    },
                    Some(StepSource::Round(round)),
                    input,
                    async |mut value, mut recorded| {
                        let accepted = accept_request_value(value.clone())?;
                        if settle_result_images(
                            &self.image_context,
                            &messages,
                            &mut value,
                            &mut recorded,
                        )
                        .await
                        {
                            Ok((accept_request_value(value)?, recorded))
                        } else {
                            Ok((accepted, recorded))
                        }
                    },
                )
                .await;
            if self.runner.stopped().is_some() {
                break;
            }
            match returned {
                Ok(returned) => messages = returned,
                Err(error) => {
                    tracing::warn!(
                        %error,
                        "a step before the model call failed; the messages stand"
                    );
                }
            }
        }
        messages
    }

    fn serves_after(&self) -> bool {
        self.serves_after
    }

    async fn after(&self, round: usize, mut reply: ModelReply, calls: ReplyCalls) -> ModelReply {
        let model = reply.clone();
        for step in self
            .graph
            .graph
            .steps_at(TurnSlot::ModelCall, StepPosition::After)
        {
            let given = reply.clone();
            let input = serde_json::to_value(&given).expect("a model reply serialises");
            let returned = self
                .runner
                .transform(
                    StepInvocation {
                        graph_revision: self.graph.revision,
                        step,
                    },
                    Some(StepSource::Round(round)),
                    input,
                    |value| {
                        let returned: ModelReply =
                            serde_json::from_value(value).map_err(|error| error.to_string())?;
                        accept_reply(&given, returned, calls)
                    },
                )
                .await;
            if self.runner.stopped().is_some() {
                break;
            }
            match returned {
                Ok(returned) => reply = returned,
                Err(error) => {
                    tracing::warn!(%error, "a step after the model call failed; the reply stands");
                }
            }
        }
        let moved = self.choices.note(&model, &reply);
        if !moved.is_empty() {
            let secrets = self
                .runner
                .state
                .storage
                .registered_secret_values()
                .current();
            for call in reply
                .tool_calls
                .iter_mut()
                .filter(|call| moved.contains(&call.call_id))
            {
                swage_core::secret_masking::mask_json_strings(&mut call.arguments, &secrets);
            }
        }
        reply
    }
}

/// Carry a step's inline tool-result images by their saved references,
/// both in the request and in the record of what the step returned.
async fn settle_result_images(
    context: &SerializableToolContext,
    given: &[ChatMessage],
    value: &mut Value,
    recorded: &mut Value,
) -> bool {
    use crate::tool::result_images::{CallPlace, SavedBy, save_result_images};
    let given_images: std::collections::HashSet<_> = given
        .iter()
        .flat_map(ChatMessage::result_images)
        .filter_map(|image| Some((image.path.as_str(), image.data.as_deref()?)))
        .collect();
    let new_inline = |image: &Value| {
        image["data"].as_str().is_some_and(|data| {
            image["path"]
                .as_str()
                .is_none_or(|path| !given_images.contains(&(path, data)))
        })
    };
    let mut saved_any = false;
    let Some(messages) = value.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    for (message_index, message) in messages.iter_mut().enumerate() {
        let Some(parts) = message.get_mut("tool_replay").and_then(Value::as_array_mut) else {
            continue;
        };
        for (part_index, part) in parts.iter_mut().enumerate() {
            if part["type"] != "tool_result" {
                continue;
            }
            let Some(images) = part.get_mut("images").and_then(Value::as_array_mut) else {
                continue;
            };
            let inline: Vec<_> = images.iter().map(new_inline).collect();
            if !inline.iter().any(|inline| *inline) {
                continue;
            }
            let mut image_result = json!({"images": images.iter().zip(&inline)
                .map(|(entry, inline)| if *inline { entry.clone() } else { Value::Object(Default::default()) })
                .collect::<Vec<_>>()});
            let mut context = context.clone();
            context.call_id = Some(format!("model-step-{}", Uuid::new_v4()));
            save_result_images(
                &mut image_result,
                &context,
                CallPlace::Gateway,
                SavedBy::ModelStep,
            )
            .await;
            let settled = image_result["images"].take();
            let recorded_part = &mut recorded["messages"][message_index]["tool_replay"][part_index];
            let copies = settled.as_array().expect("the result contains its images");
            let mut outgoing = std::mem::take(images);
            for (index, entry) in copies.iter().enumerate() {
                if inline[index] {
                    outgoing[index] = entry.clone();
                    recorded_part["images"][index] = entry.clone();
                }
            }
            let mut notes = Vec::new();
            let mut paths = Vec::new();
            for (index, (entry, inline)) in outgoing.iter().zip(inline).enumerate() {
                if !inline {
                    continue;
                }
                if let Some(reason) = entry["not_attached"].as_str() {
                    notes.push(format!("Image {} was not attached: {reason}.", index + 1));
                } else if let Some(path) = entry["path"].as_str() {
                    paths.push(path);
                }
            }
            if !paths.is_empty() {
                notes.push(format!("Images saved by this step: {}", paths.join(", ")));
            }
            if !notes.is_empty() {
                let notes = notes.join("\n");
                for result in [&mut *part, recorded_part] {
                    let content = result["content"].as_str().unwrap_or_default();
                    result["content"] = Value::String(format!("{content}\n{notes}"));
                }
            }
            outgoing.retain(|entry| entry.get("not_attached").is_none());
            part["images"] = Value::Array(outgoing);
            saved_any = true;
        }
    }
    saved_any
}

#[cfg(test)]
mod image_tests {
    use super::*;
    use std::path::Path;

    #[tokio::test]
    async fn a_model_request_step_records_the_copy_of_an_inline_result_image() {
        let dir = tempfile::tempdir().unwrap();
        let context = SerializableToolContext {
            file_reader: None,
            write_limits: None,
            agent_id: "agent".into(),
            session_id: Uuid::new_v4().to_string(),
            working_directory: dir.path().to_owned(),
            tool_output_directory: None,
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            tool_call_record_id: None,
            turn_id: Some(Uuid::new_v4()),
            result_images_carried: None,
        };
        let data = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAADAAAAAAAAAAA=";
        let mut value = json!({ "messages": [{ "tool_replay": [{
            "type": "tool_result",
            "content": "picture",
            "images": [{ "data": data, "path": "", "media_type": "image/png" }],
        }] }] });
        let mut recorded = value.clone();
        assert!(settle_result_images(&context, &[], &mut value, &mut recorded).await);
        let part = &recorded["messages"][0]["tool_replay"][0];
        let path = part["images"][0]["path"].as_str().unwrap();
        assert!(Path::new(path).is_file());
        assert!(part["content"].as_str().unwrap().contains(path));
        assert!(!recorded.to_string().contains(data));
        assert_eq!(value, recorded);
    }
    #[tokio::test]
    async fn a_model_step_accounts_for_an_image_that_could_not_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        let unavailable = dir.path().join("unavailable");
        std::fs::write(&unavailable, "a file, so no output can be written here").unwrap();
        let context = SerializableToolContext {
            file_reader: None,
            write_limits: None,
            agent_id: "agent".into(),
            session_id: Uuid::new_v4().to_string(),
            working_directory: unavailable,
            tool_output_directory: None,
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            tool_call_record_id: None,
            turn_id: Some(Uuid::new_v4()),
            result_images_carried: None,
        };
        let data = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAADAAAAAAAAAAA=";
        let mut value = json!({ "messages": [{ "tool_replay": [{
            "type": "tool_result",
            "content": "picture",
            "images": [{ "data": data, "path": "", "media_type": "image/png" }],
        }] }] });
        let mut recorded = value.clone();

        assert!(settle_result_images(&context, &[], &mut value, &mut recorded).await);

        let result = &value["messages"][0]["tool_replay"][0];
        assert_eq!(result["images"], json!([]));
        assert!(
            result["content"]
                .as_str()
                .unwrap()
                .contains("Image 1 was not attached: it could not be saved")
        );
        let audit = &recorded["messages"][0]["tool_replay"][0];
        assert_eq!(audit["content"], result["content"]);
        assert!(audit["images"][0]["not_attached"].is_string());
        assert!(!recorded.to_string().contains(data));
    }

    #[tokio::test]
    async fn the_step_keeps_an_inherited_inline_image_in_its_audit_value() {
        let dir = tempfile::tempdir().unwrap();
        let context = SerializableToolContext {
            file_reader: None,
            write_limits: None,
            agent_id: "agent".into(),
            session_id: Uuid::new_v4().to_string(),
            working_directory: dir.path().to_owned(),
            tool_output_directory: None,
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            tool_call_record_id: None,
            turn_id: Some(Uuid::new_v4()),
            result_images_carried: None,
        };
        let data = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAADAAAAAAAAAAA=";
        let messages = [ChatMessage::with_tool_replay(
            swage_core::Role::User,
            vec![swage_core::ToolReplayPart::ToolResult {
                call_id: "call".into(),
                content: "picture".into(),
                is_error: false,
                images: vec![swage_core::ToolResultImage {
                    path: String::new(),
                    media_type: "image/png".into(),
                    width: Some(2),
                    height: Some(3),
                    data: Some(data.into()),
                }],
            }],
        )];
        let mut value = serde_json::to_value(model_request(&messages)).unwrap();
        let mut recorded = value.clone();

        assert!(!settle_result_images(&context, &messages, &mut value, &mut recorded).await);
        assert_eq!(
            recorded["messages"][0]["tool_replay"][0]["images"][0]["data"],
            data
        );
    }
}
