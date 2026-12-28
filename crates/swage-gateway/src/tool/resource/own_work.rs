//! A call through which an agent would act in the person's place on its own
//! work, refused before the person is asked about it.
//!
//! The handler refuses such a call however it comes
//! ([`crate::stand_in`]). A session that reviews calls would otherwise ask
//! the person first, and their yes would count for nothing.

use serde_json::Value;
use swage_core::ToolError;
use swage_tool::context::ToolContext;
use uuid::Uuid;

use super::{
    OPERATION, ResourceRoutes, conversation_turn::CONVERSATION_TURN,
    pending_question::PENDING_QUESTION, workflow_question::WORKFLOW_QUESTION,
};
use crate::{
    config_change::{AgentCaller, RouteCaller},
    error::ApiError,
    stand_in,
    state::AppState,
};

const STAND_INS: [&ResourceRoutes; 3] = [&CONVERSATION_TURN, &PENDING_QUESTION, &WORKFLOW_QUESTION];

/// What a call would act on in the person's place.
enum ActedOn {
    Run(Uuid),
    Question(Uuid),
    Conversation(Uuid),
}

fn acted_on(operation: &str, params: &Value) -> Option<ActedOn> {
    let id = |value: &Value| value.as_str().and_then(|id| Uuid::parse_str(id).ok());
    match operation {
        "answer_workflow_run_hold" | "post_workflow_run_event" => {
            id(&params["path"]["id"]).map(ActedOn::Run)
        }
        "answer_pending_question" => id(&params["path"]["id"]).map(ActedOn::Question),
        "submit_turn" => id(&params["body"]["conversation_id"]).map(ActedOn::Conversation),
        "invoke_offered_reply_control" | "invoke_reply_control" => {
            id(&params["path"]["id"]).map(ActedOn::Conversation)
        }
        _ => None,
    }
}

/// Refuse the call of `tool` with `params` where the handler would refuse
/// it as the agent's own work, in the handler's words. A call that names
/// nothing stored is left to the handler.
pub(crate) async fn refuse_own_work(
    state: &AppState,
    tool: &str,
    params: &Value,
    context: &dyn ToolContext,
) -> Result<(), ToolError> {
    let Some(resource) = STAND_INS
        .into_iter()
        .find(|resource| resource.resource.kind() == tool)
    else {
        return Ok(());
    };
    if params["explain"] == true {
        return Ok(());
    }
    let Some(acted_on) = params[OPERATION]
        .as_str()
        .and_then(|operation| acted_on(operation, params))
    else {
        return Ok(());
    };
    let kind = resource.resource.kind();
    let caller: RouteCaller = AgentCaller::from_tool(kind, context)?.into();
    let failed = |error: swage_core::StorageError| {
        crate::tool::configuration_call_error(kind, ApiError::internal(error.to_string()))
    };
    let refusal = match acted_on {
        ActedOn::Run(id) => match state.storage.get_workflow_run(id).await.map_err(failed)? {
            Some(run) => stand_in::refuse_own_run(state, &caller, &run).await,
            None => Ok(()),
        },
        ActedOn::Question(id) => match state.storage.get_approval(id).await.map_err(failed)? {
            Some(question) => stand_in::refuse_own_work(state, &caller, question.session_id).await,
            None => Ok(()),
        },
        ActedOn::Conversation(id) => stand_in::refuse_sending_to_own_work(state, &caller, id).await,
    };
    refusal.map_err(|error| crate::tool::configuration_call_error(kind, error))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Every operation a session reviews because it stands in for the person
    /// names what it acts on somewhere this reads.
    #[test]
    fn each_act_in_the_persons_place_says_what_it_acts_on() {
        let id = Uuid::new_v4();
        let params = json!({ "path": { "id": id }, "body": { "conversation_id": id } });
        for resource in STAND_INS {
            for operation in resource.admits {
                assert!(acted_on(operation, &params).is_some(), "{operation}");
            }
        }
        let kinds = STAND_INS.map(|resource| resource.resource);
        assert_eq!(kinds, swage_tool::configuration::STAND_INS);
    }
}
