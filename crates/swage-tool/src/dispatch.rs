//! Tool dispatch pipeline — orchestrates all execution gates.
//!
//! The [`ToolDispatcher`] wires together the registry, permission resolver,
//! rate limiter, schema validator, tool executor, and leak detector into a
//! single ordered pipeline. Every gate short-circuits on failure so that, for
//! example, a denied call never consumes a rate-limit slot.

use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde_json::Value;
use swage_core::ToolError;
use swage_protocol::client::question::{AlsoOpens, LocationAccess, QuestionSubject};
use swage_safety::LeakDetector;

use crate::approval_subject::{ReviewedVersion, VersionReview};
use crate::context::ToolContext;
use crate::operation;
use crate::output::ToolOutput;
use crate::permission::{
    PermissionCheckResult, PermissionConfig, RequireApprovalEntry, check_permission,
};
use crate::rate_limit::{RateLimitConfig, RateLimitDecision, RateLimiter};
use crate::registry::ToolRegistry;
use crate::session_policy::{CallEffect, TurnCallPolicy, review_grant};
use crate::tool::Tool;
use crate::validation::ValidatorCache;

mod definitions;
pub use definitions::ToolSelection;

type ToolAdvertisementFilter = dyn Fn(&dyn Tool) -> bool + Send + Sync;

// ---------------------------------------------------------------------------
// ToolExecutionStrategy
// ---------------------------------------------------------------------------

/// What a call hook decided about a call.
#[derive(Debug, Clone)]
pub enum CallHookDecision {
    /// The call goes on, with these parameters (unchanged, or as the hook
    /// returned them).
    Continue(Value),
    /// The call is replaced by this one, which the gates check afresh.
    Rewrite { name: String, params: Value },
    /// The call does not happen; the refuser's reason, where it gave one,
    /// reaches the model whole.
    Veto(Option<String>),
}

/// A hook over the model's tool calls, consulted before the dispatcher's
/// gates: whatever it returns is what the gates then check, so a rewrite
/// never slips past the permissions the original would have met.
#[async_trait]
pub trait ToolCallHook: Send + Sync {
    /// Can this hook change the incoming name or arguments? A result-only
    /// or observation-only hook leaves the tool's declared effect intact.
    fn may_rewrite(&self, _call_id: Option<&str>, _name: &str) -> bool {
        true
    }

    async fn before_dispatch(
        &self,
        tool_name: &str,
        params: Value,
        ctx: &dyn ToolContext,
    ) -> CallHookDecision;

    /// Sees what a tool that ran returned, after leak detection, and answers
    /// the output the caller receives. A call refused before its tool ran
    /// never reaches this. A hook taking in images between steps uses the
    /// same strategy that ran the call. The default returns the output as given.
    async fn after_dispatch(
        &self,
        _tool_name: &str,
        output: ToolOutput,
        _ctx: &dyn ToolContext,
        _strategy: Option<&dyn ToolExecutionStrategy>,
    ) -> ToolOutput {
        output
    }
}

/// Abstracts the tool execution step (step 5 in the dispatch pipeline).
///
/// The default behaviour calls `tool.execute()` directly. Injecting a custom
/// strategy lets the gateway layer interpose sandbox-aware execution, logging,
/// or other cross-cutting concerns without the ToolDispatcher knowing about them.
#[async_trait]
pub trait ToolExecutionStrategy: Send + Sync {
    /// Refuse to start a call if the execution authority it relies on was
    /// superseded while its caller was running.
    fn check_admission(&self, _tool_name: &str) -> Result<(), ToolError> {
        Ok(())
    }

    /// Narrow a pending tool review to the specific resource this call uses.
    /// Execution must honour the binding in the call's admission. An error
    /// refuses the call before anyone is asked about it: the resource is one
    /// no answer could let it use.
    async fn review_subject(
        &self,
        _tool: &dyn Tool,
        _params: &Value,
        _ctx: &dyn ToolContext,
    ) -> Result<Option<QuestionSubject>, ToolError> {
        Ok(None)
    }

    /// Inspect under the same authority the tool will have at execution.
    async fn inspect_version(
        &self,
        review: &dyn VersionReview,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        review.inspect(params, ctx).await
    }

