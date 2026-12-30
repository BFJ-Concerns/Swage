//! What a person is asked to allow when a tool call is held for review, and
//! so what an answer they ask to be remembered allows afterwards.
//!
//! An ordinary question about a call has a subject
//! ([`QuestionSubject::ToolCall`]): the tool's registered name, and for a
//! tool that asks about each of its actions apart, the action the call
//! takes. An answer covers a later question only where the two subjects
//! are equal (`QuestionSubject::covers`), so the subject is the whole of
//! what an answer can be reused for.
//!
//! Where the arguments alone cannot identify what will change, implement
//! [`VersionReview`] and return `Some(self)` from [`Tool::version_review`].
//! The dispatcher binds the note and identity together before asking. A
//! later call repeats the inspection and looks up the resulting subject,
//! so an answer can outlive its call without trusting a path or a label.
//!
//! Most tools do one kind of thing and are asked about as a whole: allowing
//! `file_write` for a session allows every `file_write` call in it. A tool
//! whose one argument names an action can do things a person would answer
//! differently, such as pressing a button and typing into a field. Such a
//! tool names that argument in
//! [`Tool::approval_action_argument`](crate::tool::Tool::approval_action_argument),
//! and each of its actions is then asked about, answered and remembered on
//! its own:
//!
//! ```rust,ignore
//! // the tool's `Tool` implementation
//! fn approval_action_argument(&self) -> Option<&str> {
//!     Some("action")
//! }
//! ```
//!
//! A tool built from a declaration read at run time makes the same
//! declaration from what it was built from. A plugin's manifest names the
//! argument beside the tool's parameters (`action_argument`, in
//! `swage_plugin::manifest::ToolDeclaration`), and the tool the gateway
//! wraps it in returns the manifest's own string, which is why the name is
//! borrowed from the tool:
//!
//! ```rust,ignore
//! // the wrapper's `Tool` implementation
//! fn approval_action_argument(&self) -> Option<&str> {
//!     self.declaration.action_argument.as_deref()
//! }
//! ```
//!
//! That declaration is all a tool writes. The rest is here and in the
//! places that hold a review:
//!
//! - **[`approval_subject`] makes the ordinary subject of a call.** It
//!   reads the tool's declaration and the call's arguments. No caller
//!   builds a `QuestionSubject::ToolCall` for a call by hand, because a
//!   subject built from the name alone asks about, and remembers an answer
//!   for, the whole tool.
//! - **The subject is of the arguments the review saw.**
//!   `ToolDispatcher::dispatch` makes it after the call hook and
//!   `Tool::normalise_call`, from the same arguments `Tool::effect` and the
//!   permission review are given, and hands it on in
//!   `ToolError::RequiresApproval` beside the tool's name and those
//!   arguments. Whoever holds the review (the agent loop, a Python
//!   program's nested runtime, a plugin's reply action) asks about that
//!   subject and looks for a remembered answer to it. A gate that asks
//!   before the dispatcher has the call, such as a pre-tool hook's request,
//!   gets the subject from `ToolDispatcher::review_subject`.
//! - **Joined tools keep the grant's original subject** (see
//!   [`crate::operation`]). Other subjects use the registered name.
//!   The called name and arguments still travel
//!   beside the subject for the question's text, the call's record and its
//!   dispatch. The action is never folded into the name.
//! - **A tool asked about by action is never asked about as a whole.**
//!   Every call of such a tool gets a subject with an action, a call that
//!   names none included (see [`approval_subject`]). So no answer for the
//!   whole tool can be given for it, one that is stored all the same covers
//!   none of its questions, and a review configured for the tool by name is
//!   lifted by no remembered answer before the call's action is known.
//!   The same holds for a tool that declares a version review.
//!
//! What the declaration may name: one argument whose value is a string
//! that says what the call does, the same argument
//! [`without_ignored_arguments`](crate::normalisation::without_ignored_arguments)
//! takes as `action_argument`. The value is compared exactly, so a tool
//! whose schema lists its actions asks about exactly those.
//! `swage_core::action_argument::listed_actions` reads that list from a
//! tool's schema, and says what a schema must hold to list its actions. A
//! plugin's manifest is refused unless its tool's schema does; a built-in's
//! declaration is its author's to keep true of its schema.

