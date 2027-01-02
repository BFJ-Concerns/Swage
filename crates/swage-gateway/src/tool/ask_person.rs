//! The tool an agent asks the person with. What a call leaves of its
//! questions is `crate::agent_questions`'s, and every word the agent reads is
//! `crate::agent_questions::words`'s.

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use swage_core::ToolError;
use swage_protocol::client::agent_question::{QuestionWording, SuggestedAnswer};
use swage_storage::agent_questions::{Edit, EditFault, Refused};
use swage_tool::context::ToolContext;
use swage_tool::session_policy::CallEffect;
use swage_tool::tool::Audience;

use crate::agent_questions::words::{self, Entry, Refusal, TOOL};
use crate::agent_questions::{self, number_of};
use crate::tool::Tool;

pub struct AskPersonTool;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    #[serde(default)]
    ask: Vec<Asked>,
    #[serde(default)]
    change: Vec<Changed>,
    #[serde(default)]
    withdraw: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Asked {
    #[serde(default)]
    question: String,
    wait: bool,
    #[serde(default)]
    options: Vec<Choice>,
    #[serde(default)]
    multiple: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Changed {
    id: String,
    question: Option<String>,
    wait: Option<bool>,
    options: Option<Vec<Choice>>,
    multiple: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    #[serde(default)]
    label: String,
    #[serde(default)]
    description: String,
}

fn suggestions(options: Vec<Choice>) -> Vec<SuggestedAnswer> {
    options
        .into_iter()
        .map(|option| SuggestedAnswer {
            label: option.label,
            explanation: option.description,
        })
        .collect()
}

fn invalid(message: String) -> ToolError {
    ToolError::InvalidParameters {
        name: TOOL.into(),
        message,
    }
    .before_execution()
}

fn failed(message: impl Into<String>) -> ToolError {
    ToolError::ExecutionFailed {
        name: TOOL.into(),
        message: message.into(),
    }
}

/// The edits a call asks for, in the order `ask`, `change`, `withdraw`.
fn edits(call: Call) -> Result<Vec<Edit>, ToolError> {
    let named = |id: &str| {
        number_of(id).ok_or_else(|| invalid(words::refusal(&Refusal::UnknownId(id.trim()))))
    };
    let mut edits: Vec<Edit> = call
        .ask
        .into_iter()
        .map(|new| Edit::Ask {
            wording: QuestionWording {
                question: new.question,
                suggestions: suggestions(new.options),
                multiple: new.multiple,
            },
            wait: new.wait,
        })
        .collect();
    for change in call.change {
        edits.push(Edit::Revise {
            number: named(&change.id)?,
            question: change.question,
            suggestions: change.options.map(suggestions),
            multiple: change.multiple,
            wait: change.wait,
        });
    }
    for id in call.withdraw {
        edits.push(Edit::Withdraw {
            number: named(&id)?,
        });
    }
    if edits.is_empty() {
        return Err(invalid(words::refusal(&Refusal::NothingAsked)));
    }
    Ok(edits)
}

/// Why nothing was applied, with the question each edit named, or none where
/// it asked a new one.
fn refused(why: Refused, named: &[Option<String>]) -> ToolError {
    let Refused::Edit { at, fault } = why else {
        return invalid(words::refusal(&Refusal::BeingStopped));
    };
    let id = named[at].as_deref();
    // New questions come first, so a place among the edits is one in `ask`.
    let entry = id.map_or(Entry::New(at + 1), Entry::Change);
    let id = id.unwrap_or_default();
    let refusal = match &fault {
        EditFault::NoText => Refusal::NoQuestionText(entry),
        EditFault::Incomplete(option) => Refusal::OptionIncomplete(entry, option + 1),
        EditFault::LabelsAlike(label) => Refusal::LabelsAlike(entry, label),
        EditFault::NamedTwice => Refusal::NamedTwice(id),
        EditFault::Unknown => Refusal::UnknownId(id),
        EditFault::Answered => Refusal::AlreadyAnswered(id),
        EditFault::Withdrawn => Refusal::AlreadyWithdrawn(id),
        EditFault::Closed => Refusal::Closed(id),
        EditFault::RanOut => Refusal::RanOut(id),
        EditFault::CannotWaitAgain => Refusal::CannotWaitAgain(id),
    };
    invalid(words::refusal(&refusal))
}

#[async_trait]
impl Tool for AskPersonTool {
    fn name(&self) -> &str {
        TOOL
    }

    fn description(&self) -> &str {
        words::DESCRIPTION
    }

    fn parameters(&self) -> Value {
        words::parameters()
    }

    /// A schedule's run asks too: its question stays with the conversation it
    /// leaves. A helper or a worker puts what it lacks to whoever gave it the
    /// work.
    fn serves(&self, audience: Audience) -> bool {
        matches!(audience, Audience::Person | Audience::Schedule)
    }

    fn requires_call_order(&self) -> bool {
        // A later call can change what an earlier one asked.
        true
    }

    fn fixed_effect(&self) -> CallEffect {
        CallEffect::Observe
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let outside = "the person can be asked only within a turn";
        let state = super::require_gateway_state(ctx, TOOL, outside)?;
        let turn = ctx.turn_id().ok_or_else(|| failed(outside))?;
        let call: Call =
            serde_json::from_value(params).map_err(|error| invalid(error.to_string()))?;
        let edits = edits(call)?;
        let named: Vec<_> = edits
            .iter()
            .map(|edit| match edit {
                Edit::Ask { .. } => None,
                Edit::Revise { number, .. } | Edit::Withdraw { number } => {
                    Some(format!("q{number}"))
                }
            })
            .collect();
        let settled = agent_questions::ask(state, turn, ctx.tool_call_record_id(), edits)
            .await
            .map_err(|error| failed(error.to_string()))?
            .map_err(|why| refused(why, &named))?;
        let touched: Vec<_> = settled.iter().map(agent_questions::Settled::told).collect();
        Ok(Value::String(words::result(&touched)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Error text past a limit is cut before the model reads it, and what a
    /// refusal says to do next comes last.
    #[test]
    fn an_agent_reads_every_refusal_to_its_end() {
        let id = "q9999";
        for why in [
            Refusal::NothingAsked,
            Refusal::NoQuestionText(Entry::New(1)),
            Refusal::NoQuestionText(Entry::Change(id)),
            Refusal::OptionIncomplete(Entry::Change(id), 1),
            Refusal::LabelsAlike(Entry::Change(id), "Oak"),
            Refusal::NamedTwice(id),
            Refusal::UnknownId(id),
            Refusal::AlreadyAnswered(id),
            Refusal::AlreadyWithdrawn(id),
            Refusal::Closed(id),
            Refusal::RanOut(id),
            Refusal::CannotWaitAgain(id),
            Refusal::BeingStopped,
        ] {
            let whole = words::refusal(&why);
            let read = swage_agent::agent::format_tool_error_for_model(&invalid(whole.clone()));
            assert!(read.contains(&whole), "{} characters: {read}", whole.len());
        }
    }
}
