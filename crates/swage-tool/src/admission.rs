//! What a raised tool call was handed to execution as.
//!
//! A model raises a call under a call ID. On its way to execution a hook may
//! replace its tool or its arguments, the tool may discard arguments the
//! call's action never reads (`crate::normalisation`), a gate may refuse it,
//! and a gate may pause it for a person's answer, after which it is
//! dispatched again. The
//! call's record opens with the call as raised, which is also what history
//! replays to the provider. An [`Admission`] holds the other half of the
//! account: the invocation that passed every gate and was handed to
//! execution.
//!
//! The parts, and who holds each:
//!
//! - **The call ID is the raised call's and never changes.** A rewrite
//!   replaces the tool and the arguments, never the ID, and an approved call
//!   is dispatched again under the same ID. [`ToolInvocation`] has no ID of
//!   its own, so nothing here can name a call by any other.
//! - **The dispatcher reports the handover, in one place.** Every dispatch
//!   that gets as far as execution passes through
//!   `ToolDispatcher::run_reviewed`, which calls
//!   [`ToolContext::admitted_to_execution`](crate::context::ToolContext::admitted_to_execution)
//!   with the tool and arguments it is about to execute. A call a hook
//!   vetoed, a gate refused or a gate paused is never reported. The
//!   arguments are the ones the gates checked: an execution strategy
//!   resolves secret references after this point, in its own copy, so a
//!   resolved secret never reaches an admission.
//! - **The context of a raised call carries one `Admission` for it** and
//!   passes each report to [`Admission::admit`]. Clones of the context share
//!   it, so the dispatch that follows an approval reports into the cell the
//!   paused dispatch left empty. A call a running tool makes on the
//!   session's behalf — from a Python program or a plugin — is raised under
//!   its own ID, and the gateway gives its context an `Admission` of its
//!   own; the running call's context does not hear of it.
//! - **Whoever settles the call holds the raised call** and reads
//!   [`Admission::admitted_as`] against it. The answer goes into the call's
//!   record and its closing event beside the execution outcome, in a field
//!   named `admitted_as`, and is masked as the raised arguments are. Nothing
//!   bounds the size of either.
//!
//! Whether the admitted call then started, finished or failed is not this
//! record's to say: `ToolExecution` carries that. Together they separate the
//! cases a reader needs: a rewrite that ran has `admitted_as` and an
//! execution that started; a rewrite a gate refused has no `admitted_as` and
//! a refused execution, and so has a rewrite handed over that then asked for
//! a location it was refused; a call that ran as raised has no `admitted_as`
//! and an execution that started. A call whose tool discarded some of its
//! arguments reads as a rewrite of its arguments does.

use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;
use swage_protocol::client::conversation::{ToolExecution, ToolInvocation, ToolOutcome};

/// The invocation one raised call was handed to execution as, shared between
/// the context the dispatcher reports to and the code that settles the call.
#[derive(Debug, Clone, Default)]
pub struct Admission {
    admitted: Arc<Mutex<Option<ToolInvocation>>>,
}

impl Admission {
    /// Record the invocation being handed to execution.
    ///
    /// A call can be admitted more than once: a tool that asks for a location
    /// from inside its execution is dispatched again once the person answers.
    /// The latest admission is the one the call's result belongs to, so it
    /// replaces any earlier one.
    pub fn admit(&self, tool: &str, arguments: &Value) {
        *self.lock() = Some(ToolInvocation {
            tool: tool.to_owned(),
            arguments: arguments.clone(),
        });
    }

    /// The invocation handed to execution, or `None` where no dispatch of
    /// the call passed every gate.
    pub fn admitted(&self) -> Option<ToolInvocation> {
        self.lock().clone()
    }

    /// The invocation handed to execution in place of the raised call, for a
    /// call settled with `execution`: `Some` only where one was handed over,
    /// its tool or arguments differ from the raised ones, and the call was
    /// not refused. A refused call ran nothing — a tool that asks for a
    /// location from inside its execution is handed over before the person
    /// or the judge refuses it — so it settles with no replacement. This is
    /// the value a settled call records as `admitted_as`.
    pub fn admitted_as(
        &self,
        raised_tool: &str,
        raised_arguments: &Value,
        execution: &ToolExecution,
    ) -> Option<ToolInvocation> {
        if execution.outcome == ToolOutcome::Refused {
            return None;
        }
        self.admitted().filter(|admitted| {
            admitted.tool != raised_tool || admitted.arguments != *raised_arguments
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<ToolInvocation>> {
        self.admitted.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `invocation` with each value in `secrets` masked, as a carrier masks the
/// raised call's arguments before it records or sends an `admitted_as`.
pub fn masked(
    mut invocation: ToolInvocation,
    secrets: &swage_core::RegisteredSecretValues,
) -> ToolInvocation {
    secrets.mask(&mut invocation.tool);
    let mut arguments = invocation.arguments.to_string();
    if secrets.mask(&mut arguments) {
        invocation.arguments = serde_json::from_str(&arguments).unwrap_or(Value::String(arguments));
    }
    invocation
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_call_handed_over_as_raised_has_no_replacement() {
        let admission = Admission::default();
        assert_eq!(admission.admitted(), None);
        assert_eq!(
            admission.admitted_as("read", &json!({ "path": "a" }), &ToolExecution::succeeded()),
            None
        );

        admission.admit("read", &json!({ "path": "a" }));

        assert_eq!(
            admission.admitted(),
            Some(ToolInvocation {
                tool: "read".into(),
                arguments: json!({ "path": "a" }),
            })
        );
        assert_eq!(
            admission.admitted_as("read", &json!({ "path": "a" }), &ToolExecution::succeeded()),
            None
        );
    }

    #[test]
    fn a_replaced_tool_or_replaced_arguments_is_what_the_call_was_admitted_as() {
        let admission = Admission::default();
        admission.admit("read", &json!({ "path": "b" }));
        assert_eq!(
            admission.admitted_as("read", &json!({ "path": "a" }), &ToolExecution::succeeded()),
            Some(ToolInvocation {
                tool: "read".into(),
                arguments: json!({ "path": "b" }),
            }),
            "replaced arguments under the same tool are a replacement"
        );

        admission.admit("list", &json!({ "path": "a" }));
        assert_eq!(
            admission
                .admitted_as("read", &json!({ "path": "a" }), &ToolExecution::failed())
                .map(|admitted| admitted.tool),
            Some("list".into()),
            "the latest admission is the one the call settles with"
        );
    }

    #[test]
    fn a_refused_call_settles_with_no_replacement() {
        let admission = Admission::default();
        admission.admit("read", &json!({ "path": "b" }));

        assert_eq!(
            admission.admitted_as("read", &json!({ "path": "a" }), &ToolExecution::refused()),
            None,
            "a call refused after it was handed over ran nothing"
        );
        assert!(
            admission
                .admitted_as(
                    "read",
                    &json!({ "path": "a" }),
                    &ToolExecution::cancelled(false)
                )
                .is_some(),
            "a call cancelled after it was handed over keeps what it was handed over as"
        );
    }

    #[test]
    fn clones_share_one_admission() {
        let held_by_settlement = Admission::default();
        let held_by_context = held_by_settlement.clone();

        held_by_context.admit("read", &json!({}));

        assert!(held_by_settlement.admitted().is_some());
    }
}
