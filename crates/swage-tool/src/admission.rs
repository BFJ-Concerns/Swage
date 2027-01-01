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
//!   `ToolDispatcher::run_reviewed`, which hands the tool and arguments it
//!   is about to execute to the context's
//!   [`ToolContext::call_admission`](crate::context::ToolContext::call_admission)
//!   through [`Admission::hand_over`], before any of the work starts. A call
//!   a hook vetoed, a gate refused or a gate paused is never reported. The
//!   arguments are the ones the gates checked: an execution strategy
//!   resolves secret references after this point, in its own copy, so a
//!   resolved secret never reaches an admission.
//! - **Each handover asks whether the call may still start.** A hook, an
//!   approval or a place the call needs can take as long as the person does,
//!   and the reply that made the call can fail or be stopped meanwhile.
//!   Whoever queued the call says when it may start
//!   ([`Admission::while_open`]). Every handover asks, and so does an
//!   execution strategy after its own last wait ([`Admission::still_wanted`]).
//!   A call that came too late is withdrawn, and settles as cancelled and not
//!   run.
//! - **The context of a raised call carries one `Admission` for it.** Clones
//!   of the context share it, so the dispatch that follows an approval
//!   reports into the cell the paused dispatch left empty. A call a running
//!   tool makes on the session's behalf — from a Python program or a
//!   plugin — is raised under its own ID, and the gateway gives its context
//!   an `Admission` of its own; the running call's context does not hear of
//!   it.
//! - **A call with a record has the handover written onto it, by the
//!   admission.** Whoever opens the call's record makes its admission with
//!   [`Admission::recorded`], naming the raised call and where its record
//!   takes the handover ([`HandoverRecord`]). `hand_over` writes there what
//!   the call is handed over as wherever it differs from the call raised, so
//!   a call cut short — its turn stopped, its gateway gone — is settled from
//!   the same evidence whoever made it: the model, a Python program or a
//!   plugin.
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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use async_trait::async_trait;
use serde_json::Value;
use swage_core::ToolError;
use swage_protocol::client::conversation::{ToolExecution, ToolInvocation, ToolOutcome};
use swage_protocol::client::question::{AlsoOpens, QuestionSubject};

/// Where a raised call's record takes what the call was handed over as.
#[async_trait]
pub trait HandoverRecord: Send + Sync {
    /// Write `admitted` onto the call's record as what it is handed over as
    /// in place of the call raised, or with `None` that nothing of it is in
    /// execution now. A write that fails is the record's to report; the call
    /// goes on either way.
    async fn write(&self, admitted: Option<ToolInvocation>);
}

/// A raised call whose record takes its handover.
struct RecordedCall {
    raised: ToolInvocation,
    record: Arc<dyn HandoverRecord>,
    /// Whether the record holds a handover, so one the call no longer runs
    /// as is cleared.
    holds_handover: AtomicBool,
}

/// Something a question about a call says a yes opens as well.
#[derive(Debug, Clone)]
struct Told {
    opens: AlsoOpens,
    /// When the person said yes to that.
    allowed_at: Option<Instant>,
}

/// What a call would change, as the question about it says.
#[derive(Debug, Clone)]
struct ReviewedChange {
    change: Value,
    /// Whether the person was asked and said yes to it.
    allowed: bool,
}

struct BoundReview {
    subject: QuestionSubject,
    version: Option<InspectedCall>,
}

/// The subject names the grant. Even when two tools share a grant,
/// only the registered tool that inspected the call can execute it.
pub(crate) struct InspectedCall {
    pub target: String,
    pub note: String,
}

impl BoundReview {
    fn inspection(&self, target: &str, params: &Value) -> Option<&InspectedCall> {
        let QuestionSubject::ToolVersion { tool, .. } = &self.subject else {
            return None;
        };
        self.version.as_ref().filter(|call| {
            call.target == target
                && crate::operation::permission_name(target, params).is_ok_and(|key| key == tool)
        })
    }
}