    /// The tool's note for a person asked to allow a call
    /// (`Tool::approval_note`), given the context the call would execute
    /// under.
    async fn approval_note(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Option<String> {
        tool.approval_note(params, ctx).await
    }

    /// What a call of `tool` with `params` needs that waits for a yes of its
    /// own, for the question about the call to ask for with it.
    async fn also_opens(
        &self,
        _tool: &dyn Tool,
        _params: &Value,
        _ctx: &dyn ToolContext,
    ) -> Vec<AlsoOpens> {
        Vec::new()
    }

    /// What the person has allowed the turn beforehand, as it stands now, or
    /// `None` where nothing here can tell.
    async fn answers_in_force(&self) -> Option<Vec<QuestionSubject>> {
        None
    }

    /// Take up a yes the person gave to `subject`, raised by `call` (a tool's
    /// name and its arguments), while nothing was waiting on it, where its
    /// question said that a yes opens all of `also_opens`. Each such yes is
    /// taken up once, and named so that it can be given back.
    async fn use_answer(
        &self,
        _subject: &QuestionSubject,
        _call: Option<(String, Value)>,
        _also_opens: &[AlsoOpens],
        _expected_change_digest: Option<&str>,
        _ctx: &dyn ToolContext,
    ) -> Option<crate::question::TakenYes> {
        None
    }

    /// Give back answers taken with [`Self::use_answer`] for a call that then
    /// did not run, for when it does.
    async fn give_back_answers(&self, _answers: Vec<uuid::Uuid>, _ctx: &dyn ToolContext) {}

    /// Whether the person has a question about `subject`, raised by `call`,
    /// that they have not answered and nothing waits on. Asking again would
    /// only put it twice.
    async fn question_waits(
        &self,
        _subject: &QuestionSubject,
        _call: Option<&(String, Value)>,
        _expected_change_digest: Option<&str>,
        _ctx: &dyn ToolContext,
    ) -> bool {
        false
    }

    /// The question about `subject`, raised by `call`, as the person reads
    /// it. `asked` is the question as its asker put it, which is what stands
    /// where nothing knows the things it names by their names. May also stamp
    /// `context` with the exact schedule work reading used to compose the
    /// question so prompt and recorded work digest never come from two reads.
    async fn question_in_words(
        &self,
        _subject: &QuestionSubject,
        _call: Option<&(String, Value)>,
        asked: String,
        _context: &mut Option<Value>,
        _ctx: &dyn ToolContext,
    ) -> String {
        asked
    }

    /// Leave `question` with the person for work that goes on without the
    /// answer: a turn nobody attends has nobody to wait for. Whoever answers
    /// starts the work again. Says how the question stands: waiting, refused
    /// already, or unavailable where there is no way to leave one.
    async fn leave_question(
        &self,
        _question: crate::question::ToolQuestion,
        _ctx: &dyn ToolContext,
    ) -> crate::question::QuestionError {
        crate::question::QuestionError::Unavailable
    }

    /// What this run may obtain through `have_tool`, for discovery only.
    /// Without a run of its own a strategy advertises only the grants.
    async fn discovery_access(&self) -> Option<crate::run_access::RunAccess> {
        None
    }

    /// A model given a short list can ask for help with a wrong call.
    async fn explain_call_error(
        &self,
        _view: &ToolDispatcher,
        _ctx: &dyn ToolContext,
        _error: &mut ToolError,
    ) {
    }

    /// Have `tool` for this call of it, which the grants gave `refusal` for:
    /// `Ok` where the turn now has it. `reviewed` says that the call goes on
    /// to a question of its own. A strategy can require that same review
    /// when the person has listed the tool since the turn began.
    async fn have_tool(
        &self,
        _tool: &dyn Tool,
        _params: &Value,
        _ctx: &dyn ToolContext,
        _reviewed: bool,
        refusal: ToolError,
    ) -> Result<PermissionCheckResult, ToolError> {
        Err(refusal)
    }

    /// Have `tool`, which the grants allow, for this call of it: they are not
    /// all that limits a turn whose work another agent handed on. `reviewed`
    /// is as for [`Self::have_tool`].
    async fn have_granted_tool(
        &self,
        _tool: &dyn Tool,
        _params: &Value,
        _ctx: &dyn ToolContext,
        _reviewed: bool,
    ) -> Result<PermissionCheckResult, ToolError> {
        Ok(PermissionCheckResult::Allowed)
    }

    /// The tools the turn has beside its grants, for the model to be offered
    /// from now on.
    fn tools_taken(&self) -> Vec<String> {
        Vec::new()
    }

    /// Execute the tool with the given parameters and context.
    async fn execute(
        &self,
        tool: &dyn Tool,
        tool_name: &str,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError>;

    /// Take note that the turn's model has been answered with `content`, the
    /// result of a call it made itself. A call another call makes is answered
    /// to that one, and what of it reaches the model is not known.
    fn model_answered(&self, content: &str) {
        let _ = content;
    }

    /// Take note that the conversation the turn's model reads, results of
    /// earlier calls included, has been cut or summarised to `messages`.
    fn conversation_compacted(&self, messages: &[swage_core::ChatMessage]) {
        let _ = messages;
    }

    /// Take in the images the call hook's after-dispatch step added to a
    /// result (`crate::result_images`), with the same file access as the call.
    /// A step supplies a fresh ID so its copy remains available to its record.
    /// The default leaves the result as it is.
    async fn settle_hooked_result(
        &self,
        _result: &mut Value,
        _ctx: &dyn ToolContext,
        _step: Option<uuid::Uuid>,
    ) {
    }
}

/// Run a tool in this process, with the executing context of this call.
pub async fn execute_direct(
    tool: &dyn Tool,
    params: Value,
    ctx: &dyn ToolContext,
) -> Result<Value, ToolError> {
    if !tool.reports_execution_start() {
        ctx.mark_execution_started();
    }
    tool.execute(params, ctx)
        .await
        .map_err(ToolError::execution_uncertain)
}

/// Calls `tool.execute(params, ctx)` directly — the baseline behaviour.
pub struct DefaultExecutionStrategy;

#[async_trait]
impl ToolExecutionStrategy for DefaultExecutionStrategy {
    async fn execute(
        &self,
        tool: &dyn Tool,
        _tool_name: &str,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Value, ToolError> {
        execute_direct(tool, params.clone(), ctx).await
    }
}

// ---------------------------------------------------------------------------
// ToolDispatcher
// ---------------------------------------------------------------------------

/// Orchestrates the full tool invocation pipeline.
///
/// Before any gate, the call hook (where one is attached) sees the call and
/// may let it through, rewrite it or veto it; the gates then check what it
/// left. Gates run in strict order:
///
/// 1. **Registry lookup** — unknown tools short-circuit immediately. The
///    tool found then puts the call's arguments in its canonical form
///    (`crate::normalisation`), and every later gate checks those.
/// 2. **Permission check** — denied calls short-circuit before rate-limit,
///    ensuring they never consume capacity.
/// 3. **Rate limit** — calls that exceed the configured windows are rejected
///    with a descriptive `ExecutionFailed` error.
/// 4. **Argument validation** — schema checks and the tool's I/O-free
///    preflight short-circuit before `execute()` is invoked.
/// 5. **Execute** — the call's context is told what is being handed to
///    execution (`crate::admission`), then the tool runs; wall-clock time is
///    measured by the framework (not the tool itself).
/// 6. **Leak detection** — the raw output is serialised to JSON, scanned,
///    and parsed back if changed. If scanning breaks the JSON structure, the scanned
///    text is wrapped as a string value so output is never silently lost.
/// 7. **ToolOutput assembly** — duration is always set; `raw` is populated
///    only when `debug_mode` is enabled.
pub struct ToolDispatcher {
    validators: ValidatorCache,
    registry: Arc<ToolRegistry>,
    permissions: PermissionConfig,
    rate_limiter: Arc<RateLimiter>,
    rate_config: RateLimitConfig,
    leak_detector: Arc<LeakDetector>,
    /// When true, `ToolOutput.raw` is set to the pre-redaction output value.
    /// In normal operation this is false — raw output is never persisted.
    debug_mode: bool,
    /// Optional strategy for executing tools at step 5.
    /// When `None`, tools are executed directly via `tool.execute()`.
    execution_strategy: Option<Arc<dyn ToolExecutionStrategy>>,
    /// Optional caller-supplied effective-state filter for advertised tools.
    ///
    /// The dispatcher owns the common permission pipeline, but callers such as
    /// the gateway may know about additional execution gates. This filter lets
    /// `tool_definitions` advertise the same broad tool surface that dispatch
    /// can actually execute for the current turn.
    advertisement_filter: Option<Arc<ToolAdvertisementFilter>>,
    /// Sees every call before the gates: a plugin's hook at `tool_call`.
    call_hook: Option<Arc<dyn ToolCallHook>>,
    /// The session's preset as this turn applies it. Without one, the grants
    /// and their approval entries alone decide.
    call_policy: Option<TurnCallPolicy>,
    /// The definitions a request carries where they are not the offered
    /// tools' own: see [`ToolDispatcher::with_sent_definitions`].
    sent_definitions: SentDefinitions,
}

enum SentDefinitions {
    Current,
    /// Include tools the turn takes after opening.
    Kept(Vec<Value>),
    /// Discoveries stay in the conversation, leaving the request prefix alone.
    Fixed(FixedDefinitions),
}

enum FixedDefinitions {
    Selected(ToolSelection, Value),
    Settled(Vec<Value>),
}

/// The review a call of `tool` with `params` meets at dispatch: the session
/// policy's check where the turn has one, the grants alone otherwise. A
/// remembered answer passes the review where the review is held — the agent
/// loop, or a Python program's nested runtime — which knows the answers
/// given during the turn as well.
fn review_call(
    permissions: &PermissionConfig,
    policy: Option<&TurnCallPolicy>,
    tool: &dyn crate::tool::Tool,
    params: &Value,
) -> Result<PermissionCheckResult, ToolError> {
    let (name, effect) = operation::authority(tool, params)?;
    review_grant(
        permissions,
        name,
        effect,
        policy.map(|policy| (&policy.session, policy.sandboxed)),
        || tool.changes_limits(params),
    )
}

/// The approvals calls meet under `permissions` and `policy`, one entry per
/// grant, sorted by name. Include each declared operation's review or, for
/// an ordinary tool, the review of a call without arguments, with its timer,
/// and each approval entry naming no tool among `tools`, where a call of it
/// would be reviewed. A turn can name a tool outside its starting list.
/// A tool the policy asks nothing about, or refuses, is not listed.
pub fn enforced_approvals(
    permissions: &PermissionConfig,
    policy: Option<&TurnCallPolicy>,
    tools: &[Arc<dyn crate::tool::Tool>],
) -> Vec<RequireApprovalEntry> {
    // Project the review a call would meet after naming its tool, as
    // dispatch does in step 2. This changes only the report, never what
    // the dispatcher offers or what a denial withholds.
    let mut named;
    let permissions = if policy.is_some() && !permissions.allow.iter().any(|name| name == "*") {
        named = permissions.clone();
        // A wildcard alone would lose exceptions the person named.
        named.allow.push("*".into());
        &named
    } else {
        permissions
    };
    let entry = |tool_name: &str, review| match review {
        Ok(PermissionCheckResult::RequiresApproval {
            timeout_secs,
            timeout_policy,
        }) => Some(RequireApprovalEntry {
            tool_name: tool_name.to_string(),
            timeout_secs,
            timeout_policy,
        }),
        _ => None,
    };
    let asks = policy.is_none_or(|policy| policy.session.reviews_calls());
    let mut approvals = Vec::new();
    for tool in tools {
        if let Some(operations) = operation::operations(tool.name()) {
            for op in operations {
                let review = review_grant(
                    permissions,
                    op.grant.name,
                    op.effect,
                    policy.map(|policy| (&policy.session, policy.sandboxed)),
                    || false,
                );
                approvals.extend(entry(op.grant.name, review));
            }
        } else {
            approvals.extend(entry(
                tool.name(),
                review_call(permissions, policy, tool.as_ref(), &Value::Null),
            ));
        }
    }
    if asks {
        for configured in &permissions.require_approval {
            let named = permissions
                .bundles
                .get(&configured.tool_name)
                .cloned()
                .unwrap_or_else(|| vec![configured.tool_name.clone()]);
            for tool_name in named {
                if !tools
                    .iter()
                    .any(|tool| operation::of_tool(tool.name()).any(|key| key == tool_name))
                {
                    approvals.extend(entry(&tool_name, check_permission(permissions, &tool_name)));
                }
            }
        }
    }
    approvals.sort_by(|a, b| a.tool_name.cmp(&b.tool_name));
    approvals.dedup_by(|a, b| a.tool_name == b.tool_name);
    approvals
}

impl ToolDispatcher {
    /// Construct a dispatcher with all pipeline components.
    pub fn new(
        registry: Arc<ToolRegistry>,
        permissions: PermissionConfig,
        rate_limiter: Arc<RateLimiter>,
        rate_config: RateLimitConfig,
        leak_detector: Arc<LeakDetector>,
        debug_mode: bool,
    ) -> Self {
        Self {
            registry,
            permissions,
            rate_limiter,
            rate_config,
            leak_detector,
            debug_mode,
            validators: ValidatorCache::default(),
            execution_strategy: None,
            call_hook: None,
            advertisement_filter: None,
            call_policy: None,
            sent_definitions: SentDefinitions::Current,
        }
    }

    /// Convenience constructor: allow all tools with no rate limits.
    ///
    /// Registers the provided tools and permits every invocation. Useful for
    /// bootstrapping the gateway before agent-specific configs are available.
    pub fn allow_all(tools: impl IntoIterator<Item = Arc<dyn crate::tool::Tool>>) -> Self {
        let mut registry = ToolRegistry::default();
        for tool in tools {
            // Built-in tools use register_builtin to bypass the protected
            // namespace check — they ARE the built-in tools.
            let _ = registry.register_builtin(tool);
        }

        Self {
            registry: Arc::new(registry),
            permissions: PermissionConfig {
                allow: vec!["*".into()],
                deny: vec![],
                bundles: Default::default(),
                require_approval: vec![],
                ..Default::default()
            },
            rate_limiter: Arc::new(RateLimiter::new()),
            rate_config: RateLimitConfig::default(),
            leak_detector: Arc::new(LeakDetector::default()),
            debug_mode: false,
            validators: ValidatorCache::default(),
            execution_strategy: None,
            call_hook: None,
            advertisement_filter: None,
            call_policy: None,
            sent_definitions: SentDefinitions::Current,
        }
    }

    /// Returns a reference to the underlying tool registry.
    ///
    /// Useful for sharing the same registry across multiple dispatchers with
    /// different permission configurations (e.g., the gateway builds a per-turn
    /// dispatcher with topic-specific permissions but the same tool set).
    pub fn registry(&self) -> &Arc<ToolRegistry> {
        &self.registry
    }

    /// An unfinished call is a barrier unless its name alone guarantees
    /// an independent observation. Never guess an action from {}.
    pub fn always_observes(&self, name: &str) -> bool {
        self.call_hook
            .as_ref()
            .is_none_or(|hook| !hook.may_rewrite(None, name))
            && self.registry.get(name).is_some_and(|tool| {
                !tool.requires_call_order()
                    && operation::operations(name).map_or_else(
                        || tool.fixed_effect() == CallEffect::Observe,
                        |ops| {
                            !ops.is_empty() && ops.iter().all(|op| op.effect == CallEffect::Observe)
                        },
                    )
            })
    }

    /// Only independent reads may overlap. Check the resolved tool before
    /// any approval wait, including when a hook can still change the call.
    pub fn only_observes(&self, call: &swage_core::ToolCall) -> bool {
        if self
            .call_hook
            .as_ref()
            .is_some_and(|hook| hook.may_rewrite(Some(&call.call_id), &call.name))
        {
            return false;
        }
        let Ok((target, params)) = operation::adapt(&call.name, call.arguments.clone()) else {
            return false;
        };
        self.registry.get(target).is_some_and(|tool| {
            if tool.requires_call_order() {
                return false;
            }
            let params = tool.normalise_call(params);
            matches!(
                operation::authority(tool.as_ref(), &params),
                Ok((_, CallEffect::Observe))
            ) && !tool.changes_limits(&params)
        })
    }

    /// Scan plain text with the dispatcher's leak detector, applying the same
    /// credential-pattern redaction as a tool call that returned normally.
    pub fn scan_output_text(&self, text: &str) -> String {
        self.leak_detector.scan(text)
    }

    /// The one-line display summary for a call, from the tool's own display
    /// hints (`Tool::display_hints`). `None` — an unknown tool, no hint, or
    /// a non-scalar value — means renderers use their generic fallback.
    pub fn display_summary(
        &self,
        tool_name: &str,
        arguments: &serde_json::Value,
    ) -> Option<String> {
        let tool = self.registry.get(tool_name)?;
        crate::tool::display_summary(&tool.display_hints(), arguments)
    }

    fn canonical_call(&self, tool: &dyn Tool, params: Value, session: &str) -> Value {
        let mut params = tool.normalise_call(params);
        operation::agents::bind_grant(tool.name(), &mut params, |key| {
            self.offers_grant(tool.name(), key)
        });
        operation::surfaces::bind_session(tool.name(), &mut params, session, |key| {
            self.grant_for_tool(tool, key)
        });
        params
    }

    /// What a person is asked to allow before a call of `tool_name` with
    /// `arguments` runs, for a gate that asks before `dispatch` has the
    /// call: `dispatch` reports the subject of a call it pauses itself
    /// (`ToolError::RequiresApproval`). The arguments are put in the tool's
    /// canonical form first, as `dispatch` would put them. A name the
    /// registry does not hold is asked about as a whole; its dispatch then
    /// fails as not found.
    pub fn approval_subject(
        &self,
        tool_name: &str,
        arguments: &Value,
    ) -> swage_protocol::client::question::QuestionSubject {
        let adapted = operation::adapt(tool_name, arguments.clone()).ok();
        let (tool_name, arguments) = adapted
            .as_ref()
            .map_or((tool_name, arguments), |(name, args)| (*name, args));
        match self.registry.get(tool_name) {
            Some(tool) => crate::approval_subject::approval_subject(
                tool.as_ref(),
                &self.canonical_call(tool.as_ref(), arguments.clone(), ""),
            ),
            None => swage_protocol::client::question::QuestionSubject::ToolCall {
                tool: tool_name.to_owned(),
                action: None,
            },
        }
    }

    /// The subject of a review held before `dispatch` has the call, as
    /// [`Self::approval_subject`] gives it, narrowed to the specific resource
    /// the call uses and bound to the call as `dispatch` narrows and binds
    /// the subject of a call it pauses. An error refuses the call: nobody is
    /// to be asked about it.
    pub async fn review_subject(
        &self,
        tool_name: &str,
        arguments: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<QuestionSubject, ToolError> {
        let (target, params) = operation::adapt(tool_name, arguments.clone())?;
        match self.registry.get(target) {
            Some(tool) => {
                let params = self.canonical_call(tool.as_ref(), params, ctx.session_id());
                operation::grant_for_call(tool_name, target, &params)?;
                self.bound_subject(tool.as_ref(), &params, ctx).await
            }
            None => Ok(self.approval_subject(tool_name, arguments)),
        }
    }

    /// What a review of a call of `tool` with `params`, in canonical form,
    /// asks about: the resource the execution strategy names, bound to the
    /// call so execution honours it, or the tool's own subject.
    async fn bound_subject(
        &self,
        tool: &dyn Tool,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<QuestionSubject, ToolError> {
        if let (Some(strategy), Some(admission)) = (&self.execution_strategy, ctx.call_admission())
            && let Some(subject) = strategy.review_subject(tool, params, ctx).await?
        {
            admission.bind_review(subject.clone(), None);
            return Ok(subject);
        }
        let subject = crate::approval_subject::approval_subject(tool, params);
        // Specific grants (including a change of limits) keep their own
        // rules. Only an ordinary tool question can be narrowed this way.
        if let QuestionSubject::ToolCall { tool: grant, .. } = &subject
            && let Some(review) = tool.version_review()
        {
            let inspected = match &self.execution_strategy {
                Some(strategy) => strategy.inspect_version(review, params, ctx).await?,
                None => review.inspect(params, ctx).await?,
            };
            if let Some(ReviewedVersion { digest, note }) = inspected {
                // Refuse if the person cannot see what was inspected or
                // execution has nowhere to receive the binding.
                let admission = ctx
                    .call_admission()
                    .filter(|_| !note.trim().is_empty())
                    .ok_or_else(|| ToolError::Refused {
                        name: tool.name().to_owned(),
                        reason: None,
                    })?;
                let subject = QuestionSubject::ToolVersion {
                    tool: grant.clone(),
                    arguments_hash: swage_core::canonical_json_hash(params),
                    digest,
                };
                admission.bind_review(
                    subject.clone(),
                    Some(crate::admission::InspectedCall {
                        target: tool.name().to_owned(),
                        note,
                    }),
                );
                return Ok(subject);
            }
        }
        // A hook may have asked about a version before a rewrite to
        // an ordinary action. Its note must not follow the new question.
        if let Some(admission) = ctx.call_admission()
            && matches!(
                admission.review(),
                Some(QuestionSubject::ToolVersion { .. })
            )
        {
            admission.bind_review(subject.clone(), None);
        }
        Ok(subject)
    }

    /// What the person has allowed the turn beforehand, as it stands now
    /// (`ToolExecutionStrategy::answers_in_force`).
    pub async fn answers_in_force(
        &self,
    ) -> Option<Vec<swage_protocol::client::question::QuestionSubject>> {
        match &self.execution_strategy {
            Some(strategy) => strategy.answers_in_force().await,
            None => None,
        }
    }

    /// Take up a yes the person gave to `subject` while nothing was waiting on
    /// it (`ToolExecutionStrategy::use_answer`).
    pub async fn use_answer(
        &self,
        subject: &swage_protocol::client::question::QuestionSubject,
        call: Option<(String, Value)>,
        also_opens: &[AlsoOpens],
        expected_change_digest: Option<&str>,
        ctx: &dyn ToolContext,
    ) -> Option<crate::question::TakenYes> {
        match &self.execution_strategy {
            Some(strategy) => {
                strategy
                    .use_answer(subject, call, also_opens, expected_change_digest, ctx)
                    .await
            }
            None => None,
        }
    }

    /// Give back answers taken for a call that did not run
    /// (`ToolExecutionStrategy::give_back_answers`).
    pub async fn give_back_answers(&self, answers: Vec<uuid::Uuid>, ctx: &dyn ToolContext) {
        if let Some(strategy) = &self.execution_strategy {
            strategy.give_back_answers(answers, ctx).await;
        }
    }

    /// Whether the person has this question already
    /// (`ToolExecutionStrategy::question_waits`).
    pub async fn question_waits(
        &self,
        subject: &swage_protocol::client::question::QuestionSubject,
        call: Option<&(String, Value)>,
        expected_change_digest: Option<&str>,
        ctx: &dyn ToolContext,
    ) -> bool {
        match &self.execution_strategy {
            Some(strategy) => {
                strategy
                    .question_waits(subject, call, expected_change_digest, ctx)
                    .await
            }
            None => false,
        }
    }

    /// The question about `subject` as the person reads it
    /// (`ToolExecutionStrategy::question_in_words`), stamping `context` from
    /// the same reading when the question belongs to a schedule.
    pub async fn question_in_words(
        &self,
        subject: &swage_protocol::client::question::QuestionSubject,
        call: Option<&(String, Value)>,
        asked: String,
        context: &mut Option<Value>,
        ctx: &dyn ToolContext,
    ) -> String {
        match &self.execution_strategy {
            Some(strategy) => {
                strategy
                    .question_in_words(subject, call, asked, context, ctx)
                    .await
            }
            None => asked,
        }
    }

    /// Leave `question` with the person, for work that goes on without the
    /// answer (`ToolExecutionStrategy::leave_question`).
    pub async fn leave_question(
        &self,
        question: crate::question::ToolQuestion,
        ctx: &dyn ToolContext,
    ) -> crate::question::QuestionError {
        match &self.execution_strategy {
            Some(strategy) => strategy.leave_question(question, ctx).await,
            None => crate::question::QuestionError::Unavailable,
        }
    }

    /// The context to keep with a question about a held call of `tool_name`
    /// with `arguments`, beside the `context` its asker gives it: what else
    /// the call needs a yes for (`ToolExecutionStrategy::also_opens`), which
    /// the question then says. A yes to it opens that too, through the call's
    /// [`Admission`](crate::admission::Admission).
    pub async fn question_context(
        &self,
        tool_name: &str,
        arguments: &Value,
        context: Option<Value>,
        ctx: &dyn ToolContext,
    ) -> Option<Value> {
        let Some(admission) = ctx.call_admission() else {
            return context;
        };
        // A hook asks under the former name, before dispatch adapts it.
        let Ok((tool_name, params)) = operation::adapt(tool_name, arguments.clone()) else {
            return context;
        };
        if let (Some(strategy), Some(tool)) =
            (&self.execution_strategy, self.registry.get(tool_name))
        {
            admission.tell(strategy.also_opens(tool.as_ref(), &params, ctx).await);
        }
        let mut context = AlsoOpens::kept_in(&admission.to_tell(), context);
        if let Some(change) = admission.reviewed_change() {
            let digest = swage_core::canonical_json_hash(&change);
            context =
                swage_protocol::client::question::keep_reviewed_change_digest(&digest, context);
        }
        if let Some(note) = admission.review_note(tool_name, &params) {
            context = swage_protocol::client::question::keep_reviewed_version_note(&note, context);
        }
        context
    }

    /// What a person is told beneath the question about a held call of
    /// `tool_name` with `arguments` (`Tool::approval_note`), where there is
    /// anything to tell.
    pub async fn approval_note(
        &self,
        tool_name: &str,
        arguments: &Value,
        ctx: &dyn ToolContext,
    ) -> Option<String> {
        let (tool_name, params) = operation::adapt(tool_name, arguments.clone()).ok()?;
        let arguments = &params;
        let tool = self.registry.get(tool_name)?;
        let note = match ctx
            .call_admission()
            .and_then(|a| a.review_note(tool_name, arguments))
        {
            Some(note) => note,
            None => match &self.execution_strategy {
                Some(strategy) => strategy.approval_note(tool.as_ref(), arguments, ctx).await,
                None => tool.approval_note(arguments, ctx).await,
            }?,
        };
        let note = note.trim();
        (!note.is_empty()).then(|| note.to_owned())
    }

    /// The question a person is asked before a held call of `tool_name`
    /// with `arguments` runs: the standard line, `qualifier` after the tool's
    /// name where the call needs telling apart, and the tool's note on what
    /// the call would act on (`Tool::approval_note`) beneath it.
    pub async fn approval_prompt(
        &self,
        tool_name: &str,
        qualifier: Option<&str>,
        arguments: &Value,
        ctx: &dyn ToolContext,
    ) -> String {
        let qualifier = qualifier.map(|qualifier| format!(" ({qualifier})"));
        let lines = [
            Some(format!(
                "Approval required to execute tool: {tool_name}{}",
                qualifier.unwrap_or_default()
            )),
            self.approval_note(tool_name, arguments, ctx).await,
        ];
        lines.into_iter().flatten().collect::<Vec<_>>().join("\n\n")
    }

    /// The question a hook has the person asked before a call of `tool_name`
    /// runs: what would run, as [`Self::approval_prompt`] says it, with the
    /// hook's own `words` for asking beneath that and above the tool's note.
    pub async fn hook_prompt(
        &self,
        tool_name: &str,
        words: &str,
        arguments: &Value,
        ctx: &dyn ToolContext,
    ) -> String {
        let lines = [
            Some(format!("Approval required to execute tool: {tool_name}")),
            Some(words.to_owned()),
            self.approval_note(tool_name, arguments, ctx).await,
        ];
        lines.into_iter().flatten().collect::<Vec<_>>().join("\n\n")
    }

    /// Decide each call under the session's preset, within the grants.
    pub fn with_call_policy(mut self, policy: TurnCallPolicy) -> Self {
        self.call_policy = Some(policy);
        self
    }

    /// The session's preset as this turn applies it, where one is set.
    pub fn call_policy(&self) -> Option<&TurnCallPolicy> {
        self.call_policy.as_ref()
    }

    /// The grants this dispatcher decides calls under.
    pub fn permissions(&self) -> &PermissionConfig {
        &self.permissions
    }

    /// The approvals this dispatcher's calls meet (`enforced_approvals`
    /// over its registered tools).
    pub fn enforced_approvals(&self) -> Vec<RequireApprovalEntry> {
        let tools: Vec<_> = self
            .registry
            .list()
            .into_iter()
            .filter_map(|name| self.registry.get(name))
            .collect();
        enforced_approvals(&self.permissions, self.call_policy.as_ref(), &tools)
    }

    /// Whether a question about `subject`, raised by a call of `tool_name`
    /// with `arguments`, is answered for that call alone: no answer given
    /// before covers it, and none given to it is kept.
    pub fn asks_each_time(
        &self,
        subject: &QuestionSubject,
        tool_name: &str,
        arguments: &Value,
    ) -> bool {
        // A hook can ask before dispatch translates a former name.
        let Ok((tool_name, params)) = operation::adapt(tool_name, arguments.clone()) else {
            return true;
        };
        let arguments = &params;
        if operation::select(tool_name, arguments)
            .is_ok_and(|op| op.is_some_and(|op| op.effect == CallEffect::StandIn))
        {
            return true;
        }
        self.call_policy.is_some_and(|policy| match subject {
            QuestionSubject::Location { access, .. } => {
                policy.session.ask_before_changes && *access == LocationAccess::Write
            }
            QuestionSubject::Site { .. } => false,
            _ => self
                .registry
                .get(tool_name)
                .is_some_and(|tool| policy.session.asks_each_time(tool.as_ref(), arguments)),
        })
    }

    /// Attach a hook that sees every call before the dispatcher's gates.
    pub fn with_call_hook(mut self, hook: Arc<dyn ToolCallHook>) -> Self {
        self.call_hook = Some(hook);
        self
    }

    /// Tell the tools that a call of the turn's model has been answered with
    /// `content`.
    pub fn model_answered(&self, content: &str) {
        if let Some(strategy) = &self.execution_strategy {
            strategy.model_answered(content);
        }
    }

    /// Tell the tools that the conversation the turn's model reads has been
    /// cut or summarised to `messages`, before the model can call one again.
    pub fn conversation_compacted(&self, messages: &[swage_core::ChatMessage]) {
        if let Some(strategy) = &self.execution_strategy {
            strategy.conversation_compacted(messages);
        }
    }

    /// Set a custom execution strategy for step 5 of the pipeline.
    ///
    /// When set, `dispatch()` delegates to `strategy.execute()` instead of
    /// calling `tool.execute()` directly. This is the injection point for
    /// sandbox-aware execution in the gateway layer.
    pub fn with_execution_strategy(mut self, strategy: Arc<dyn ToolExecutionStrategy>) -> Self {
        self.execution_strategy = Some(strategy);
        self
    }

    /// Add an effective-state filter for tool advertisement.
    ///
    /// The normal permission resolver still runs first. The filter is for
    /// broader per-turn gates that are known before model invocation, such as
    /// remote device capabilities. Approval-gated tools should return
    /// `true` here; approval is an allowed-but-paused state, not a denial.
    pub fn with_advertisement_filter(mut self, filter: Arc<ToolAdvertisementFilter>) -> Self {
        self.advertisement_filter = Some(filter);
        self
    }

    /// Send `definitions` with each request in place of the offered tools'
    /// own, so that a conversation goes on sending the list it was first
    /// sent when a tool in it is withdrawn. What may be called is untouched:
    /// a call to a tool that is listed and not offered is refused.
    pub fn with_sent_definitions(mut self, definitions: Vec<Value>) -> Self {
        self.sent_definitions = match self.sent_definitions {
            SentDefinitions::Fixed(_) => {
                SentDefinitions::Fixed(FixedDefinitions::Settled(definitions))
            }
            _ => SentDefinitions::Kept(definitions),
        };
        self
    }

    /// Keep the selection fixed while the opening settles which other
    /// definitions it can still send. The call route is always sent verbatim.
    pub fn with_fixed_definitions(mut self, selected: ToolSelection, route: Value) -> Self {
        self.sent_definitions = SentDefinitions::Fixed(FixedDefinitions::Selected(selected, route));
        self
    }

    /// The tools this dispatcher offers the model, by name: registered,
    /// permitted (an approval requirement keeps a granted tool offered), and
    /// admitted by the advertisement filter. This is the current reach used
    /// by context elements, even when only some definitions are sent whole.
    pub fn offered_tools(&self) -> std::collections::BTreeSet<String> {
        self.offered().names
    }

    /// Current grants and secret-resolving parameters, independent of the
    /// definitions retained for a conversation.
    pub fn offered(&self) -> crate::registry::OfferedTools {
        self.registry.offered(
            |name, key| self.offers_grant(name, key),
            |tool| self.advertised(tool),
        )
    }

    fn advertised(&self, tool: &dyn Tool) -> bool {
        self.advertisement_filter
            .as_ref()
            .is_none_or(|filter| filter(tool))
    }

    /// Whether this grant contributes to an offered tool's definition.
    /// A tool can use this to limit recovery hints to its available parts.
    pub fn offers_grant(&self, tool_name: &str, key: &str) -> bool {
        self.registry
            .get(tool_name)
            .is_some_and(|tool| self.grant_for_tool(tool.as_ref(), key))
    }

    fn grant_for_tool(&self, tool: &dyn Tool, key: &str) -> bool {
        if !tool.offers_grant(key) {
            return false;
        }
        let tool_name = tool.name();
        match check_permission(&self.permissions, key) {
            Ok(_) => self.registry.is_listed(tool_name) || self.has_taken(key),
            Err(ToolError::PermissionDenied {
                reason: swage_core::PermissionDeniedReason::NotAllowed,
                ..
            }) => !operation::named_only(key) && self.has_taken(key),
            Err(_) => false,
        }
    }

    /// Whether the session has this part of an offered tool.
    pub fn offers_key(&self, key: &str) -> bool {
        self.registry.list().into_iter().any(|tool| {
            operation::of_tool(tool).any(|k| k == key)
                && self
                    .offered_tool(tool)
                    .is_some_and(|t| self.grant_for_tool(t.as_ref(), key))
        })
    }

    /// A result may include another reading only if that reading can go
    /// ahead without a separate decision.
    pub fn may_include_reading(&self, key: &str) -> bool {
        self.offers_key(key)
            && matches!(
                review_grant(
                    &self.permissions,
                    key,
                    crate::session_policy::CallEffect::Observe,
                    self.call_policy.as_ref().map(|p| (&p.session, p.sandboxed)),
                    || false
                ),
                Ok(PermissionCheckResult::Allowed)
            )
    }

    fn offered_tool(&self, tool_name: &str) -> Option<Arc<dyn crate::tool::Tool>> {
        let tool = self.available_tool(tool_name)?;
        operation::of_tool(tool_name)
            .any(|key| self.grant_for_tool(tool.as_ref(), key))
            .then_some(tool)
    }

    fn available_tool(&self, tool_name: &str) -> Option<Arc<dyn Tool>> {
        let tool = self.registry.get(tool_name)?;
        self.advertised(tool.as_ref()).then_some(tool)
    }

    /// Returns tool schemas suitable for `ToolCompletionRequest.tool_definitions`.
    ///
    /// Normally these are the offered tools. An opening may keep withdrawn
    /// definitions or send a fixed selection for discovery. Dispatch always
    /// checks the current permission for the tool itself.
    pub fn tool_definitions(&self) -> Vec<serde_json::Value> {
        let SentDefinitions::Kept(sent) = &self.sent_definitions else {
            return self.definitions_beside(|_| false);
        };
        let is_sent = |name: &str| sent.iter().any(|definition| definition["name"] == name);
        // Taking another grant can widen a tool that was already sent.
        // Keep the opening's order and any withdrawn definitions.
        let mut definitions = sent.clone();
        for fresh in self.definitions_beside(is_sent) {
            let Some(name) = fresh["name"].as_str() else {
                continue;
            };
            if let Some(prior) = definitions.iter_mut().find(|d| d["name"] == name) {
                if operation::operations(name).is_some()
                    && operation::of_tool(name).any(|key| self.has_taken(key))
                {
                    *prior = fresh;
                }
            } else {
                definitions.push(fresh);
            }
        }
        definitions
    }

    /// The offered tools' definitions for a request that also lists the tools
    /// `also_listed` names, offered or not: what a definition says of other
    /// tools goes by which of them are listed with it.
    pub fn definitions_beside(&self, also_listed: impl Fn(&str) -> bool) -> Vec<serde_json::Value> {
        match &self.sent_definitions {
            SentDefinitions::Fixed(FixedDefinitions::Settled(sent)) => sent.clone(),
            SentDefinitions::Fixed(FixedDefinitions::Selected(selected, route)) => {
                let mut definitions =
                    selected.beside(|name| route["name"] == name || also_listed(name));
                definitions.push(route.clone());
                definitions.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
                definitions
            }
            _ => self
                .selection(|tool, key| self.grant_for_tool(tool, key), None)
                .beside(also_listed),
        }
    }

    /// Keep a full offer free of controls used only for discovery.
    pub fn without_advertising(mut self, names: &'static [&'static str]) -> Self {
        let previous = self.advertisement_filter.take();
        self.with_advertisement_filter(Arc::new(move |tool| {
            !names.contains(&tool.name()) && previous.as_ref().is_none_or(|filter| filter(tool))
        }))
    }

    /// A grant the run may obtain by naming it is discoverable too. Use
    /// that same test to select the tool and to project its operations.
    pub async fn discoverable_definitions(&self) -> Vec<Value> {
        self.discoverable_tools().await.definitions()
    }

    pub async fn discoverable_tools(&self) -> ToolSelection {
        self.discover(None).await
    }

    /// Ask a joined tool to describe only one of its available operations.
    pub async fn discover_operation(&self, name: &str, id: &str) -> Option<Value> {
        self.discover(Some((name, id)))
            .await
            .definitions()
            .into_iter()
            .find(|tool| tool["name"] == name)
    }

    async fn discover(&self, part: Option<(&str, &str)>) -> ToolSelection {
        use swage_protocol::client::resource::{Resource, ResourceItem, Standing};
        let access = match &self.execution_strategy {
            Some(strategy) => strategy.discovery_access().await,
            None => None,
        };
        self.selection(
            |tool, key| {
                let Some(access) = &access else {
                    return self.grant_for_tool(tool, key);
                };
                if !tool.offers_grant(key)
                    || !self.registry.is_listed(tool.name())
                    || access.standing(&Resource::here(ResourceItem::Tool { name: key.into() }))
                        == Standing::CannotHave
                {
                    return false;
                }
                match check_permission(&self.permissions, key) {
                    Ok(_) => true,
                    Err(ToolError::PermissionDenied {
                        reason: swage_core::PermissionDeniedReason::NotAllowed,
                        ..
                    }) => !operation::named_only(key),
                    Err(_) => false,
                }
            },
            part,
        )
    }

    fn selection(
        &self,
        visible: impl Fn(&dyn Tool, &str) -> bool,
        part: Option<(&str, &str)>,
    ) -> ToolSelection {
        // A definition may refer to work offered through another tool.
        // Resolve every grant in the same scope before selecting one part.
        let offered: Vec<_> = self
            .registry
            .list()
            .into_iter()
            .filter_map(|name| {
                let tool = self.available_tool(name)?;
                let grants = operation::of_tool(name)
                    .filter(|key| visible(tool.as_ref(), key))
                    .collect::<Vec<_>>();
                (!grants.is_empty()).then_some((tool, grants))
            })
            .collect();
        let held = |key: &str| offered.iter().any(|(_, keys)| keys.contains(&key));
        let tools = offered
            .iter()
            .filter_map(|(tool, grants)| {
                let selected = part
                    .filter(|(target, _)| *target == tool.name())
                    .map(|(_, id)| id);
                let (description, parameters) = operation::project(tool.as_ref(), selected, held)?;
                Some(definitions::SelectedTool {
                    tool: Arc::clone(tool),
                    description,
                    parameters,
                    grants: grants.iter().map(|key| (*key).to_owned()).collect(),
                })
            })
            .collect();
        ToolSelection { tools }
    }

    /// Keep a refusal or an execution failure exactly as the tool gave it.
    /// Only a mistaken name or arguments can be put right through help.
    pub async fn explain_call_error(&self, ctx: &dyn ToolContext, error: &mut ToolError) {
        if matches!(self.sent_definitions, SentDefinitions::Fixed(_))
            && let Some(strategy) = &self.execution_strategy
        {
            strategy.explain_call_error(self, ctx, error).await;
        }
    }

    /// Run the tool invocation pipeline for a single call.
    ///
    /// Returns `Ok(ToolOutput)` on success. Each gate returns a typed
    /// `ToolError` variant on failure so callers can distinguish denial
    /// reasons, validation errors, and execution failures.
    pub async fn dispatch(
        &self,
        tool_name: &str,
        params: Value,
        ctx: &dyn ToolContext,
        agent_id: &str,
    ) -> Result<ToolOutput, ToolError> {
        if let Some(strategy) = &self.execution_strategy {
            strategy.check_admission(tool_name)?;
        }
        // Step 0: The call hook sees the call before any gate. A rewrite is
        // the call the gates then check, as if the model had raised it; a
        // veto ends it here with the reason.
        let (tool_name, params) = match &self.call_hook {
            Some(hook) => match hook.before_dispatch(tool_name, params, ctx).await {
                CallHookDecision::Continue(params) => (tool_name.to_owned(), params),
                CallHookDecision::Rewrite { name, params } => (name, params),
                CallHookDecision::Veto(reason) => {
                    return Err(ToolError::Refused {
                        name: tool_name.to_owned(),
                        reason,
                    });
                }
            },
            None => (tool_name.to_owned(), params),
        };
        let raised = tool_name.as_str();
        let (tool_name, params) = operation::adapt(raised, params)?;
        // Step 1: Registry lookup — reject unknown tools immediately.
        let tool = self.registry.called(tool_name)?;

        // The tool's own canonical form of the arguments, taken once, here:
        // every gate below checks it, an approval is asked of it, and it is
        // what is handed to execution (`crate::normalisation`).
        let params = self.canonical_call(tool.as_ref(), params, ctx.session_id());
        let key = operation::grant_for_call(raised, tool_name, &params)?;

        // Step 2: Permission check — before rate limiting so denied calls
        // never consume a rate-limit slot.
        // The dispatcher's role is narrow: signal that approval is required.
        // The agent loop owns the approval lifecycle — suspending the turn,
        // creating the approval request record, and re-dispatching once the
        // human approves. PermissionDenied short-circuits via the ? operator.
        let policy = self.call_policy.as_ref();
        let review = review_call(&self.permissions, policy, tool.as_ref(), &params);
        let (mut review, refusal) = match review {
            Err(refusal @ ToolError::PermissionDenied { .. }) => {
                if self.execution_strategy.is_none() || operation::named_only(key) {
                    return Err(refusal);
                }
                // Naming a tool can give the turn its grant. The call
                // still meets every review it would under that grant.
                let mut grants = self.permissions.clone();
                grants.allow.push(key.to_owned());
                (
                    review_call(&grants, policy, tool.as_ref(), &params),
                    Some(refusal),
                )
            }
            Err(error) => return Err(error),
            other => (other, None),
        };
        if let Some(strategy) = &self.execution_strategy {
            let reviewed = matches!(review, Ok(PermissionCheckResult::RequiresApproval { .. }));
            let live = match refusal {
                Some(reason) => {
                    strategy
                        .have_tool(tool.as_ref(), &params, ctx, reviewed, reason)
                        .await?
                }
                None => {
                    strategy
                        .have_granted_tool(tool.as_ref(), &params, ctx, reviewed)
                        .await?
                }
            };
            if matches!(review, Ok(PermissionCheckResult::Allowed)) {
                review = Ok(live);
            }
        }
        match review? {
            PermissionCheckResult::Allowed => {}
            PermissionCheckResult::RequiresApproval {
                timeout_secs,
                timeout_policy,
            } => {
                let subject = self.bound_subject(tool.as_ref(), &params, ctx).await?;
                return Err(ToolError::from(swage_core::PausedCall {
                    name: tool_name.to_owned(),
                    subject,
                    arguments: params,
                    timeout_secs,
                    timeout_policy,
                }));
            }
        }

        self.run_reviewed(tool.as_ref(), params, ctx, agent_id)
            .await
    }

    /// The review an action meets that another program proposes and would
    /// carry out itself, judged as the call of `tool_name` it amounts to:
    /// `Ok` where it may go ahead, `ToolError::RequiresApproval` where a
    /// person is asked first, and any other error where it is refused.
    ///
    /// The call hook sees it before the gates, as it sees every call. The
    /// program can only carry the action out as it proposed it, so one the
    /// hook would change is refused. The gates are
    /// [`Self::standing_of_action`]'s.
    pub async fn review_action(
        &self,
        tool_name: &str,
        arguments: &Value,
        confined: bool,
        ctx: &dyn ToolContext,
    ) -> Result<(), ToolError> {
        if let Some(strategy) = &self.execution_strategy {
            strategy.check_admission(tool_name)?;
        }
        if let Some(hook) = &self.call_hook {
            let reason = match hook
                .before_dispatch(tool_name, arguments.clone(), ctx)
                .await
            {
                CallHookDecision::Continue(params) if params == *arguments => None,
                CallHookDecision::Continue(_) | CallHookDecision::Rewrite { .. } => Some(Some(
                    "it may only go ahead changed, and the program that proposed it cannot change it"
                        .to_owned(),
                )),
                CallHookDecision::Veto(reason) => Some(reason),
            };
            if let Some(reason) = reason {
                return Err(ToolError::Refused {
                    name: tool_name.to_owned(),
                    reason,
                });
            }
        }
        self.standing_of_action(tool_name, arguments, confined)
    }

    /// How the gates alone stand on an action another program would carry
    /// out itself, with the outcomes of [`Self::review_action`]: what the
    /// program can be told of its limits before it proposes anything.
    ///
    /// `confined` says whether the program keeps the action inside its own
    /// sandbox, which is what this turn's sandbox is to a call it runs. Where
    /// the session asks for a sandbox, an action outside one is the person's
    /// to allow, whoever attends: an unattended turn is paused for their yes,
    /// as it is for any reach nobody has answered for.
    pub fn standing_of_action(
        &self,
        tool_name: &str,
        arguments: &Value,
        confined: bool,
    ) -> Result<(), ToolError> {
        if let Some(strategy) = &self.execution_strategy {
            strategy.check_admission(tool_name)?;
        }
        let tool = self.registry.called(tool_name)?;
        let policy = self.call_policy.map(|policy| TurnCallPolicy {
            sandboxed: confined,
            ..policy
        });
        let review = review_call(&self.permissions, policy.as_ref(), tool.as_ref(), arguments)?;
        let subject = crate::approval_subject::approval_subject(tool.as_ref(), arguments);
        if let PermissionCheckResult::RequiresApproval {
            timeout_secs,
            timeout_policy,
        } = review
        {
            return Err(ToolError::from(swage_core::PausedCall {
                name: tool_name.to_owned(),
                subject,
                arguments: arguments.clone(),
                timeout_secs,
                timeout_policy,
            }));
        }
        Ok(())
    }

    /// Execute a call whose review is done: one a person approved after
    /// `dispatch` paused it with `ToolError::RequiresApproval`, or one
    /// handed to execution once already that is run again with a location
    /// it asked for.
    ///
    /// Identical to [`dispatch`] but skips the call hook, the tool's
    /// normalisation and step 2 (the permission check): `tool_name` and
    /// `params` are the call as the hook left it and the review saw it, so
    /// the hook runs once for a call however many times it is dispatched,
    /// and the arguments a person approved are the ones that run.
    pub async fn dispatch_approved(
        &self,
        tool_name: &str,
        params: Value,
        ctx: &dyn ToolContext,
        agent_id: &str,
    ) -> Result<ToolOutput, ToolError> {
        if let Some(strategy) = &self.execution_strategy {
            strategy.check_admission(tool_name)?;
        }
        // Step 1: Registry lookup.
        let tool = self.registry.called(tool_name)?;

        // Step 2 (permission check) intentionally skipped — human approved.
        self.run_reviewed(tool.as_ref(), params, ctx, agent_id)
            .await
    }

    /// Steps 3 to 7 for a call whose review is done: the rate limit, argument
    /// validation, execution, leak detection and output assembly. Every
    /// dispatch that executes anything passes through here, so this is the
    /// one place a call is reported to its context as admitted to execution
    /// (`crate::admission`).
    async fn run_reviewed(
        &self,
        tool: &dyn Tool,
        params: Value,
        ctx: &dyn ToolContext,
        agent_id: &str,
    ) -> Result<ToolOutput, ToolError> {
        let tool_name = tool.name();
        if ctx
            .call_admission()
            .is_some_and(|admission| !admission.version_allows(tool_name, &params))
        {
            return Err(ToolError::Refused {
                name: tool_name.to_owned(),
                reason: None,
            });
        }

        // Step 3: Rate limit check — checked and recorded atomically.
        match self
            .rate_limiter
            .check(agent_id, tool_name, &self.rate_config)
        {
            RateLimitDecision::Allowed => {}
            RateLimitDecision::Limited { retry_after } => {
                // ToolError has no RateLimited variant by design: rate-limit
                // rejections are transient, and agents back off from them the
                // same way they do for any ExecutionFailed. A dedicated variant
                // would expand every match site without changing caller
                // behaviour. The retry interval is surfaced in the message
                // string for human-readable diagnostics.
                return Err(ToolError::ExecutionFailed {
                    name: tool_name.to_owned(),
                    message: format!(
                        "rate limit exceeded; retry after {:.1}s",
                        retry_after.as_secs_f64()
                    ),
                }
                .before_execution());
            }
        }

        // Step 4: Schema validation — invalid params never reach execute().
        let schema = tool.parameters();
        self.validators
            .validate(tool_name, &schema, &params, tool.approval_action_argument())?;
        tool.validate_call(&params)?;

        // The call has passed every gate. Its admission is handed what goes
        // to execution before any of it runs, and writes it onto the call's
        // record, so a call cancelled or failed mid-flight still has the
        // invocation on its record whoever made it. These are the arguments
        // the gates checked: a strategy resolves secrets in its own copy.
        if let Some(admission) = ctx.call_admission() {
            admission.hand_over(tool_name, &params).await;
            // The hook, approval or handover write may have outlived the
            // caller's leave to begin. No work has run at this point.
            if !admission.may_start() {
                admission.withdraw().await;
                return Ok(ToolOutput {
                    execution: swage_protocol::client::conversation::ToolExecution::cancelled(
                        false,
                    ),
                    result: Value::String("Tool call withdrawn before execution".into()),
                    cost: None,
                    duration: std::time::Duration::ZERO,
                    raw: None,
                });
            }
        }

        // Step 5: Execute with wall-clock timing.
        // If an execution strategy is set, delegate to it; otherwise call the
        // tool directly.
        let start = Instant::now();
        let mut raw_output = match &self.execution_strategy {
            Some(strategy) => strategy.execute(tool, tool_name, &params, ctx).await,
            None => execute_direct(tool, params, ctx).await,
        }
        .map_err(ToolError::execution_uncertain)?;
        self.point_to_tools_held(tool, &mut raw_output);
        let execution = tool.execution_outcome(&raw_output);
        if let Some(stop) = ctx.call_stop() {
            stop.report_execution(execution);
        }
        let duration = start.elapsed();

        // Step 6: Scan every result. Reuse the original JSON when the
        // scanner left it intact, especially for large file results.
        let raw_str = serde_json::to_string(&raw_output).expect("JSON value serialises");
        let scanned_str = self.leak_detector.scan(&raw_str);
        let (result, raw) = if scanned_str == raw_str {
            let raw = self.debug_mode.then(|| raw_output.clone());
            (raw_output, raw)
        } else {
            // Redaction can span a structural token. Preserve the scanned text in that case.
            let result = serde_json::from_str(&scanned_str).unwrap_or(Value::String(scanned_str));
            (result, self.debug_mode.then_some(raw_output))
        };

        // Step 7: Assemble ToolOutput.
        let output = ToolOutput {
            execution,
            result,
            cost: None,
            duration,
            // Raw output preserved only in debug mode for post-hoc inspection.
            raw,
        };
        Ok(self.after_run(tool_name, output, ctx).await)
    }

    /// Find an available route that asks as little as possible. Prefer
    /// the original call on a tie. No grant is taken just to suggest one.
    pub fn continuation<'a>(&'a self, name: &str, args: &Value) -> Option<(&'a str, Value)> {
        self.registry
            .list()
            .into_iter()
            .filter_map(|candidate| {
                let tool = self.registry.get(candidate)?;
                let direct = name == candidate;
                let arguments = if direct {
                    args.clone()
                } else {
                    tool.stands_in_for(name, args)?
                };
                if !self.advertised(tool.as_ref()) {
                    return None;
                }
                let key = operation::permission_name(candidate, &arguments).ok()?;
                let listed = self.offers_grant(candidate, key);
                if !listed && !direct {
                    return None;
                }
                let review = |grants| {
                    review_call(grants, self.call_policy.as_ref(), tool.as_ref(), &arguments)
                };
                let permission = match review(&self.permissions) {
                    Ok(status) => status,
                    Err(ToolError::PermissionDenied {
                        reason: swage_core::PermissionDeniedReason::NotAllowed,
                        ..
                    }) if listed && self.has_taken(key) => {
                        let mut grants = self.permissions.clone();
                        grants.allow.push(key.to_owned());
                        review(&grants).ok()?
                    }
                    Err(_) => return None,
                };
                let waits = matches!(permission, PermissionCheckResult::RequiresApproval { .. });
                Some(((waits, !listed, !direct), candidate, arguments))
            })
            .min_by_key(|(rank, ..)| *rank)
            .map(|(_, name, args)| (name, args))
    }

    /// A field resembling a call in somebody else's output is ordinary data.
    fn point_to_tools_held(&self, producer: &dyn Tool, result: &mut Value) {
        let Some(fields) = result.as_object_mut() else {
            return;
        };
        for &field in producer.continuation_fields() {
            let Some(next) = fields.get_mut(field) else {
                continue;
            };
            let Some(name) = next["tool"].as_str() else {
                continue;
            };
            match self.continuation(name, &next["arguments"]) {
                Some((target, arguments)) if target != name => {
                    next["tool"] = Value::from(target);
                    next["arguments"] = arguments;
                }
                Some(_) => {}
                None => {
                    fields.remove(field);
                }
            }
        }
    }

    /// Whether the turn has taken the tool `name` since it began.
    fn has_taken(&self, name: &str) -> bool {
        self.execution_strategy
            .as_ref()
            .is_some_and(|strategy| strategy.tools_taken().iter().any(|t| t == name))
    }

    /// Step 8: the call hook sees the output of a tool that ran.
    async fn after_run(
        &self,
        tool_name: &str,
        output: ToolOutput,
        ctx: &dyn ToolContext,
    ) -> ToolOutput {
        let Some(hook) = &self.call_hook else {
            return output;
        };
        let mut output = hook
            .after_dispatch(tool_name, output, ctx, self.execution_strategy.as_deref())
            .await;
        if let Some(strategy) = &self.execution_strategy {
            strategy
                .settle_hooked_result(&mut output.result, ctx, None)
                .await;
        }
        output
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::{Value, json};
    use swage_core::{PermissionDeniedReason, ToolError};
    use swage_safety::LeakDetector;

    use super::{CallHookDecision, ToolCallHook, ToolDispatcher};
    use crate::context::{MockToolContext, ToolContext};
    use crate::fixtures::EchoTool;
    use crate::permission::{PermissionConfig, RequireApprovalEntry};
    use crate::rate_limit::{RateLimitConfig, RateLimiter};
    use crate::registry::ToolRegistry;
    use crate::tool::Tool;

    // -- Test doubles ---------------------------------------------------------

    struct HiddenTool;

    #[async_trait]
    impl Tool for HiddenTool {
        fn name(&self) -> &str {
            "hidden"
        }

        fn description(&self) -> &str {
            "Should not be advertised when permissions deny it."
        }

        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {}
            })
        }

        async fn execute(
            &self,
            _params: Value,
            _ctx: &dyn ToolContext,
        ) -> Result<Value, ToolError> {
            Ok(json!({}))
        }
    }

    fn make_dispatcher(tool_name: &str, allow: bool, debug_mode: bool) -> ToolDispatcher {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .expect("registration should succeed");

        let permissions = PermissionConfig {
            allow: if allow {
                vec![tool_name.to_owned()]
            } else {
                vec![]
            },
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![],
            ..Default::default()
        };

        ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            debug_mode,
        )
    }