use async_trait::async_trait;
use serde_json::Value;
use swage_core::ToolError;
use swage_protocol::client::{question::QuestionSubject, resource::Resource};

use crate::context::ToolContext;
use crate::tool::Tool;

/// A tool that can only describe a call by inspecting what it will act on.
/// Implement this on gateway tools ([`Tool::requires_device_execution`] true).
/// Inspect without changing anything. Return `None` only for actions with
/// ordinary reviews.
/// If the inspection fails, return the error so no broader question is asked.
#[async_trait]
pub trait VersionReview: Send + Sync {
    async fn inspect(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError>;
}

/// Two accounts of one inspection. Only the digest goes into the subject.
/// Include every input to the change in `identity`, including any state
/// compared against. Keep display wording out of it. At execution compare
/// [`ToolContext::reviewed_version`] with `swage_core::canonical_json_hash`
/// of the identity of the copy actually used, before making any change.
pub struct ReviewedVersion {
    pub(crate) digest: String,
    pub(crate) note: String,
}

impl ReviewedVersion {
    pub fn new(identity: &Value, note: String) -> Self {
        Self {
            digest: swage_core::canonical_json_hash(identity),
            note,
        }
    }
}

/// The subject of an approval question about a call of `tool` with
/// `params`, where `params` are the arguments the review is of: after any
/// hook rewrite and `Tool::normalise_call`.
///
/// A tool that declares no action argument is asked about as a whole. A
/// tool that declares one is asked about the action that argument names. A
/// call of such a tool that names no action, or names it with something
/// other than a listed string, is asked about as the empty action: its schema
/// decides whether it runs, and an answer to it covers no call that names
/// an action.
///
/// A call that changes what holds an agent ([`Tool::changes_limits`]) is
/// asked about as that, whichever tool makes it, so that no answer about the
/// tool allows it.
pub fn approval_subject(tool: &dyn Tool, params: &Value) -> QuestionSubject {
    if tool.changes_limits(params) {
        return QuestionSubject::for_resource(&Resource::the_limits());
    }
    if let Ok(Some(op)) = crate::operation::select(tool.name(), params) {
        return QuestionSubject::ToolCall {
            tool: op.grant.name.to_owned(),
            action: op.action.map(str::to_owned),
        };
    }
    let action = tool.approval_action_argument().map(|argument| {
        params
            .get(argument)
            .and_then(Value::as_str)
            .filter(|action| {
                swage_core::action_argument::listed_actions(&tool.parameters(), argument)
                    .is_ok_and(|listed| listed.contains(action))
            })
            .unwrap_or_default()
            .to_owned()
    });
    QuestionSubject::ToolCall {
        tool: tool.name().to_owned(),
        action,
    }
}

/// Whether calls of `tool` are asked about action by action, so that no
/// answer covers every call of it. A review that is decided from the
/// tool's name, before any call exists, stays in force for such a tool
/// whatever has been remembered.
pub fn asked_about_by_action(tool: &dyn Tool) -> bool {
    tool.approval_action_argument().is_some() || crate::operation::grant(tool.name()).is_some()
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;
    use swage_core::ToolError;

    use super::*;
    use crate::context::ToolContext;

    /// A tool that acts on a page, asked about one action at a time.
    struct PageAct;

    #[async_trait]
    impl Tool for PageAct {
        fn name(&self) -> &str {
            "page_act"
        }
        fn description(&self) -> &str {
            "Acts on the page."
        }
        fn approval_action_argument(&self) -> Option<&str> {
            Some("action")
        }
        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "action": { "enum": ["click", "type"] },
                    "ref": { "type": "string" },
                    "text": { "type": "string" }
                },
                "required": ["action", "ref"]
            })
        }
        async fn execute(
            &self,
            _params: Value,
            _ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            Ok(Value::Null)
        }
    }

    /// A tool asked about as a whole: it declares nothing.
    struct Note;

    #[async_trait]
    impl Tool for Note {
        fn name(&self) -> &str {
            "note"
        }
        fn description(&self) -> &str {
            "Keeps a note."
        }
        fn parameters(&self) -> Value {
            json!({"type": "object", "properties": {"action": {"type": "string"}}})
        }
        async fn execute(
            &self,
            _params: Value,
            _ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            Ok(Value::Null)
        }
    }

    fn action(action: &str) -> QuestionSubject {
        QuestionSubject::ToolCall {
            tool: "page_act".into(),
            action: Some(action.into()),
        }
    }

    #[test]
    fn a_tool_that_declares_nothing_is_asked_about_as_a_whole() {
        assert!(!asked_about_by_action(&Note));
        assert_eq!(
            approval_subject(&Note, &json!({"action": "append"})),
            QuestionSubject::ToolCall {
                tool: "note".into(),
                action: None,
            }
        );
    }

    #[test]
    fn a_call_is_asked_about_by_the_action_it_names_and_the_registered_name() {
        assert!(asked_about_by_action(&PageAct));
        assert_eq!(
            approval_subject(&PageAct, &json!({"action": "click", "ref": "e4"})),
            action("click")
        );
        // The other arguments are shown with the question and are no part
        // of what an answer is about.
        assert_eq!(
            approval_subject(&PageAct, &json!({"action": "click", "ref": "e9"})),
            action("click")
        );
    }

    #[test]
    fn an_answer_for_one_action_covers_its_repeat_and_no_other_action() {
        let allowed = approval_subject(&PageAct, &json!({"action": "click", "ref": "e4"}));
        let repeat = approval_subject(&PageAct, &json!({"action": "click", "ref": "e9"}));
        let other = approval_subject(&PageAct, &json!({"action": "type", "ref": "e4"}));
        assert!(allowed.covers(&repeat));
        assert!(!allowed.covers(&other));
    }

    #[test]
    fn an_answer_for_the_whole_tool_covers_no_call_of_a_tool_asked_about_by_action() {
        let whole = QuestionSubject::ToolCall {
            tool: "page_act".into(),
            action: None,
        };
        for params in [
            json!({"action": "click", "ref": "e4"}),
            json!({"ref": "e4"}),
            json!({"action": 3}),
            Value::Null,
        ] {
            assert!(
                !whole.covers(&approval_subject(&PageAct, &params)),
                "{params}"
            );
        }
    }

    /// A dispatcher whose grants reach `page_act` and review each call.
    fn reviewing_dispatcher() -> crate::dispatch::ToolDispatcher {
        use std::sync::Arc;

        let mut registry = crate::registry::ToolRegistry::new();
        registry.register(Arc::new(PageAct)).expect("registered");
        crate::dispatch::ToolDispatcher::new(
            Arc::new(registry),
            crate::permission::PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![crate::permission::RequireApprovalEntry {
                    tool_name: "page_act".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            Arc::new(crate::rate_limit::RateLimiter::new()),
            crate::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        )
    }

    #[tokio::test]
    async fn a_paused_call_reports_its_action_beside_the_registered_name() {
        let dispatcher = reviewing_dispatcher();
        let ctx = crate::context::MockToolContext::new("agent", "session");
        let click = json!({"action": "click", "ref": "e4"});

        let paused = dispatcher
            .dispatch("page_act", click.clone(), &ctx, "agent")
            .await
            .expect_err("the review pauses the call");
        let ToolError::RequiresApproval { call } = paused else {
            panic!("the review pauses the call: {paused:?}");
        };
        let swage_core::PausedCall {
            name,
            arguments,
            subject,
            ..
        } = *call;
        assert_eq!(name, "page_act");
        assert_eq!(arguments, click);
        assert_eq!(subject, action("click"));

        // A gate that asks before the dispatcher has the call is given the
        // same subject, and a name the registry does not hold is asked
        // about as a whole.
        assert_eq!(dispatcher.approval_subject("page_act", &click), subject);
        assert_eq!(
            dispatcher.approval_subject("absent", &click),
            QuestionSubject::ToolCall {
                tool: "absent".into(),
                action: None,
            }
        );
    }

    #[test]
    fn a_call_that_names_no_action_shares_its_answer_with_no_action() {
        let unnamed = approval_subject(&PageAct, &json!({"ref": "e4"}));
        assert_eq!(unnamed, action(""));
        assert_eq!(approval_subject(&PageAct, &json!({"action": 3})), unnamed);
        assert_eq!(
            approval_subject(&PageAct, &json!({"action": "unlisted input"})),
            unnamed
        );
        assert!(!unnamed.covers(&action("click")));
    }
}