/// The invocation one raised call was handed to execution as, shared between
/// the context the dispatcher reports to and the code that settles the call.
#[derive(Clone, Default)]
pub struct Admission {
    admitted: Arc<Mutex<Option<ToolInvocation>>>,
    review: Arc<Mutex<Option<BoundReview>>>,
    /// For a login review answered in person, its mark count at that yes.
    login_marks: Arc<Mutex<Option<u32>>>,
    /// What the questions about the call say.
    told: Arc<Mutex<Vec<Told>>>,
    change: Arc<Mutex<Option<ReviewedChange>>>,
    /// Whether the admitted invocation was withdrawn from execution: the
    /// call came back to wait and is kept for its next dispatch, but nothing
    /// of it runs until it is handed over again.
    withdrawn: Arc<AtomicBool>,
    recorded: Option<Arc<RecordedCall>>,
    may_start: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Admission")
            .field("admitted", &self.admitted())
            .field("review", &self.review())
            .field("login_marks", &self.login_marks)
            .field("told", &self.told)
            .field("change", &self.change)
            .field("withdrawn", &self.withdrawn.load(Ordering::SeqCst))
            .field("recorded", &self.recorded.is_some())
            .field("guarded", &self.may_start.is_some())
            .finish()
    }
}

impl Admission {
    /// Check the caller's permission to start again at each handover.
    pub fn while_open(mut self, may_start: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.may_start = Some(Arc::new(may_start));
        self
    }

    /// Whether the call may still start. One that waited past its caller's
    /// leave to start is withdrawn, and the error says that none of it ran.
    /// Whatever hands a call to its tool asks this last, after everything it
    /// waited for.
    pub async fn still_wanted(&self) -> Result<(), ToolError> {
        if self.may_start.as_ref().is_none_or(|open| open()) {
            return Ok(());
        }
        self.withdraw().await;
        Err(ToolError::Withdrawn)
    }

    /// Bind a resource-specific review to this call across its approval
    /// wait. A call reviewed more than once, by a hook and then by its
    /// tool's own requirement, is bound to the latest: each review reads the
    /// resource again.
    pub(crate) fn bind_review(&self, subject: QuestionSubject, version: Option<InspectedCall>) {
        let mut review = self.review.lock().unwrap_or_else(PoisonError::into_inner);
        if review.as_ref().map(|r| &r.subject) != Some(&subject) {
            self.set_login_marks(None);
        }
        *review = Some(BoundReview { subject, version });
    }

    pub(crate) fn review_note(&self, target: &str, params: &Value) -> Option<String> {
        let review = self.review.lock().unwrap_or_else(PoisonError::into_inner);
        Some(review.as_ref()?.inspection(target, params)?.note.clone())
    }

    /// A hook can ask before a later rewrite. Its inspection belongs
    /// only to the same target, grant and canonical arguments.
    pub(crate) fn version_allows(&self, target: &str, params: &Value) -> bool {
        let review = self.review.lock().unwrap_or_else(PoisonError::into_inner);
        review.as_ref().is_none_or(|review| match &review.subject {
            QuestionSubject::ToolVersion { arguments_hash, .. } => {
                review.inspection(target, params).is_some()
                    && *arguments_hash == swage_core::canonical_json_hash(params)
            }
            _ => true,
        })
    }

    /// Take note that the person was asked about this call and said yes. A
    /// call can pass its review with nobody asked, by an answer remembered
    /// earlier or in a turn nobody attends, which is not the same.
    pub fn allow(&self, login_marks: Option<u32>) {
        self.set_login_marks(login_marks);
        self.allow_what_was_told();
        if let Some(reviewed) = self.lock_change().as_mut() {
            reviewed.allowed = true;
        }
    }

    /// Have the call's review be of `change`, where what the call changes
    /// depends on what is stored as it is made. Each review reads it again,
    /// and a yes given before is not to what a later one finds.
    pub fn bind_change(&self, change: Option<Value>) {
        *self.lock_change() = change.map(|change| ReviewedChange {
            change,
            allowed: false,
        });
    }

    /// The change bound to this call's current review, whether or not the
    /// person has said yes to it yet.
    pub fn reviewed_change(&self) -> Option<Value> {
        self.lock_change()
            .as_ref()
            .map(|reviewed| reviewed.change.clone())
    }

    /// The change the person was asked about and said yes to. The tool that
    /// makes it checks that it is still the one the call comes to.
    pub fn allowed_change(&self) -> Option<Value> {
        self.lock_change()
            .as_ref()
            .filter(|reviewed| reviewed.allowed)
            .map(|reviewed| reviewed.change.clone())
    }

    fn lock_change(&self) -> std::sync::MutexGuard<'_, Option<ReviewedChange>> {
        self.change.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// As [`Self::allow`], where what they were asked about was the tool, and
    /// not yet the call's review.
    pub fn allow_what_was_told(&self) {
        for told in self.lock_told().iter_mut() {
            told.allowed_at.get_or_insert_with(Instant::now);
        }
    }