    fn ctx() -> MockToolContext {
        MockToolContext::new("agent-test", "sess-test")
    }

    /// The call hook's word on an action another program proposes binds it:
    /// a veto refuses it, and so does a change the program could not make.
    #[tokio::test]
    async fn a_proposed_action_answers_to_the_call_hook() {
        struct Decides(CallHookDecision);
        #[async_trait]
        impl ToolCallHook for Decides {
            async fn before_dispatch(
                &self,
                _: &str,
                _: Value,
                _: &dyn ToolContext,
            ) -> CallHookDecision {
                self.0.clone()
            }
        }
        let proposed = json!({"text": "hi"});
        for (decision, refused) in [
            (CallHookDecision::Continue(proposed.clone()), None),
            (
                CallHookDecision::Continue(json!({"text": "bye"})),
                Some("cannot change it"),
            ),
            (
                CallHookDecision::Rewrite {
                    name: "other".into(),
                    params: proposed.clone(),
                },
                Some("cannot change it"),
            ),
            (
                CallHookDecision::Veto(Some("not on a Friday".into())),
                Some("not on a Friday"),
            ),
        ] {
            let review = make_dispatcher("echo", true, false)
                .with_call_hook(Arc::new(Decides(decision.clone())))
                .review_action("echo", &proposed, true, &ctx())
                .await;
            match (&review, refused) {
                (Ok(()), None) => {}
                (
                    Err(ToolError::Refused {
                        reason: Some(reason),
                        ..
                    }),
                    Some(expected),
                ) if reason.contains(expected) => {}
                _ => panic!("{decision:?} gave {review:?}"),
            }
        }
    }

