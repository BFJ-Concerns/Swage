//! Tool execution context — the opaque boundary between tools and agent internals.

use std::any::Any;
use std::path::{Path, PathBuf};

use swage_protocol::client::question::AnswerScope;
pub use swage_protocol::device::{SerializableToolContext, ToolOutputLocation, UserInfo};

/// Where a call's tool output is kept, beneath its tool-output directory (or
/// its working directory where it has none). Only this subtree of the
/// directory is read as tool output.
pub const TOOL_OUTPUT_ROOT: &str = ".swage/tool-output";

/// The least time between two reports a caller shows of one call.
pub const REPORT_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// What a running call has done so far, as the tool tells it. The caller
/// shows each report against the call while it runs
/// ([`each_report`](Self::each_report)). A call a Stop or a shutdown cuts
/// short returns nothing, so its caller settles it with the latest report
/// beside the cancellation: the conversation then says what the call had
/// already done. A tool reports in words a person and a model read, and
/// reports again as it does more; the latest report stands. Clones share one
/// account.
///
/// A call that runs calls of its own on the session's behalf (a program, a
/// plugin) registers each one with [`nested_call`](Self::nested_call). A
/// nested call cut short with its caller settles its own record, and the
/// caller's settler waits for that with
/// [`nested_calls_settled`](Self::nested_calls_settled) before it says the
/// turn has ended. A nested call that finished has a result of its own, so
/// its reports leave the caller's account ([`NestedCallProgress::finished`]).
#[derive(Clone, Debug, Default)]
pub struct CallProgress {
    account: std::sync::Arc<tokio::sync::watch::Sender<Option<String>>>,
    nested: std::sync::Arc<std::sync::Mutex<Vec<NestedCallWatch>>>,
    /// Set when the caller's turn is ending on its own (such as a question
    /// timeout) and will settle every open call in that ending's write, so
    /// dropped nested calls leave their settlement to it instead of racing
    /// ahead as cancellations. Shared with registered nested calls.
    settle_with_turn: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// A registered nested call, as its caller's settler watches it.
#[derive(Debug)]
struct NestedCallWatch {
    tool_name: String,
    progress: CallProgress,
    settled: tokio::sync::watch::Receiver<()>,
    standing: std::sync::Arc<std::sync::Mutex<NestedCallStanding>>,
}

/// What a nested call's side has told its caller of the call itself.
#[derive(Debug, Default)]
struct NestedCallStanding {
    call_id: Option<String>,
    stop: Option<crate::call_stop::CallStop>,
    finished: bool,
}

/// A nested call left without a result, for its turn's ending to settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnfinishedNestedCall {
    /// The id its record has, once that is there.
    pub call_id: String,
    /// What it had done, as [`CallProgress::cut_short_account`] tells it;
    /// none where it had reported nothing, as a call still waiting for a yes
    /// to start has not.
    pub account: Option<String>,
    /// How far it had got ([`NestedCallProgress::cut_short_execution`]).
    pub execution: Option<swage_protocol::client::conversation::ToolExecution>,
}

/// A nested call's side of its registration: its own [`CallProgress`], and
/// the signal that it has settled, given by dropping this.
#[derive(Debug)]
pub struct NestedCallProgress {
    progress: CallProgress,
    standing: std::sync::Arc<std::sync::Mutex<NestedCallStanding>>,
    _settled: tokio::sync::watch::Sender<()>,
}

impl NestedCallProgress {
    /// Where the nested call reports what it has done.
    pub fn progress(&self) -> &CallProgress {
        &self.progress
    }

    /// Name the call, before its record is made: a turn that ends meanwhile
    /// then finds the record, and can say how far the call had got.
    pub fn raised_as(&self, call_id: impl Into<String>) {
        self.standing().call_id = Some(call_id.into());
    }

    /// Name the call's own stop, which hears how far the call has got.
    pub fn stops_with(&self, stop: &crate::call_stop::CallStop) {
        self.standing().stop = Some(stop.clone());
    }

    /// How far the call had got, for one cut short, where its stop was named
    /// ([`stops_with`](Self::stops_with)). None where that is not known: what
    /// a call says it had done outweighs having no word that it started.
    pub fn cut_short_execution(
        &self,
    ) -> Option<swage_protocol::client::conversation::ToolExecution> {
        let stop = self.standing().stop.clone();
        how_far(stop.as_ref(), &self.progress)
    }