    /// Have the next question about this call say that a yes opens `more` as
    /// well.
    pub fn tell(&self, more: Vec<AlsoOpens>) {
        let mut told = self.lock_told();
        for opens in more {
            if !told.iter().any(|told| told.opens.allows(&opens)) {
                told.push(Told {
                    opens,
                    allowed_at: None,
                });
            }
        }
    }

    /// What the next question about this call says a yes opens as well: what
    /// no yes has opened yet.
    pub fn to_tell(&self) -> Vec<AlsoOpens> {
        let told = self.lock_told();
        told.iter()
            .filter(|told| told.allowed_at.is_none())
            .map(|told| told.opens.clone())
            .collect()
    }

    /// What the person was told a yes to this call opens as well, and said
    /// yes to, each with when they did.
    pub fn allowed_beside(&self) -> Vec<(AlsoOpens, Instant)> {
        let told = self.lock_told();
        told.iter()
            .filter_map(|told| Some((told.opens.clone(), told.allowed_at?)))
            .collect()
    }

    fn lock_told(&self) -> std::sync::MutexGuard<'_, Vec<Told>> {
        self.told.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn set_login_marks(&self, login_marks: Option<u32>) {
        *self
            .login_marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = login_marks;
    }

    /// A login the person allowed this call to enter, and its count then.
    pub fn allowed_login(&self) -> Option<(QuestionSubject, u32)> {
        let subject = self.review()?;
        let marks = *self
            .login_marks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Some((subject, marks?))
    }