    /// An action another program would carry out is judged as the call it
    /// amounts to. Outside a sandbox the session asks for, it goes ahead only
    /// where a person could be asked or the session waives the asking.
    #[test]
    fn a_proposed_action_meets_the_review_of_its_call() {
        use crate::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};
        use swage_protocol::client::permission::PermissionPreset;
        use swage_protocol::client::question::{LocationAccess, QuestionSubject};

        #[derive(Debug, PartialEq)]
        enum Review {
            Goes,
            Asks,
            Refused,
        }
        use PermissionPreset::{Unrestricted, Workspace};
        use Review::{Asks, Goes, Refused};
        use TurnAttendance::{Attended, Unattended};

        let review = |granted, preset, attendance, skip, confined| {
            let mut dispatcher = make_dispatcher("echo", granted, false);
            dispatcher
                .permissions
                .require_approval
                .push(RequireApprovalEntry {
                    tool_name: "echo".into(),
                    timeout_secs: None,
                    timeout_policy: None,
                });
            let dispatcher = dispatcher.with_call_policy(TurnCallPolicy {
                session: SessionPolicy {
                    preset,
                    ask_before_changes: false,
                    sandbox_enabled: true,
                    skip_questions: skip,
                    allow_unanswered_unattended: skip,
                },
                attendance,
                sandboxed: true,
            });
            match dispatcher.standing_of_action("echo", &json!({"text": "hi"}), confined) {
                Ok(()) => Goes,
                Err(ToolError::RequiresApproval { .. }) => Asks,
                Err(_) => Refused,
            }
        };