    /// The call finished and its record holds its result, so what it
    /// reported on the way is no part of what its caller had done.
    pub fn finished(self) {
        self.standing().finished = true;
    }

    fn standing(&self) -> std::sync::MutexGuard<'_, NestedCallStanding> {
        self.standing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn how_far(
    stop: Option<&crate::call_stop::CallStop>,
    progress: &CallProgress,
) -> Option<swage_protocol::client::conversation::ToolExecution> {
    use swage_protocol::client::conversation::ToolCompletion;
    stop.map(crate::call_stop::CallStop::interrupted_execution)
        .filter(|execution| {
            execution.completion != ToolCompletion::NotRun || progress.cut_short_account().is_none()
        })
}

impl NestedCallWatch {
    /// The call, unless it has finished.
    fn unfinished(&self) -> Option<UnfinishedWatch> {
        let standing = self
            .standing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (!standing.finished).then(|| UnfinishedWatch {
            tool_name: self.tool_name.clone(),
            progress: self.progress.clone(),
            call_id: standing.call_id.clone(),
            stop: standing.stop.clone(),
        })
    }
}

/// A registered nested call that has not finished, as it stands now.
struct UnfinishedWatch {
    tool_name: String,
    progress: CallProgress,
    call_id: Option<String>,
    stop: Option<crate::call_stop::CallStop>,
}

impl CallProgress {
    /// Replace the account of what the call has done so far.
    pub fn report(&self, account: impl Into<String>) {
        self.account.send_replace(Some(account.into()));
    }

    /// Hand `show` each report made from now on, for as long as this is
    /// polled beside the call. Reports closer together than
    /// [`REPORT_INTERVAL`] are shown as the latest of them, so a tool may
    /// report as often as it likes.
    pub fn each_report(
        &self,
        mut show: impl FnMut(String),
    ) -> impl Future<Output = std::convert::Infallible> {
        // Subscribed here rather than at the first poll, which a caller that
        // polls the call first would reach after the call's first report.
        let account = std::sync::Arc::clone(&self.account);
        let mut reports = account.subscribe();
        async move {
            loop {
                // `account` keeps the sender open, so the wait never fails.
                let _ = reports.changed().await;
                let report = reports.borrow_and_update().clone();
                if let Some(report) = report {
                    show(report);
                }
                tokio::time::sleep(REPORT_INTERVAL).await;
            }
        }
    }

    /// The latest account the call reported, if it reported one.
    pub fn account(&self) -> Option<String> {
        self.account.borrow().clone()
    }

    /// Register a call of `tool_name` this call runs on the session's
    /// behalf. The nested call holds the returned progress until it has
    /// settled, cut short or not, and drops it then.
    pub fn nested_call(&self, tool_name: impl Into<String>) -> NestedCallProgress {
        let (sender, settled) = tokio::sync::watch::channel(());
        let progress = CallProgress {
            settle_with_turn: std::sync::Arc::clone(&self.settle_with_turn),
            ..CallProgress::default()
        };
        let standing = std::sync::Arc::<std::sync::Mutex<NestedCallStanding>>::default();
        self.nested
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(NestedCallWatch {
                tool_name: tool_name.into(),
                progress: progress.clone(),
                settled,
                standing: std::sync::Arc::clone(&standing),
            });
        NestedCallProgress {
            progress,
            standing,
            _settled: sender,
        }
    }

