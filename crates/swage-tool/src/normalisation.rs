//! The canonical form a tool gives the arguments of a call.
//!
//! A model does not always send a call in the form the tool's schema asks
//! for. A provider adapter may send the model a reduced form of the schema,
//! and a model may fill every declared argument whichever action it means,
//! so a call that could only mean one thing arrives carrying arguments that
//! action never reads. A tool that can say which those are declares them in
//! [`Tool::ignored_arguments`](crate::tool::Tool::ignored_arguments) for both
//! normalisation and help. Most tools have no such arguments and keep the default, which
//! returns the arguments unchanged.
//!
//! Where it runs, and what sees its result:
//!
//! - **`ToolDispatcher::dispatch` normalises once**, after the call hook has
//!   had the call and the registry has found the tool the call then names,
//!   and before every check. It is the tool's own behaviour and needs no
//!   hook, so a dispatcher with no call hook normalises as a turn's does.
//! - **Every check is of the normalised arguments**: `Tool::effect` and the
//!   permission review, the approval question a gate raises
//!   (`ToolError::RequiresApproval` carries them), the schema,
//!   `Tool::validate_call` and `Tool::execute`. Nothing that decides or runs
//!   a call sees the arguments as raised.
//! - **`ToolDispatcher::dispatch_approved` does not normalise.** It runs the
//!   call a gate reported or an admission holds, which is already in
//!   canonical form, so what a person approved is exactly what runs.
//! - **The record keeps both.** A call's record opens with the call as
//!   raised, which is also what history replays to the provider. The
//!   normalised arguments are what the dispatcher reports as handed to
//!   execution, so a call that ran with fewer arguments than it was raised
//!   with settles with them under `admitted_as` ([`crate::admission`]), as
//!   a call a hook rewrote does. A normalised call a gate refused settles
//!   as raised with its refusal. Nothing else records a normalisation.
//!
//! What an implementation may do:
//!
//! - **It only discards, and only what the call's action never reads.** An
//!   argument belongs on the discard list when the action's result is the
//!   same whatever that argument holds. An argument the action does read
//!   reaches validation as it was sent: normalisation never supplies,
//!   corrects or reinterprets a value, because a refusal that says what to
//!   change teaches the model the call and a silent repair hides the
//!   mistake from it and from the record's reader.
//! - **It leaves what it does not recognise.** An argument the tool does not
//!   declare, an action it does not know and arguments that are not an
//!   object are returned as they came, for the schema to refuse.
//! - **It is a pure function of the arguments.** No I/O, no context and no
//!   state, and the same arguments always give the same result, since a call
//!   may be dispatched more than once. Normalising a normalised call changes
//!   nothing.
//!
//! The common case is a tool whose one argument names an action, with the
//! other arguments each read by some actions and not others: a `list` that
//! reads nothing, beside an `update` that reads the rest. Such a tool
//! declares the arguments each action ignores beside its schema, and
//! normalises with [`without_ignored_arguments`]:
//!
//! ```rust,ignore
//! // definition.rs, beside `parameters()`
//! pub(super) const IGNORED: &[IgnoredArguments] = &[IgnoredArguments {
//!     action: "list",
//!     arguments: &["id", "label"],
//! }];
//!
//! // the tool's `Tool` implementation
//! fn ignored_arguments(&self) -> &[IgnoredArguments] {
//!     definition::IGNORED
//! }
//! ```
//!
//! The schema stays as strict as it was. It describes the canonical call,
//! so an action that takes no other argument still says so there, and the
//! tool's own tests dispatch a canonical call, a padded one and a call of
//! each action that reads its arguments.

use serde_json::Value;

/// The arguments one action of a tool never reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IgnoredArguments {
    /// The action, as the argument that names it holds it.
    pub action: &'static str,
    /// The tool's declared arguments that make no difference to this action,
    /// whatever they hold.
    pub arguments: &'static [&'static str],
}

/// `params` without the arguments its action ignores.
///
/// `action_argument` is the argument that names the action. Where it names
/// an action listed in `ignored`, that entry's arguments are removed and
/// every other argument is kept, an undeclared one included. Arguments that
/// are not an object, or that name no listed action, are returned unchanged.
pub fn without_ignored_arguments(
    mut params: Value,
    action_argument: &str,
    ignored: &[IgnoredArguments],
) -> Value {
    let Some(fields) = params.as_object_mut() else {
        return params;
    };
    let action = fields.get(action_argument).and_then(Value::as_str);
    let Some(entry) = ignored.iter().find(|entry| Some(entry.action) == action) else {
        return params;
    };
    for argument in entry.arguments {
        fields.remove(*argument);
    }
    params
}

/// A joined tool can already have the fields of a single action, for
/// example from its tagged request type. Drop only the *other* fields of
/// the complete schema. Leave undeclared names for validation.
pub fn retain_action_arguments(params: &mut Value, schema: &Value, reads: impl Fn(&str) -> bool) {
    if let Some(fields) = params.as_object_mut() {
        fields.retain(|key, _| schema["properties"].get(key).is_none() || reads(key));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const IGNORED: &[IgnoredArguments] = &[
        IgnoredArguments {
            action: "list",
            arguments: &["id", "label"],
        },
        IgnoredArguments {
            action: "read",
            arguments: &["label"],
        },
    ];

    fn normalised(params: Value) -> Value {
        without_ignored_arguments(params, "action", IGNORED)
    }

    #[test]
    fn an_action_s_ignored_arguments_are_discarded_whatever_they_hold() {
        assert_eq!(
            normalised(json!({ "action": "list", "id": "", "label": "List" })),
            json!({ "action": "list" })
        );
        assert_eq!(
            normalised(json!({ "action": "read", "id": "a", "label": "" })),
            json!({ "action": "read", "id": "a" }),
            "an argument the action reads is kept as sent"
        );
    }

    #[test]
    fn an_action_with_no_entry_keeps_every_argument() {
        let update = json!({ "action": "update", "id": "", "label": "" });
        assert_eq!(normalised(update.clone()), update);
    }

    #[test]
    fn what_is_not_recognised_is_left_for_validation() {
        assert_eq!(
            normalised(json!({ "action": "list", "id": "", "colour": "red" })),
            json!({ "action": "list", "colour": "red" }),
            "an undeclared argument stays, so the schema still refuses it"
        );
        for unrecognised in [
            json!({ "action": "delete", "id": "a" }),
            json!({ "action": 1, "id": "a" }),
            json!({ "id": "a" }),
            json!(["list"]),
            Value::Null,
        ] {
            assert_eq!(normalised(unrecognised.clone()), unrecognised);
        }
    }

    #[test]
    fn normalising_a_normalised_call_changes_nothing() {
        let once = normalised(json!({ "action": "list", "id": "", "label": "" }));
        assert_eq!(normalised(once.clone()), once);
    }
}