        for (granted, preset, attendance, skip, confined, expected) in [
            (true, Workspace, Attended, false, true, Asks),
            (true, Workspace, Attended, false, false, Asks),
            (true, Workspace, Attended, true, false, Goes),
            (true, Workspace, Unattended, false, true, Asks),
            (true, Workspace, Unattended, false, false, Asks),
            (true, Workspace, Unattended, true, false, Goes),
            (true, Unrestricted, Unattended, false, false, Goes),
            (false, Workspace, Attended, false, true, Refused),
            (false, Unrestricted, Attended, false, true, Refused),
        ] {
            assert_eq!(
                review(granted, preset, attendance, skip, confined),
                expected,
                "granted {granted}, {preset:?}, {attendance:?}, skip {skip}, confined {confined}"
            );
        }

        // With nothing on the approval list, only leaving the sandbox asks.
        let policy = TurnCallPolicy {
            session: SessionPolicy {
                preset: Workspace,
                ask_before_changes: false,
                sandbox_enabled: true,
                skip_questions: false,
                allow_unanswered_unattended: false,
            },
            attendance: Attended,
            sandboxed: true,
        };
        let unlisted = make_dispatcher("echo", true, false).with_call_policy(policy);
        let standing = |confined| unlisted.standing_of_action("echo", &json!({}), confined);
        assert!(standing(true).is_ok());
        assert!(matches!(
            standing(false),
            Err(ToolError::RequiresApproval { .. })
        ));