    /// The execution strategy must check the resource still matches at use.
    pub fn review(&self) -> Option<QuestionSubject> {
        self.review
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|review| review.subject.clone())
    }

    /// The admission of a call raised as `raised_tool` with
    /// `raised_arguments`, whose handover is written onto its `record`.
    pub fn recorded(
        raised_tool: &str,
        raised_arguments: &Value,
        record: Arc<dyn HandoverRecord>,
    ) -> Self {
        Self {
            admitted: Arc::default(),
            review: Arc::default(),
            login_marks: Arc::default(),
            told: Arc::default(),
            change: Arc::default(),
            withdrawn: Arc::default(),
            may_start: None,
            recorded: Some(Arc::new(RecordedCall {
                raised: ToolInvocation {
                    tool: raised_tool.to_owned(),
                    arguments: raised_arguments.clone(),
                },
                record,
                holds_handover: AtomicBool::new(false),
            })),
        }
    }

    /// Hand the call to execution as `tool` with `arguments`: admit it, and
    /// write onto the call's record, where it has one, what it runs as in
    /// place of the call raised, before any of the work starts. A call whose
    /// caller's leave to start ended meanwhile is withdrawn instead.
    pub async fn hand_over(&self, tool: &str, arguments: &Value) -> Result<(), ToolError> {
        self.admit(tool, arguments);
        self.withdrawn.store(false, Ordering::SeqCst);
        if let Some(recorded) = &self.recorded {
            let replacement = self
                .admitted()
                .filter(|admitted| *admitted != recorded.raised);
            let held = recorded
                .holds_handover
                .swap(replacement.is_some(), Ordering::SeqCst);
            if replacement.is_some() || held {
                recorded.record.write(replacement).await;
            }
        }
        self.still_wanted().await
    }

    /// Withdraw the call from execution, and clear the handover from its
    /// record: the call came back from execution having done nothing and
    /// waits, so a call cut short now ran nothing and settles with no
    /// replacement. What it was admitted as is kept for its next dispatch.
    pub async fn withdraw(&self) {
        self.withdrawn.store(true, Ordering::SeqCst);
        if let Some(recorded) = &self.recorded
            && recorded.holds_handover.swap(false, Ordering::SeqCst)
        {
            recorded.record.write(None).await;
        }
    }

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
    /// call settled with `execution`: `Some` only where one was handed over
    /// and not withdrawn since, its tool or arguments differ from the raised
    /// ones, and the call was not refused. A withdrawn call waits having run
    /// nothing, whatever ends it. A refused call ran nothing — a tool that asks for a
    /// location from inside its execution is handed over before the person
    /// or the judge refuses it — so it settles with no replacement. This is
    /// the value a settled call records as `admitted_as`.
    pub fn admitted_as(
        &self,
        raised_tool: &str,
        raised_arguments: &Value,
        execution: &ToolExecution,
    ) -> Option<ToolInvocation> {
        if execution.outcome == ToolOutcome::Refused || self.withdrawn.load(Ordering::SeqCst) {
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

    /// A record that keeps every handover written to it.
    #[derive(Default)]
    struct Written(Mutex<Vec<Option<ToolInvocation>>>);

    #[async_trait]
    impl HandoverRecord for Written {
        async fn write(&self, admitted: Option<ToolInvocation>) {
            self.0.lock().unwrap().push(admitted);
        }
    }

    #[tokio::test]
    async fn a_recorded_call_has_what_it_runs_as_written_onto_its_record() {
        let record = Arc::new(Written::default());
        let admission = Admission::recorded("read", &json!({ "path": "a" }), record.clone());

        admission
            .hand_over("read", &json!({ "path": "a" }))
            .await
            .unwrap();
        assert!(
            record.0.lock().unwrap().is_empty(),
            "a call handed over as raised writes nothing"
        );

        admission
            .hand_over("read", &json!({ "path": "b" }))
            .await
            .unwrap();
        admission.withdraw().await;
        admission.withdraw().await;
        admission
            .hand_over("list", &json!({ "path": "a" }))
            .await
            .unwrap();
        admission
            .hand_over("read", &json!({ "path": "a" }))
            .await
            .unwrap();
        let invocation = |tool: &str, path: &str| {
            Some(ToolInvocation {
                tool: tool.into(),
                arguments: json!({ "path": path }),
            })
        };
        assert_eq!(
            *record.0.lock().unwrap(),
            [invocation("read", "b"), None, invocation("list", "a"), None],
            "a replacement is written, a withdrawal clears it once, and a later \
             handover as raised clears the one before it"
        );
        assert_eq!(
            admission.admitted(),
            Some(ToolInvocation {
                tool: "read".into(),
                arguments: json!({ "path": "a" }),
            })
        );
    }

    #[tokio::test]
    async fn a_withdrawn_call_cut_short_settles_with_no_replacement() {
        for admission in [
            Admission::default(),
            Admission::recorded(
                "read",
                &json!({ "path": "a" }),
                Arc::new(Written::default()),
            ),
        ] {
            admission
                .hand_over("read", &json!({ "path": "b" }))
                .await
                .unwrap();
            admission.withdraw().await;
            assert_eq!(
                admission.admitted_as(
                    "read",
                    &json!({ "path": "a" }),
                    &ToolExecution::cancelled(true)
                ),
                None,
                "a call stopped while it waits ran nothing"
            );
            assert!(admission.admitted().is_some(), "kept for its next dispatch");
            admission
                .hand_over("read", &json!({ "path": "b" }))
                .await
                .unwrap();
            assert!(
                admission
                    .admitted_as(
                        "read",
                        &json!({ "path": "a" }),
                        &ToolExecution::cancelled(true)
                    )
                    .is_some(),
                "handed over again, it runs as the replacement"
            );
        }
    }

    #[tokio::test]
    async fn an_unrecorded_call_is_admitted_alone() {
        let admission = Admission::default();
        admission
            .hand_over("read", &json!({ "path": "b" }))
            .await
            .unwrap();
        admission.withdraw().await;
        assert_eq!(
            admission.admitted().map(|admitted| admitted.tool),
            Some("read".into())
        );
    }

    /// A call can be handed over more than once, and wait for a person in
    /// between. Each time asks whether it is still wanted.
    #[tokio::test]
    async fn every_handover_asks_whether_the_call_may_still_start() {
        let open = Arc::new(AtomicBool::new(true));
        let asked = Arc::clone(&open);
        let admission = Admission::default().while_open(move || asked.load(Ordering::SeqCst));
        let arguments = json!({ "path": "b" });
        admission.hand_over("read", &arguments).await.unwrap();
        admission.withdraw().await;
        admission.hand_over("read", &arguments).await.unwrap();
        admission.withdraw().await;
        open.store(false, Ordering::SeqCst);
        let late = admission.hand_over("read", &arguments).await.unwrap_err();
        assert_eq!(late.execution(), ToolExecution::cancelled(false));
        assert_eq!(
            admission.admitted_as("read", &json!({ "path": "a" }), &late.execution()),
            None,
            "nothing ran in place of the call raised"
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