    /// Leave cut-short nested calls under this call for the turn's own ending
    /// to settle, rather than settling them independently on drop.
    pub fn settle_nested_with_turn(&self) {
        self.settle_with_turn
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Whether the turn's own ending will settle cut-short nested calls.
    pub fn nested_settles_with_turn(&self) -> bool {
        self.settle_with_turn
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// What the call had done, as a call cut short is settled with: its own
    /// latest report, then what each call it ran and left unfinished had
    /// reported, named by tool. None where nothing reported anything.
    pub fn cut_short_account(&self) -> Option<String> {
        let parts: Vec<String> = self
            .account()
            .into_iter()
            .chain(self.unfinished_nested().into_iter().filter_map(|call| {
                call.progress
                    .cut_short_account()
                    .map(|account| format!("{} {account}", call.tool_name))
            }))
            .collect();
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// Every unfinished call under this one, at any depth, that was named
    /// ([`NestedCallProgress::raised_as`]): what its turn settles it with
    /// where it has not settled itself.
    pub fn unfinished_nested_calls(&self) -> Vec<UnfinishedNestedCall> {
        self.unfinished_nested()
            .into_iter()
            .flat_map(|call| {
                call.call_id
                    .map(|call_id| UnfinishedNestedCall {
                        call_id,
                        account: call.progress.cut_short_account(),
                        execution: how_far(call.stop.as_ref(), &call.progress),
                    })
                    .into_iter()
                    .chain(call.progress.unfinished_nested_calls())
            })
            .collect()
    }

    fn unfinished_nested(&self) -> Vec<UnfinishedWatch> {
        self.nested
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .filter_map(NestedCallWatch::unfinished)
            .collect()
    }

    /// Wait, up to `limit`, until every call registered under this one —
    /// and under those, in turn — has settled. Returns whether they all did.
    pub async fn nested_calls_settled(&self, limit: std::time::Duration) -> bool {
        tokio::time::timeout(limit, self.all_nested_settled())
            .await
            .is_ok()
    }

    fn all_nested_settled(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let watches: Vec<_> = self
                .nested
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .iter()
                .map(|watch| (watch.progress.clone(), watch.settled.clone()))
                .collect();
            for (progress, mut settled) in watches {
                // Changes are never sent: the wait ends when the sender goes.
                while settled.changed().await.is_ok() {}
                progress.all_nested_settled().await;
            }
        })
    }
}

/// Context passed to every tool execution.
///
/// Provides the tool with access to agent and session identity, filesystem
/// constraints, and optional user identity — without exposing agent internals.
/// Must be object-safe so tools can accept `&dyn ToolContext`.
pub trait ToolContext: Send + Sync {
    fn as_any(&self) -> &dyn Any;
    fn agent_id(&self) -> &str;
    fn session_id(&self) -> &str;
    fn working_directory(&self) -> &Path;
    fn allowed_paths(&self) -> &[PathBuf];
    // Note: returns Option<&UserInfo> rather than Option<UserInfo> to avoid
    // allocating on every call, but this is fine because &UserInfo is a reference
    // into the concrete type's storage.
    fn user_info(&self) -> Option<&UserInfo>;

    /// The execution's live question gate. If policy requires an answer and
    /// this capability is absent, the tool must refuse the action.
    fn questions(&self) -> Option<std::sync::Arc<dyn crate::question::AskQuestion>> {
        None
    }

    fn tool_output_directory(&self) -> Option<&Path> {
        None
    }

    /// How many images of its tools' results the model that made the call is
    /// sent, the newest first. Absent where the context was not built for a
    /// model's call.
    fn result_images_carried(&self) -> Option<usize> {
        None
    }

    /// The LLM's call_id for the current tool invocation.
    ///
    /// Available when the tool is dispatched as part of an LLM tool-use round.
    /// Tools that spawn sub-tool calls (e.g. python_execute) use this as the
    /// parent_call_id for nesting.
    fn call_id(&self) -> Option<&str> {
        None
    }

    /// The record of the current tool invocation in its turn: what tells
    /// two calls of one turn apart where they share a call id.
    fn tool_call_record_id(&self) -> Option<uuid::Uuid> {
        None
    }

    /// The [`Admission`](crate::admission::Admission) of the raised call
    /// this context serves, which the dispatcher hands the call to when it
    /// has passed every gate — as raised, or as a hook left it — and whose
    /// module says who reads it and where it is recorded. A context that
    /// wraps another for a nested call has none of the wrapped call's: the
    /// nested call is not the call the wrapped context serves.
    fn call_admission(&self) -> Option<&crate::admission::Admission> {
        None
    }

    /// The digest of the identity the question described, where this call
    /// had a version review. A nested call has its own, never its parent's.
    fn reviewed_version(&self) -> Option<String> {
        match self.call_admission()?.review()? {
            swage_protocol::client::question::QuestionSubject::ToolVersion { digest, .. } => {
                Some(digest)
            }
            _ => None,
        }
    }

    /// The execution strategy's report that the admitted call's work is
    /// starting, from which a call cancelled mid-flight is settled as
    /// started or not.
    fn mark_execution_started(&self) {
        if let Some(stop) = self.call_stop() {
            stop.report_execution(crate::call_stop::CutOff::Started.execution());
        }
    }