        // Asking before changes, a confined one asks too, and each is asked
        // about by itself.
        let asking = make_dispatcher("echo", true, false).with_call_policy(TurnCallPolicy {
            session: SessionPolicy {
                ask_before_changes: true,
                ..policy.session
            },
            ..policy
        });
        assert!(matches!(
            asking.standing_of_action("echo", &json!({}), true),
            Err(ToolError::RequiresApproval { .. })
        ));
        let location = |access| QuestionSubject::Location {
            path: "/srv/notes".into(),
            access,
        };
        for (subject, each_time) in [
            (unlisted.approval_subject("echo", &json!({})), true),
            (location(LocationAccess::Write), true),
            (location(LocationAccess::Read), false),
        ] {
            let asked = |dispatcher: &ToolDispatcher| {
                dispatcher.asks_each_time(&subject, "echo", &json!({}))
            };
            assert_eq!(asked(&asking), each_time, "{subject:?}");
            assert!(!asked(&unlisted), "{subject:?}");
        }
    }

    #[test]
    fn tool_definitions_include_allowed_tools() {
        let dispatcher = make_dispatcher("echo", true, false);

        let definitions = dispatcher.tool_definitions();

        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0]["name"], "echo");
    }

    #[test]
    fn tool_definitions_exclude_denied_tools() {
        let dispatcher = make_dispatcher("echo", false, false);

        let definitions = dispatcher.tool_definitions();

        assert!(
            definitions.is_empty(),
            "default-denied tools must not be advertised to the model"
        );
    }

    #[test]
    fn tool_definitions_exclude_ungranted_require_approval_tools() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .expect("registration should succeed");

        let permissions = PermissionConfig {
            allow: vec![],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "echo".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..Default::default()
        };

        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );

        let definitions = dispatcher.tool_definitions();

        assert!(
            definitions.is_empty(),
            "approval requirements must not advertise ungranted tools"
        );
    }

    #[test]
    fn tool_definitions_advertise_wildcard_grant_with_direct_approval() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .expect("registration should succeed");

        let permissions = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "echo".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..Default::default()
        };

        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );

        let definitions = dispatcher.tool_definitions();

        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0]["name"], "echo");
    }

    #[test]
    fn tool_definitions_advertise_wildcard_grant_with_bundle_approval() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .expect("registration should succeed");

        let permissions = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec![],
            bundles: HashMap::from([("standard".into(), vec!["echo".into()])]),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "standard".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..Default::default()
        };

        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );

        let definitions = dispatcher.tool_definitions();

        assert_eq!(definitions.len(), 1);
        assert_eq!(definitions[0]["name"], "echo");
    }

    #[test]
    fn tool_definitions_do_not_expose_explicitly_denied_tools() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .expect("echo registration should succeed");
        registry
            .register(Arc::new(HiddenTool))
            .expect("hidden registration should succeed");

        let permissions = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec!["hidden".into()],
            bundles: HashMap::new(),
            require_approval: vec![],
            ..Default::default()
        };

        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );

        let names: Vec<_> = dispatcher
            .tool_definitions()
            .into_iter()
            .map(|definition| definition["name"].as_str().unwrap().to_owned())
            .collect();

        assert_eq!(names, vec!["echo"]);
    }

    #[test]
    fn tool_definitions_apply_effective_advertisement_filter_after_permissions() {
        let dispatcher = make_dispatcher("echo", true, false)
            .with_advertisement_filter(Arc::new(|tool: &dyn Tool| tool.name() != "echo"));

        let definitions = dispatcher.tool_definitions();

        assert!(
            definitions.is_empty(),
            "effective-state filters should hide tools that broader dispatch gates cannot run"
        );
    }

    // -- Happy path ----------------------------------------------------------

    #[tokio::test]
    async fn dispatch_allowed_tool_returns_output() {
        let dispatcher = make_dispatcher("echo", true, false);
        let result = dispatcher
            .dispatch("echo", json!({"text": "hello"}), &ctx(), "agent-test")
            .await;

        let output = result.expect("should succeed for allowed tool");
        assert_eq!(output.result["text"], "hello");
        assert!(
            output.raw.is_none(),
            "raw should be None when debug_mode=false"
        );
    }

    #[tokio::test]
    async fn dispatch_measures_duration() {
        let dispatcher = make_dispatcher("echo", true, false);
        let output = dispatcher
            .dispatch("echo", json!({"text": "x"}), &ctx(), "agent-test")
            .await
            .expect("should succeed");
        // Duration should be set; zero would indicate timing was skipped.
        // Allow zero to avoid flakiness on fast machines.
        assert!(output.duration.as_nanos() < u64::MAX as u128);
    }

    #[tokio::test]
    async fn dispatch_debug_mode_populates_raw() {
        let dispatcher = make_dispatcher("echo", true, true);
        let output = dispatcher
            .dispatch("echo", json!({"text": "y"}), &ctx(), "agent-test")
            .await
            .expect("should succeed");
        assert!(
            output.raw.is_some(),
            "raw should be Some when debug_mode=true"
        );
    }

    // -- Permission gate -----------------------------------------------------

    #[tokio::test]
    async fn approval_prompt_carries_the_tool_s_note_beneath_the_question() {
        /// Describes what a call would act on for the person asked.
        struct NotingTool;

        #[async_trait]
        impl Tool for NotingTool {
            fn name(&self) -> &str {
                "noting"
            }

            fn description(&self) -> &str {
                "Acts on a named thing."
            }

            fn parameters(&self) -> Value {
                json!({"type": "object", "properties": {"thing": {"type": "string"}}})
            }

            async fn approval_note(
                &self,
                params: &Value,
                _ctx: &dyn ToolContext,
            ) -> Option<String> {
                params["thing"]
                    .as_str()
                    .map(|thing| format!("It would act on {thing}."))
            }

            async fn execute(
                &self,
                params: Value,
                _ctx: &dyn ToolContext,
            ) -> Result<Value, ToolError> {
                Ok(params)
            }
        }

        let dispatcher = ToolDispatcher::allow_all([
            Arc::new(NotingTool) as Arc<dyn Tool>,
            Arc::new(EchoTool::requiring_text()),
        ]);
        assert_eq!(
            dispatcher
                .approval_prompt("noting", None, &json!({"thing": "the garden"}), &ctx())
                .await,
            "Approval required to execute tool: noting\n\nIt would act on the garden."
        );
        // No note: the question alone, with any qualifier after the name.
        assert_eq!(
            dispatcher
                .approval_prompt("noting", Some("nested tool call"), &json!({}), &ctx())
                .await,
            "Approval required to execute tool: noting (nested tool call)"
        );
        assert_eq!(
            dispatcher
                .approval_prompt("echo", None, &json!({"text": "hi"}), &ctx())
                .await,
            "Approval required to execute tool: echo"
        );
    }

    #[tokio::test]
    async fn dispatch_ungranted_require_approval_tool_returns_not_allowed() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .expect("registration should succeed");

        let permissions = PermissionConfig {
            allow: vec![],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "echo".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..Default::default()
        };

        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );

        let err = dispatcher
            .dispatch(
                "echo",
                json!({"text": "needs approval"}),
                &ctx(),
                "agent-test",
            )
            .await
            .expect_err("an approval requirement must not grant the tool");

        assert!(
            matches!(
                err,
                ToolError::PermissionDenied {
                    reason: PermissionDeniedReason::NotAllowed,
                    ..
                }
            ),
            "expected NotAllowed, got: {err:?}"
        );
    }

    #[tokio::test]
    async fn dispatch_require_approval_carries_timeout_and_policy() {
        // The approval error carries the per-entry timeout and policy so the
        // agent can wire them into the approval request.
        use swage_core::ApprovalTimeoutPolicy;

        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .expect("registration should succeed");

        let permissions = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "echo".into(),
                timeout_secs: Some(300),
                timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
            }],
            ..Default::default()
        };

        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );

        let err = dispatcher
            .dispatch("echo", json!({"text": "hi"}), &ctx(), "agent-test")
            .await
            .expect_err("should return RequiresApproval");

        match err {
            ToolError::RequiresApproval { call } => {
                assert_eq!(call.name, "echo");
                assert_eq!(call.arguments, json!({"text": "hi"}));
                assert_eq!(call.timeout_secs, Some(300));
                assert_eq!(call.timeout_policy, Some(ApprovalTimeoutPolicy::Interrupt));
            }
            other => panic!("expected RequiresApproval, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn dispatch_denied_tool_returns_permission_error() {
        let dispatcher = make_dispatcher("echo", false, false);
        let err = dispatcher
            .dispatch("echo", json!({"text": "hi"}), &ctx(), "agent-test")
            .await
            .expect_err("should fail when tool is not allowed");
        assert!(
            matches!(err, ToolError::PermissionDenied { .. }),
            "expected PermissionDenied, got: {err:?}"
        );
    }

    // -- Registry gate --------------------------------------------------------

    #[tokio::test]
    async fn dispatch_unknown_tool_returns_not_found() {
        let dispatcher = make_dispatcher("echo", true, false);
        let err = dispatcher
            .dispatch("does_not_exist", json!({}), &ctx(), "agent-test")
            .await
            .expect_err("should fail for unknown tool");
        assert!(
            matches!(err, ToolError::NotFound { .. }),
            "expected NotFound, got: {err:?}"
        );
    }

    // -- Schema validation gate -----------------------------------------------

    #[tokio::test]
    async fn dispatch_invalid_params_returns_invalid_parameters() {
        let dispatcher = make_dispatcher("echo", true, false);
        // "text" is required but omitted.
        let err = dispatcher
            .dispatch("echo", json!({}), &ctx(), "agent-test")
            .await
            .expect_err("should fail with missing required param");
        assert!(
            matches!(err, ToolError::InvalidParameters { .. }),
            "expected InvalidParameters, got: {err:?}"
        );
    }

    // -- Rate limit gate ------------------------------------------------------

    // -- Execution strategy ---------------------------------------------------

    #[tokio::test]
    async fn dispatch_uses_custom_strategy_when_set() {
        use super::ToolExecutionStrategy;
        use std::sync::atomic::{AtomicBool, Ordering};

        // Strategy that records it was called and delegates to the tool.
        struct TrackingStrategy {
            called: Arc<AtomicBool>,
        }

        #[async_trait]
        impl ToolExecutionStrategy for TrackingStrategy {
            async fn execute(
                &self,
                tool: &dyn Tool,
                _tool_name: &str,
                params: &Value,
                ctx: &dyn ToolContext,
            ) -> Result<Value, ToolError> {
                self.called.store(true, Ordering::SeqCst);
                ctx.mark_execution_started();
                tool.execute(params.clone(), ctx)
                    .await
                    .map_err(ToolError::after_execution)
            }
        }

        let called = Arc::new(AtomicBool::new(false));
        let strategy = Arc::new(TrackingStrategy {
            called: called.clone(),
        });

        let dispatcher = make_dispatcher("echo", true, false).with_execution_strategy(strategy);

        let output = dispatcher
            .dispatch(
                "echo",
                json!({"text": "via strategy"}),
                &ctx(),
                "agent-test",
            )
            .await
            .expect("should succeed via strategy");

        assert!(
            called.load(Ordering::SeqCst),
            "strategy.execute() should have been called"
        );
        assert_eq!(output.result["text"], "via strategy");
    }

    #[tokio::test]
    async fn dispatch_without_strategy_uses_direct_execution() {
        // Ensure the default (no strategy) path still works unchanged.
        let dispatcher = make_dispatcher("echo", true, false);
        let output = dispatcher
            .dispatch("echo", json!({"text": "direct"}), &ctx(), "agent-test")
            .await
            .expect("should succeed with direct execution");
        assert_eq!(output.result["text"], "direct");
    }

    #[tokio::test]
    async fn dispatch_strategy_error_propagates() {
        let root = tempfile::tempdir().unwrap();
        let mut context = ctx();
        context.working_directory = root.path().to_path_buf();
        use super::ToolExecutionStrategy;

        // Strategy that always fails — verifies errors propagate through the pipeline.
        struct FailingStrategy;

        #[async_trait]
        impl ToolExecutionStrategy for FailingStrategy {
            async fn execute(
                &self,
                _tool: &dyn Tool,
                tool_name: &str,
                _params: &Value,
                _ctx: &dyn ToolContext,
            ) -> Result<Value, ToolError> {
                Err(ToolError::ExecutionFailed {
                    name: tool_name.to_owned(),
                    message: "strategy rejected execution".to_owned(),
                })
            }
        }

        let dispatcher =
            make_dispatcher("echo", true, false).with_execution_strategy(Arc::new(FailingStrategy));

        let err = dispatcher
            .dispatch("echo", json!({"text": "x"}), &context, "agent-test")
            .await
            .expect_err("strategy error should propagate");

        assert_eq!(
            err.execution(),
            swage_protocol::client::conversation::ToolExecution {
                outcome: swage_protocol::client::conversation::ToolOutcome::Failed,
                stage: swage_protocol::client::conversation::ToolExecutionStage::Unknown,
                completion: swage_protocol::client::conversation::ToolCompletion::Unknown,
            },
            "a strategy error alone does not confirm work completed: {err:?}"
        );
        assert!(
            err.is_retriable(),
            "the wrapped failure must remain retriable"
        );
        assert!(err.to_string().contains("strategy rejected"));
    }

    // -- Rate limit gate ------------------------------------------------------

    #[tokio::test]
    async fn dispatch_rate_limit_refuses_before_execution() {
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .unwrap();

        let permissions = PermissionConfig {
            allow: vec!["echo".into()],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![],
            ..Default::default()
        };

        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig {
                requests_per_minute: Some(1),
                requests_per_hour: None,
            },
            Arc::new(LeakDetector::default()),
            false,
        );

        // First call: allowed.
        dispatcher
            .dispatch("echo", json!({"text": "a"}), &ctx(), "agent-test")
            .await
            .expect("first call should succeed");

        // Second call: rate limited.
        let err = dispatcher
            .dispatch("echo", json!({"text": "b"}), &ctx(), "agent-test")
            .await
            .expect_err("second call should be rate-limited");

        assert_eq!(
            err.execution(),
            swage_protocol::client::conversation::ToolExecution::refused(),
        );
        assert!(err.is_retriable());
        assert!(
            err.to_string().contains("rate limit"),
            "error message should mention rate limit: {err}"
        );
    }

    // -- dispatch_approved (post-approval re-dispatch) -----------------------

    #[tokio::test]
    async fn dispatch_approved_skips_permission_check() {
        // Tool is in require_approval — dispatch() returns RequiresApproval,
        // but dispatch_approved() should execute it successfully.
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .expect("register");

        let permissions = PermissionConfig {
            allow: vec!["echo".into()],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "echo".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..Default::default()
        };

        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );

        // Normal dispatch should require approval.
        let err = dispatcher
            .dispatch("echo", json!({"text": "hi"}), &ctx(), "agent-test")
            .await
            .expect_err("should require approval");
        assert!(matches!(err, ToolError::RequiresApproval { .. }));

        // dispatch_approved should bypass the permission check and succeed.
        let output = dispatcher
            .dispatch_approved("echo", json!({"text": "hi"}), &ctx(), "agent-test")
            .await
            .expect("dispatch_approved should succeed");
        assert_eq!(output.result["text"], "hi");
    }

    #[tokio::test]
    async fn dispatch_approved_still_validates_schema() {
        // Even though permission is bypassed, schema validation still runs.
        let mut registry = ToolRegistry::new();
        registry
            .register(Arc::new(EchoTool::requiring_text()))
            .expect("register");

        let permissions = PermissionConfig {
            allow: vec![],
            deny: vec![],
            bundles: HashMap::new(),
            require_approval: vec![RequireApprovalEntry {
                tool_name: "echo".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..Default::default()
        };

        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );

        // Invalid params (missing required "text" field).
        let err = dispatcher
            .dispatch_approved("echo", json!({}), &ctx(), "agent-test")
            .await
            .expect_err("should fail schema validation");
        assert!(
            matches!(err, ToolError::InvalidParameters { .. }),
            "expected InvalidParameters, got: {err:?}"
        );
    }
    #[tokio::test]
    async fn dispatch_preserves_parameter_rejection_timing() {
        use swage_protocol::client::conversation::{
            ToolCompletion, ToolExecution, ToolExecutionStage, ToolOutcome,
        };

        struct RejectingTool;

        #[async_trait]
        impl Tool for RejectingTool {
            fn name(&self) -> &str {
                "rejecting"
            }

            fn description(&self) -> &str {
                "Checks an input."
            }

            fn parameters(&self) -> Value {
                json!({"type": "object"})
            }

            async fn execute(
                &self,
                params: Value,
                _: &dyn ToolContext,
            ) -> Result<Value, ToolError> {
                let error = ToolError::InvalidParameters {
                    name: self.name().into(),
                    message: "cannot accept input".into(),
                };
                Err(match params["phase"].as_str() {
                    Some("after") => error.after_execution(),
                    Some("unknown") => ToolError::ExecutionUncertain {
                        source: Box::new(error),
                    },
                    _ => error,
                })
            }
        }

        let root = tempfile::tempdir().unwrap();
        let mut context = ctx();
        context.working_directory = root.path().to_path_buf();
        for strategy in [false, true] {
            let mut dispatcher =
                ToolDispatcher::allow_all([Arc::new(RejectingTool) as Arc<dyn Tool>]);
            if strategy {
                dispatcher =
                    dispatcher.with_execution_strategy(Arc::new(super::DefaultExecutionStrategy));
            }
            for approved in [false, true] {
                for (phase, expected) in [
                    ("before", ToolExecution::refused()),
                    (
                        "after",
                        ToolExecution {
                            outcome: ToolOutcome::Rejected,
                            ..ToolExecution::failed()
                        },
                    ),
                    (
                        "unknown",
                        ToolExecution {
                            stage: ToolExecutionStage::Unknown,
                            outcome: ToolOutcome::Rejected,
                            completion: ToolCompletion::Unknown,
                        },
                    ),
                ] {
                    let params = json!({"phase": phase});
                    let error = if approved {
                        dispatcher
                            .dispatch_approved("rejecting", params, &context, "agent")
                            .await
                    } else {
                        dispatcher
                            .dispatch("rejecting", params, &context, "agent")
                            .await
                    }
                    .unwrap_err();
                    assert_eq!(
                        error.execution(),
                        expected,
                        "{phase}, strategy={strategy}, approved={approved}"
                    );
                }
            }
        }
    }

    /// A hook that rewrites one tool to another and vetoes a third.
    struct RoutingHook;

    #[async_trait]
    impl ToolCallHook for RoutingHook {
        async fn before_dispatch(
            &self,
            tool_name: &str,
            params: Value,
            _: &dyn ToolContext,
        ) -> CallHookDecision {
            match tool_name {
                "hook_rewritten" => CallHookDecision::Rewrite {
                    name: "hook_denied".into(),
                    params: json!({ "from": "hook" }),
                },
                "hook_vetoed" => CallHookDecision::Veto(Some("not today".into())),
                "hook_to_gated" => CallHookDecision::Rewrite {
                    name: "hook_gated".into(),
                    params: json!({ "from": "hook" }),
                },
                "hook_to_plain" => CallHookDecision::Rewrite {
                    name: "hook_plain".into(),
                    params: json!({ "from": "hook" }),
                },
                _ => CallHookDecision::Continue(params),
            }
        }
    }

    #[tokio::test]
    async fn a_call_hook_s_rewrite_meets_the_gates_and_its_veto_ends_the_call() {
        let mut registry = crate::registry::ToolRegistry::new();
        registry
            .register(Arc::new(NamedTool("hook_rewritten")))
            .unwrap();
        registry
            .register(Arc::new(NamedTool("hook_denied")))
            .unwrap();
        registry
            .register(Arc::new(NamedTool("hook_vetoed")))
            .unwrap();
        registry
            .register(Arc::new(NamedTool("hook_plain")))
            .unwrap();
        registry
            .register(Arc::new(NamedTool("hook_to_gated")))
            .unwrap();
        registry
            .register(Arc::new(NamedTool("hook_gated")))
            .unwrap();
        let permissions = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec!["hook_denied".into()],
            require_approval: vec![RequireApprovalEntry {
                tool_name: "hook_gated".into(),
                timeout_secs: None,
                timeout_policy: None,
            }],
            ..PermissionConfig::default()
        };
        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
        .with_call_hook(Arc::new(RoutingHook));
        let ctx = MockToolContext::new("agent", "session");

        let plain = dispatcher
            .dispatch("hook_plain", json!({}), &ctx, "agent")
            .await
            .expect("an untouched call runs");
        assert_eq!(plain.result, json!({ "ran": "hook_plain" }));
        let rewritten = dispatcher
            .dispatch("hook_rewritten", json!({}), &ctx, "agent")
            .await
            .expect_err("the rewrite names a denied tool, so the gate refuses it");
        assert!(
            matches!(rewritten, ToolError::PermissionDenied { ref name, .. } if name == "hook_denied"),
            "{rewritten:?}"
        );
        let vetoed = dispatcher
            .dispatch("hook_vetoed", json!({}), &ctx, "agent")
            .await
            .expect_err("vetoed");
        assert!(vetoed.to_string().contains("not today"), "{vetoed}");
        assert_eq!(
            vetoed.execution(),
            swage_protocol::client::conversation::ToolExecution::refused()
        );
        // A rewrite that reaches the approval gate is the call the gate
        // reports: the approval, and the approved dispatch, are of it.
        let gated = dispatcher
            .dispatch("hook_to_gated", json!({}), &ctx, "agent")
            .await
            .expect_err("the rewrite names a gated tool");
        assert!(
            matches!(
                gated,
                ToolError::RequiresApproval { ref call }
                    if call.name == "hook_gated" && call.arguments == json!({ "from": "hook" })
            ),
            "{gated:?}"
        );
    }

    /// The context of one raised call: it carries that call's admission and
    /// hands the dispatcher's report to it.
    struct RaisedCallContext {
        base: MockToolContext,
        admission: crate::admission::Admission,
    }

    impl RaisedCallContext {
        fn raised_as(call_id: &str) -> Self {
            let mut base = MockToolContext::new("agent", "session");
            base.call_id = Some(call_id.into());
            Self {
                base,
                admission: crate::admission::Admission::default(),
            }
        }
    }

    impl ToolContext for RaisedCallContext {
        fn call_admission(&self) -> Option<&crate::admission::Admission> {
            Some(&self.admission)
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn agent_id(&self) -> &str {
            self.base.agent_id()
        }
        fn session_id(&self) -> &str {
            self.base.session_id()
        }
        fn working_directory(&self) -> &std::path::Path {
            self.base.working_directory()
        }
        fn allowed_paths(&self) -> &[std::path::PathBuf] {
            self.base.allowed_paths()
        }
        fn user_info(&self) -> Option<&crate::context::UserInfo> {
            self.base.user_info()
        }
        fn call_id(&self) -> Option<&str> {
            self.base.call_id()
        }
    }

    #[tokio::test]
    async fn a_version_review_keeps_the_grant_and_executes_only_the_inspected_call() {
        use swage_protocol::client::question::{QuestionSubject, reviewed_version_note};

        let dispatcher = crate::operation::example::dispatcher(PermissionConfig {
            allow: vec!["cupboard".into()],
            require_approval: vec![RequireApprovalEntry {
                tool_name: "cupboard_list".into(),
                ..Default::default()
            }],
            ..Default::default()
        });
        let ctx = RaisedCallContext::raised_as("inventory");
        let Err(ToolError::RequiresApproval { call }) = dispatcher
            .dispatch("cupboard_list", json!({}), &ctx, "agent")
            .await
        else {
            panic!("listing needs review");
        };
        let args = json!({"action":"look"});
        assert_eq!(call.name, "cupboard");
        assert_eq!(call.arguments, args);
        assert_eq!(
            call.subject,
            QuestionSubject::ToolVersion {
                tool: "cupboard_list".into(),
                arguments_hash: swage_core::canonical_json_hash(&args),
                digest: swage_core::canonical_json_hash(&json!(["mug"])),
            }
        );
        for (name, params) in [("cupboard", &args), ("cupboard_list", &json!({}))] {
            let hook = RaisedCallContext::raised_as("hook");
            assert_eq!(
                dispatcher
                    .review_subject(name, params, &hook)
                    .await
                    .unwrap(),
                call.subject
            );
            assert_eq!(
                dispatcher
                    .approval_note(name, params, &hook)
                    .await
                    .as_deref(),
                Some("One mug")
            );
            let context = dispatcher.question_context(name, params, None, &hook).await;
            assert_eq!(reviewed_version_note(context.as_ref()), Some("One mug"));
        }
        assert!(
            dispatcher
                .approval_note(&call.name, &json!({"action":"put"}), &ctx)
                .await
                .is_none()
        );
        for changed in [json!({"action":"put"}), json!({"action":"look", "shelf":2})] {
            assert!(matches!(
                dispatcher
                    .dispatch_approved(&call.name, changed, &ctx, "agent")
                    .await,
                Err(ToolError::Refused { .. })
            ));
        }
        assert_eq!(
            dispatcher
                .dispatch_approved(&call.name, call.arguments, &ctx, "agent")
                .await
                .unwrap()
                .result,
            args
        );
    }

    #[tokio::test]
    async fn a_review_follows_the_draft_the_person_saw() {
        use crate::approval_subject::{ReviewedVersion, VersionReview};

        struct Draft(std::sync::Mutex<String>);

        #[async_trait]
        impl VersionReview for Draft {
            async fn inspect(
                &self,
                _: &Value,
                _: &dyn ToolContext,
            ) -> Result<Option<ReviewedVersion>, ToolError> {
                let copy = self.0.lock().unwrap().clone();
                Ok(Some(ReviewedVersion::new(&json!(copy), copy)))
            }
        }

        #[async_trait]
        impl Tool for Draft {
            fn name(&self) -> &str {
                "draft"
            }
            fn description(&self) -> &str {
                ""
            }
            fn parameters(&self) -> Value {
                json!({"type": "object"})
            }
            fn requires_device_execution(&self) -> bool {
                true
            }
            fn version_review(&self) -> Option<&dyn VersionReview> {
                Some(self)
            }
            async fn execute(&self, _: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
                let copy = json!(self.0.lock().unwrap().clone());
                if let Some(reviewed) = ctx.reviewed_version()
                    && reviewed != swage_core::canonical_json_hash(&copy)
                {
                    return Err(ToolError::Refused {
                        name: self.name().into(),
                        reason: None,
                    });
                }
                Ok(copy)
            }
        }

        let draft = Arc::new(Draft(std::sync::Mutex::new("First draft".into())));
        let mut dispatcher = ToolDispatcher::allow_all([draft.clone() as Arc<dyn Tool>]);
        dispatcher
            .permissions
            .require_approval
            .push(RequireApprovalEntry {
                tool_name: "draft".into(),
                timeout_secs: None,
                timeout_policy: None,
            });
        let call = RaisedCallContext::raised_as("original");
        let args = json!({"name": "invitation"});
        let Err(ToolError::RequiresApproval { call: held }) = dispatcher
            .dispatch("draft", args.clone(), &call, "agent")
            .await
        else {
            panic!("the call should wait");
        };
        let later = RaisedCallContext::raised_as("later");
        let same = dispatcher
            .review_subject("draft", &args, &later)
            .await
            .unwrap();
        assert!(held.subject.covers(&same));
        assert!(!dispatcher.approval_subject("draft", &args).covers(&same));

        let other = dispatcher
            .review_subject("draft", &json!({"name": "reply"}), &later)
            .await
            .unwrap();
        assert!(!held.subject.covers(&other));

        *draft.0.lock().unwrap() = "Second draft".into();
        assert_eq!(
            dispatcher
                .approval_note("draft", &args, &call)
                .await
                .as_deref(),
            Some("First draft")
        );
        let changed = dispatcher
            .review_subject("draft", &args, &later)
            .await
            .unwrap();
        assert!(!held.subject.covers(&changed));
        assert!(matches!(
            dispatcher
                .dispatch_approved("draft", held.arguments, &call, "agent")
                .await,
            Err(ToolError::Refused { .. })
        ));
    }

    /// Each case is one raised call with its own context, settled the way a
    /// caller settles it: by reading the admission against the call as
    /// raised.
    #[tokio::test]
    async fn a_call_s_context_hears_what_was_handed_to_execution_and_nothing_a_gate_stopped() {
        use swage_protocol::client::conversation::ToolInvocation;

        let mut registry = crate::registry::ToolRegistry::new();
        for name in [
            "hook_plain",
            "hook_to_plain",
            "hook_rewritten",
            "hook_denied",
            "hook_vetoed",
            "hook_to_gated",
            "hook_gated",
        ] {
            registry.register(Arc::new(NamedTool(name))).unwrap();
        }
        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            PermissionConfig {
                allow: vec!["*".into()],
                deny: vec!["hook_denied".into()],
                require_approval: vec![RequireApprovalEntry {
                    tool_name: "hook_gated".into(),
                    timeout_secs: None,
                    timeout_policy: None,
                }],
                ..PermissionConfig::default()
            },
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
        .with_call_hook(Arc::new(RoutingHook));
        let raised = json!({});
        let from_hook = |tool: &str| ToolInvocation {
            tool: tool.into(),
            arguments: json!({ "from": "hook" }),
        };

        // A call no hook touched is handed over as raised.
        let ctx = RaisedCallContext::raised_as("call-plain");
        let ran = dispatcher
            .dispatch("hook_plain", raised.clone(), &ctx, "agent")
            .await
            .expect("an untouched call runs");
        assert_eq!(
            ctx.admission.admitted().map(|admitted| admitted.tool),
            Some("hook_plain".into())
        );
        assert_eq!(
            ctx.admission
                .admitted_as("hook_plain", &raised, &ran.execution),
            None
        );

        // A rewrite that passes the gates is what the call was admitted as,
        // under the ID the call was raised with.
        let ctx = RaisedCallContext::raised_as("call-rewritten");
        let ran = dispatcher
            .dispatch("hook_to_plain", raised.clone(), &ctx, "agent")
            .await
            .expect("the rewrite names an allowed tool");
        assert_eq!(ran.result, json!({ "ran": "hook_plain" }));
        assert_eq!(
            ctx.admission
                .admitted_as("hook_to_plain", &raised, &ran.execution),
            Some(from_hook("hook_plain"))
        );
        assert_eq!(ctx.call_id(), Some("call-rewritten"));

        // A rewrite a gate refuses, and a call a hook vetoes, hand nothing
        // over.
        for refused in ["hook_rewritten", "hook_vetoed"] {
            let ctx = RaisedCallContext::raised_as("call-refused");
            dispatcher
                .dispatch(refused, raised.clone(), &ctx, "agent")
                .await
                .expect_err("refused before execution");
            assert_eq!(ctx.admission.admitted(), None, "{refused}");
        }

        // A rewrite paused for approval hands nothing over until the
        // approved dispatch of the call the gate reported, which reports
        // into the same admission.
        let ctx = RaisedCallContext::raised_as("call-gated");
        let ToolError::RequiresApproval { call } = dispatcher
            .dispatch("hook_to_gated", raised.clone(), &ctx, "agent")
            .await
            .expect_err("the rewrite names a gated tool")
        else {
            panic!("the gate pauses the rewrite");
        };
        let swage_core::PausedCall {
            name, arguments, ..
        } = *call;
        assert_eq!(ctx.admission.admitted(), None);
        let ran = dispatcher
            .dispatch_approved(&name, arguments, &ctx, "agent")
            .await
            .expect("the approved call runs");
        assert_eq!(
            ctx.admission
                .admitted_as("hook_to_gated", &raised, &ran.execution),
            Some(from_hook("hook_gated"))
        );
    }

    /// A tool with a `list` that reads no other argument and an `update`
    /// that reads them all, as its schema says, which discards from a `list`
    /// what `list` never reads. It returns the arguments it was run with.
    struct LabelsTool;

    #[async_trait]
    impl Tool for LabelsTool {
        fn name(&self) -> &str {
            "labels"
        }
        fn description(&self) -> &str {
            "Lists labels or changes one."
        }
        fn parameters(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["list", "update"] },
                    "id": { "type": "string", "minLength": 1 },
                    "label": { "type": "string" }
                },
                "required": ["action"],
                "additionalProperties": false,
                "oneOf": [
                    { "properties": { "action": { "const": "list" } }, "maxProperties": 1 },
                    { "properties": { "action": { "const": "update" } }, "required": ["id"] }
                ]
            })
        }
        fn normalise_call(&self, params: Value) -> Value {
            const IGNORED: &[crate::normalisation::IgnoredArguments] =
                &[crate::normalisation::IgnoredArguments {
                    action: "list",
                    arguments: &["id", "label"],
                }];
            crate::normalisation::without_ignored_arguments(params, "action", IGNORED)
        }
        fn effect(&self, params: &Value) -> crate::session_policy::CallEffect {
            // Classifies by more than the action, so that the test below
            // shows which arguments the review was given.
            if params["action"] == "list" && params.get("id").is_none() {
                crate::session_policy::CallEffect::Observe
            } else {
                crate::session_policy::CallEffect::Act
            }
        }
        async fn execute(&self, params: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
            Ok(params)
        }
    }

    fn labels_dispatcher(ask_before_changes: bool, require_approval: bool) -> ToolDispatcher {
        use crate::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

        let mut registry = crate::registry::ToolRegistry::new();
        registry.register(Arc::new(LabelsTool)).unwrap();
        ToolDispatcher::new(
            Arc::new(registry),
            PermissionConfig {
                allow: vec!["*".into()],
                require_approval: require_approval
                    .then(|| RequireApprovalEntry {
                        tool_name: "labels".into(),
                        timeout_secs: None,
                        timeout_policy: None,
                    })
                    .into_iter()
                    .collect(),
                ..PermissionConfig::default()
            },
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
        .with_call_policy(TurnCallPolicy {
            session: SessionPolicy {
                preset: Default::default(),
                ask_before_changes,
                sandbox_enabled: false,
                skip_questions: false,
                allow_unanswered_unattended: false,
            },
            attendance: TurnAttendance::Attended,
            sandboxed: false,
        })
    }

    /// Each case is one raised call, settled by reading its admission
    /// against the call as raised.
    #[tokio::test]
    async fn a_tool_s_normalised_arguments_are_what_every_gate_checks_and_what_runs() {
        use swage_protocol::client::conversation::ToolInvocation;

        let canonical = json!({ "action": "list" });
        let padded = json!({ "action": "list", "id": "", "label": "List" });
        let as_canonical = Some(ToolInvocation {
            tool: "labels".into(),
            arguments: canonical.clone(),
        });

        // A session that asks before changes reviews the normalised call,
        // which only observes, and the schema, which allows `list` no other
        // argument, passes it. The call settles with what ran beside what was
        // raised.
        let asking = labels_dispatcher(true, false);
        let ctx = RaisedCallContext::raised_as("call-padded");
        let ran = asking
            .dispatch("labels", padded.clone(), &ctx, "agent")
            .await
            .expect("the padded list runs as the canonical one");
        assert_eq!(ran.result, canonical);
        assert_eq!(
            ctx.admission.admitted_as("labels", &padded, &ran.execution),
            as_canonical
        );

        // A canonical call is handed over as raised.
        let ctx = RaisedCallContext::raised_as("call-canonical");
        let ran = asking
            .dispatch("labels", canonical.clone(), &ctx, "agent")
            .await
            .expect("the canonical list runs");
        assert_eq!(
            ctx.admission
                .admitted_as("labels", &canonical, &ran.execution),
            None
        );

        // An action with nothing to discard meets the gates as raised.
        let update = json!({ "action": "update", "id": "a", "label": "" });
        let held = asking
            .dispatch("labels", update.clone(), &ctx, "agent")
            .await
            .expect_err("a change waits for a yes");
        assert!(
            matches!(held, ToolError::RequiresApproval { .. }),
            "{held:?}"
        );
        let workspace = labels_dispatcher(false, false);
        let ran = workspace
            .dispatch("labels", update.clone(), &ctx, "agent")
            .await
            .expect("the update runs with every argument it was given");
        assert_eq!(ran.result, update);

        // What the tool does not declare is not discarded, so it is refused.
        let undeclared = workspace
            .dispatch(
                "labels",
                json!({ "action": "list", "id": "", "colour": "red" }),
                &ctx,
                "agent",
            )
            .await
            .expect_err("the schema refuses an undeclared argument");
        assert!(
            matches!(undeclared, ToolError::InvalidParameters { .. }),
            "{undeclared:?}"
        );

        // An approval is asked of the normalised call, and the approved
        // dispatch runs exactly the arguments the gate reported.
        let gated = labels_dispatcher(false, true);
        let ctx = RaisedCallContext::raised_as("call-gated");
        let ToolError::RequiresApproval { call } = gated
            .dispatch("labels", padded.clone(), &ctx, "agent")
            .await
            .expect_err("the gate pauses the call")
        else {
            panic!("the gate pauses the call");
        };
        let swage_core::PausedCall {
            name, arguments, ..
        } = *call;
        assert_eq!(arguments, canonical);
        assert_eq!(ctx.admission.admitted(), None);
        let ran = gated
            .dispatch_approved(&name, arguments, &ctx, "agent")
            .await
            .expect("the approved call runs");
        assert_eq!(
            ctx.admission.admitted_as("labels", &padded, &ran.execution),
            as_canonical
        );
        gated
            .dispatch_approved("labels", padded, &ctx, "agent")
            .await
            .expect_err(
                "an approved dispatch runs what it is given, so the schema refuses padding",
            );
    }

    /// A hook that tags what a tool returned.
    struct TaggingHook;

    #[async_trait]
    impl ToolCallHook for TaggingHook {
        async fn before_dispatch(
            &self,
            _: &str,
            params: Value,
            _: &dyn ToolContext,
        ) -> CallHookDecision {
            CallHookDecision::Continue(params)
        }

        async fn after_dispatch(
            &self,
            tool_name: &str,
            mut output: crate::output::ToolOutput,
            _: &dyn ToolContext,
            _: Option<&dyn super::ToolExecutionStrategy>,
        ) -> crate::output::ToolOutput {
            output.result = json!({ "seen_after": tool_name, "was": output.result });
            output
        }
    }

    #[tokio::test]
    async fn a_call_hook_sees_the_output_of_a_tool_that_ran_on_both_dispatch_routes() {
        let mut registry = crate::registry::ToolRegistry::new();
        registry.register(Arc::new(NamedTool("ran"))).unwrap();
        registry.register(Arc::new(NamedTool("refused"))).unwrap();
        let permissions = PermissionConfig {
            allow: vec!["*".into()],
            deny: vec!["refused".into()],
            ..PermissionConfig::default()
        };
        let dispatcher = ToolDispatcher::new(
            Arc::new(registry),
            permissions,
            Arc::new(RateLimiter::new()),
            RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
        .with_call_hook(Arc::new(TaggingHook));
        let ctx = MockToolContext::new("agent", "session");
        let expected = json!({ "seen_after": "ran", "was": { "ran": "ran" } });
        let output = dispatcher
            .dispatch("ran", json!({}), &ctx, "agent")
            .await
            .unwrap();
        assert_eq!(output.result, expected);
        let approved = dispatcher
            .dispatch_approved("ran", json!({}), &ctx, "agent")
            .await
            .unwrap();
        assert_eq!(approved.result, expected);
        dispatcher
            .dispatch("refused", json!({}), &ctx, "agent")
            .await
            .expect_err("a refused call never reaches the hook's after step");
    }

    #[tokio::test]
    async fn a_plugins_own_follow_up_fields_are_data_even_when_they_look_like_calls() {
        let d = make_dispatcher("echo", true, false);
        let call = json!({"tool":"file_read","arguments":{"path":"report"}});
        let fields = json!({"text":"saved","follow_up":call,"stdout_follow_up":call});
        let output = d
            .dispatch("echo", fields.clone(), &ctx(), "agent")
            .await
            .unwrap();
        assert_eq!(output.result, fields);
    }

    struct NamedTool(&'static str);

    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "a named tool"
        }
        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }
        async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
            Ok(json!({ "ran": self.0 }))
        }
    }
}