    /// Where the running call reports what it has done so far, for a
    /// caller that shows it as the call runs, and settles the call with it
    /// if it is cut short before it returns.
    /// Absent where nothing would read the report.
    fn call_progress(&self) -> Option<&CallProgress> {
        None
    }

    /// The [`CallStop`](crate::call_stop::CallStop) of the raised call this
    /// context serves, through which whatever runs the call's work hears
    /// its turn's stop and says what became of the call; the module says
    /// who attends it, who raises it and how long the answer may take. A
    /// context that wraps another for a nested call has none of the wrapped
    /// call's, and a context with none serves a call that ends by being
    /// dropped.
    fn call_stop(&self) -> Option<&crate::call_stop::CallStop> {
        None
    }

    /// What a program this call starts on the host is given in its
    /// environment beside the environment every program has. A program run in
    /// a sandbox has the same from the sandbox's own policy.
    fn program_environment(&self) -> &[(String, String)] {
        &[]
    }

    /// What tells the programs this call starts from those of the turn's
    /// other calls. They are given it in their environment wherever they
    /// run, since a sandbox's own policy is every call's.
    fn call_environment(&self) -> &[(String, String)] {
        &[]
    }

    /// The turn_id for the currently executing turn.
    ///
    /// Available when the dispatcher is invoked from within an agent turn.
    /// Used by tools that need to persist auxiliary records against the turn.
    fn turn_id(&self) -> Option<uuid::Uuid> {
        None
    }
}

impl dyn ToolContext + '_ {
    /// Ask about the action that the call's policy requires a person to review.
    /// A tool waits before performing the action, even when it has already
    /// done other work in this invocation.
    ///
    /// ```
    /// # use swage_core::ToolError;
    /// # use swage_tool::{context::ToolContext, question::ToolQuestion};
    /// # use swage_protocol::client::question::QuestionSubject;
    /// # async fn review(ctx: &dyn ToolContext, tool: &str, args: serde_json::Value, subject: QuestionSubject) -> Result<(), ToolError> {
    /// // The nested dispatcher has checked the grant and requested review:
    /// // `subject` is the one its `ToolError::RequiresApproval` carried.
    /// ctx.ask(ToolQuestion {
    ///     subject,
    ///     tool_name: tool.into(),
    ///     arguments: args,
    ///     prompt: format!("Allow {tool} to run?"),
    ///     context: None,
    ///     timeout_secs: None,
    ///     timeout_policy: None,
    ///     hook_name: None,
    ///     under_way: None,
    ///     gone: None,
    /// }).await?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn ask(
        &self,
        question: crate::question::ToolQuestion,
    ) -> Result<AnswerScope, swage_core::ToolError> {
        self.ask_with_marks(question).await.map(|(scope, _)| scope)
    }

    /// For the dispatcher that carries a reviewed login into execution.
    pub async fn ask_with_marks(
        &self,
        question: crate::question::ToolQuestion,
    ) -> Result<(AnswerScope, Option<u32>), swage_core::ToolError> {
        let name = question.tool_name.clone();
        let subject = question.subject.clone();
        let answer = match self.questions() {
            Some(gate) => gate.ask_with_marks(question).await,
            None => Err(crate::question::QuestionError::Unavailable),
        };
        answer.map_err(|error| error.into_tool_error(name, &subject))
    }
}

/// Whether a context's working directory and every allowed path lie under
/// one of `workspace_roots`. Both sides of a device connection apply it —
/// the gateway before it invokes, the device before it runs — so a context
/// that escapes the device's workspace is refused wherever it is seen.
pub fn context_within_workspaces(ctx: &dyn ToolContext, workspace_roots: &[PathBuf]) -> bool {
    let canonical_roots = workspace_roots
        .iter()
        .map(|root| root.canonicalize().unwrap_or_else(|_| root.to_path_buf()))
        .collect::<Vec<_>>();

    path_within_any_workspace(ctx.working_directory(), &canonical_roots)
        && ctx
            .tool_output_directory()
            .is_none_or(|directory| path_within_any_workspace(directory, &canonical_roots))
        && ctx
            .allowed_paths()
            .iter()
            .all(|path| path_within_any_workspace(path, &canonical_roots))
}

/// Whether `path` lies under one of `workspace_roots`: symlinks resolved
/// where the path exists, `.` and `..` resolved lexically where it does
/// not, so a path that has yet to be created cannot name its way out of
/// the workspace through a parent component.
pub fn path_within_any_workspace(path: &Path, workspace_roots: &[PathBuf]) -> bool {
    let candidate = path
        .canonicalize()
        .unwrap_or_else(|_| normalise_lexically(path));
    workspace_roots
        .iter()
        .any(|root| candidate.starts_with(root))
}

/// Resolve `.` and `..` components without touching the filesystem. A
/// `..` at the root stays at the root.
fn normalise_lexically(path: &Path) -> PathBuf {
    use std::path::Component;

    let mut normalised = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    normalised.components().next_back(),
                    None | Some(Component::RootDir) | Some(Component::Prefix(_))
                ) {
                    normalised.pop();
                }
            }
            other => normalised.push(other.as_os_str()),
        }
    }
    normalised
}

/// Snapshot an opaque context into the serialisable wire representation.
pub fn serialise_tool_context(ctx: &dyn ToolContext) -> SerializableToolContext {
    SerializableToolContext {
        file_reader: None,
        agent_id: ctx.agent_id().to_owned(),
        session_id: ctx.session_id().to_owned(),
        working_directory: ctx.working_directory().to_owned(),
        allowed_paths: ctx.allowed_paths().to_owned(),
        tool_output_directory: ctx
            .tool_output_directory()
            .map(|directory| ToolOutputLocation {
                directory: directory.to_path_buf(),
            }),
        user_info: ctx.user_info().cloned(),
        call_id: ctx.call_id().map(ToOwned::to_owned),
        tool_call_record_id: ctx.tool_call_record_id(),
        turn_id: ctx.turn_id(),
        result_images_carried: ctx.result_images_carried(),
    }
}

impl ToolContext for SerializableToolContext {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn agent_id(&self) -> &str {
        &self.agent_id
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    fn allowed_paths(&self) -> &[PathBuf] {
        &self.allowed_paths
    }

    fn tool_output_directory(&self) -> Option<&Path> {
        self.tool_output_directory
            .as_ref()
            .map(|location| location.directory.as_path())
    }

    fn user_info(&self) -> Option<&UserInfo> {
        self.user_info.as_ref()
    }

    fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref()
    }

    fn tool_call_record_id(&self) -> Option<uuid::Uuid> {
        self.tool_call_record_id
    }

    fn turn_id(&self) -> Option<uuid::Uuid> {
        self.turn_id
    }

    fn result_images_carried(&self) -> Option<usize> {
        self.result_images_carried
    }
}

/// A concrete ToolContext for unit testing.
///
/// All fields are public so tests can construct it directly, without
/// depending on any real agent infrastructure.
#[derive(Debug, Clone)]
pub struct MockToolContext {
    pub agent_id: String,
    pub session_id: String,
    pub working_directory: PathBuf,
    pub allowed_paths: Vec<PathBuf>,
    pub user_info: Option<UserInfo>,
    pub call_id: Option<String>,
    pub turn_id: Option<uuid::Uuid>,
}

impl MockToolContext {
    /// Minimal constructor for tests that only care about identity fields.
    pub fn new(agent_id: impl Into<String>, session_id: impl Into<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            session_id: session_id.into(),
            working_directory: PathBuf::from("/tmp"),
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        }
    }
}

impl ToolContext for MockToolContext {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn agent_id(&self) -> &str {
        &self.agent_id
    }

    fn session_id(&self) -> &str {
        &self.session_id
    }

    fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    fn allowed_paths(&self) -> &[PathBuf] {
        &self.allowed_paths
    }

    fn user_info(&self) -> Option<&UserInfo> {
        self.user_info.as_ref()
    }

    fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref()
    }

    fn turn_id(&self) -> Option<uuid::Uuid> {
        self.turn_id
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::Value;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn reports_in_quick_succession_are_shown_as_the_latest_of_them() {
        let progress = CallProgress::default();
        let mut shown = Vec::new();
        {
            let reports = progress.each_report(|report| shown.push(report));
            // Made before the reports are first awaited, and still shown.
            progress.report("starting");
            let work = async {
                tokio::time::sleep(REPORT_INTERVAL / 4).await;
                for page in 1..=3 {
                    progress.report(format!("page {page}"));
                    tokio::time::sleep(REPORT_INTERVAL / 100).await;
                }
                tokio::time::sleep(REPORT_INTERVAL * 2).await;
            };
            tokio::select! {
                () = work => {}
                never = reports => match never {},
            }
        }
        assert_eq!(shown, ["starting", "page 3"]);
    }

    fn make_mock() -> MockToolContext {
        MockToolContext {
            agent_id: "agent-1".to_string(),
            session_id: "sess-abc".to_string(),
            working_directory: PathBuf::from("/home/user/topic"),
            allowed_paths: vec![
                PathBuf::from("/home/user/topic"),
                PathBuf::from("/tmp/scratch"),
            ],
            user_info: Some(UserInfo {
                id: "u-42".to_string(),
                name: "Alice".to_string(),
                metadata: HashMap::from([("role".to_string(), Value::String("admin".to_string()))]),
            }),
            call_id: Some("call-123".to_string()),
            turn_id: Some(uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap()),
        }
    }

    #[test]
    fn mock_context_trait_methods_return_correct_values() {
        let ctx = make_mock();

        assert_eq!(ctx.agent_id(), "agent-1");
        assert_eq!(ctx.session_id(), "sess-abc");
        assert_eq!(ctx.working_directory(), Path::new("/home/user/topic"));
        assert_eq!(ctx.allowed_paths().len(), 2);

        let user = ctx.user_info().expect("user_info should be Some");
        assert_eq!(user.id, "u-42");
        assert_eq!(user.name, "Alice");
        assert_eq!(user.metadata["role"], Value::String("admin".to_string()));
    }

    #[test]
    fn mock_context_is_object_safe() {
        // Object safety proof: MockToolContext is usable as &dyn ToolContext.
        let ctx = MockToolContext::new("agent-x", "sess-y");
        let dyn_ctx: &dyn ToolContext = &ctx;
        assert_eq!(dyn_ctx.agent_id(), "agent-x");
        assert_eq!(dyn_ctx.session_id(), "sess-y");
    }

    #[test]
    fn serializable_context_round_trips() {
        let mock = make_mock();
        let snap = serialise_tool_context(&mock);

        let json = serde_json::to_string(&snap).expect("serialise");
        let restored: SerializableToolContext = serde_json::from_str(&json).expect("deserialise");

        assert_eq!(restored.agent_id, "agent-1");
        assert_eq!(restored.session_id, "sess-abc");
        assert_eq!(
            restored.working_directory,
            PathBuf::from("/home/user/topic")
        );
        assert_eq!(restored.allowed_paths.len(), 2);
        assert_eq!(restored.call_id.as_deref(), Some("call-123"));
        assert_eq!(
            restored.turn_id,
            Some(uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap())
        );

        let user = restored.user_info.expect("user_info round-trips");
        assert_eq!(user.id, "u-42");
        assert_eq!(user.name, "Alice");
    }

    #[test]
    fn serializable_context_is_also_a_tool_context() {
        let mock = make_mock();
        let snap = serialise_tool_context(&mock);
        let dyn_ctx: &dyn ToolContext = &snap;

        assert_eq!(dyn_ctx.agent_id(), "agent-1");
        assert_eq!(dyn_ctx.session_id(), "sess-abc");
        assert_eq!(dyn_ctx.call_id(), Some("call-123"));
        assert_eq!(
            dyn_ctx.turn_id(),
            Some(uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000123").unwrap())
        );
    }

    #[test]
    fn mock_without_user_info_returns_none() {
        let ctx = MockToolContext::new("agent-z", "sess-0");
        assert!(ctx.user_info().is_none());
    }
}

#[cfg(test)]
mod output_location_tests {
    use super::*;
    #[test]
    fn runtime_output_obeys_device_workspace_roots() {
        let root = std::env::current_dir().unwrap().canonicalize().unwrap();
        let mut base = MockToolContext::new("agent", "session");
        base.working_directory = root.clone();
        let mut ctx = serialise_tool_context(&base);
        ctx.tool_output_directory = Some(ToolOutputLocation {
            directory: root.parent().unwrap().to_path_buf(),
        });
        assert!(
            !context_within_workspaces(&ctx, std::slice::from_ref(&root)),
            "runtime output widened the paired device's authority"
        );
        ctx.tool_output_directory = Some(ToolOutputLocation {
            directory: root.clone(),
        });
        assert!(context_within_workspaces(&ctx, &[root]));
    }
}
