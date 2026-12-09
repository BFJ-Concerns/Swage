//! Semantic browser tools backed by the gateway-owned browser host.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_core::secret_masking::{mask_json_strings, mask_record_text};
use swage_storage::NewAuditEvent;
use swage_tool::context::ToolContext;
use swage_tool::normalisation::without_ignored_arguments;
use swage_tool::question::QuestionError;
use swage_tool::session_policy::CallEffect;
use tokio::io::AsyncWriteExt;

use crate::browser::{
    BrowserActionAudit, BrowserActionKind, BrowserObservation, BrowserTurn, SiteDecisions,
    TypedText,
};
use crate::tool::Tool;
use crate::tool::workspace::{create_tool_output_artifact, tool_output_artifact_path};
use crate::tool_executor::GatewayToolContext;

mod act_definition;

const TEXT_SECRET_KEYS: &[&str] = &["text"];

pub fn browser_tools(browser: Option<Arc<BrowserTurn>>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(BrowserNavigateTool::new(browser.clone())),
        Arc::new(BrowserSnapshotTool::new(browser.clone())),
        Arc::new(BrowserActTool { browser }),
    ]
}

fn bound_browser(browser: &Option<Arc<BrowserTurn>>) -> Result<&BrowserTurn, ToolError> {
    browser.as_deref().ok_or_else(|| {
        ToolError::ExecutionFailed {
            name: "browser".into(),
            message: "the turn has no browser session".into(),
        }
        .before_execution()
    })
}

struct BrowserNavigateTool {
    browser: Option<Arc<BrowserTurn>>,
}

impl BrowserNavigateTool {
    fn new(browser: Option<Arc<BrowserTurn>>) -> Self {
        Self { browser }
    }
}

#[async_trait]
impl Tool for BrowserNavigateTool {
    /// Browsing is reading: the site itself is decided by its allowance.
    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        "browser_navigate"
    }

    fn description(&self) -> &str {
        "Open a web page in the platform's browser and return a snapshot of it. A snapshot \
         is a text outline of what the page shows: its elements with their roles, names and \
         states, each one that can be acted on carrying a ref, which `browser_act` takes to \
         act on it. The result also gives the page's `url` and `title`. An outline too long \
         to return whole is cut, and `full_snapshot` then names a file holding all of it, \
         which `file_read` opens. The browser keeps its logins from one session to the next, \
         so a site the operator has signed in to opens signed in. A snapshot says only what \
         an outline can: what an image shows, and anything drawn on a canvas, is not in it. \
         `browser_act` can also return a screenshot of the page under `images`, naming the \
         file it is saved in. For a page that needs no login, script or \
         interaction, `url_fetch` is lighter."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"url": {"type": "string", "description": "The address to open, complete with its `http://` or `https://` scheme."}},
            "required": ["url"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let url = string_param(&params, "url", self.name())?;
        let browser = bound_browser(&self.browser)?.for_call(ctx.session_id(), ctx.turn_id());
        let observation = with_site_decisions(&browser, self.name(), ctx, true, async |sites| {
            browser.navigate_with_sites(url, sites).await
        })
        .await?;
        finish_read_call(self.name(), ctx, observation, BrowserActionKind::Read).await
    }
}

/// Decide the site a navigation opens under the turn's call policy, as a
/// location is decided: a site the configuration or an answer the
/// session keeps allows opens; otherwise the preset decides — an
/// attended workspace session asks once, through the running call, and
/// keeps the answer at the scope the person gives it; an unrestricted
/// session, or one that skips questions, opens it and records that; a
/// read-only or unattended one refuses. Outside a turn there is no
/// policy, and only the address's own checks apply. A refusal is an error;
/// a question to ask is returned for the caller to put.
async fn reach_site(
    browser: &BrowserTurn,
    tool_name: &str,
    url: &str,
    reported_url: &str,
    ctx: &dyn ToolContext,
) -> Result<SiteReach, ToolError> {
    use swage_tool::session_policy::Reach;
    let parsed = crate::browser::parse_browser_url(url)?;
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase) else {
        return Ok(SiteReach::Decided);
    };
    let Some(gateway) = ctx
        .as_any()
        .downcast_ref::<crate::tool_executor::GatewayToolContext>()
    else {
        return Ok(SiteReach::Decided);
    };
    let Some(policy) = gateway.call_policy() else {
        return Ok(SiteReach::Decided);
    };
    let session_id = uuid::Uuid::parse_str(ctx.session_id()).ok();
    let subject = swage_protocol::client::question::QuestionSubject::Site { host: host.clone() };
    let answered = browser.host_configured(&host)
        || match (gateway.app_state(), session_id) {
            (Some(state), Some(session_id)) => {
                crate::question::SessionAnswers::load(state, Some(session_id), None)
                    .await
                    .cover(&subject)
            }
            _ => false,
        };
    match policy.session.site(&host, policy.attendance, |_| answered) {
        Reach::Granted(()) => Ok(SiteReach::Decided),
        Reach::AllowAndRecord((), subject) => {
            use crate::tool_executor::ToolInvocation;
            use swage_protocol::client::question::QuestionOwner;
            let owner = match gateway.invocation() {
                Some(ToolInvocation::Turn(turn_id)) => Some(QuestionOwner::Turn(*turn_id)),
                Some(ToolInvocation::ReplyAction(action)) => {
                    Some(QuestionOwner::ReplyAction(action.reference))
                }
                None => None,
            };
            let recorded = if let Some(owner) = owner {
                crate::question::record_unanswered_reach(
                    gateway.storage().as_ref(),
                    crate::question::UnansweredReach {
                        session_id,
                        owner,
                        tool: tool_name,
                        parent_call_id: None,
                        subject: &subject,
                        reached: format!("open {host}"),
                        policy: &policy.session,
                    },
                )
                .await
            } else {
                false
            };
            if recorded {
                Ok(SiteReach::Decided)
            } else {
                Err(ToolError::ExecutionFailed {
                    name: tool_name.into(),
                    message: format!("opening {host} could not be recorded, so it was not opened"),
                })
            }
        }
        Reach::Ask(subject) => Ok(SiteReach::Ask(Box::new(
            swage_tool::question::ToolQuestion {
                subject,
                tool_name: tool_name.into(),
                arguments: json!({ "url": reported_url }),
                prompt: format!("Allow the browser to open {host}?"),
                context: None,
                timeout_secs: None,
                timeout_policy: None,
            },
        ))),
        Reach::Refuse(reason) => Err(ToolError::ExecutionFailed {
            name: tool_name.into(),
            message: format!("{reason}: the browser may not open {host}"),
        }),
    }
}

/// Decide a site as a browser action's held request is decided, asking in
/// place where a question is called for.
#[cfg(test)]
pub(crate) async fn decide_site(
    browser: &BrowserTurn,
    tool_name: &str,
    url: &str,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    match reach_site(browser, tool_name, url, url, ctx).await? {
        SiteReach::Decided => Ok(()),
        SiteReach::Ask(question) => ctx.ask(*question).await.map(drop),
    }
}

/// A site that opens without asking, or the question to put to the person
/// before it opens.
enum SiteReach {
    Decided,
    Ask(Box<swage_tool::question::ToolQuestion>),
}

/// The words a refused site's page is failed with.
fn refusal_reason(error: ToolError) -> String {
    match error {
        ToolError::ExecutionFailed { message, .. } => message,
        error => error.to_string(),
    }
}

/// Decide the sites a browser action reaches while its page holds each
/// request unsent. The action installs the question channel once it owns
/// the page. The action and questions are polled together so process
/// shutdown can end the command even while a question is waiting.
async fn with_site_decisions<T>(
    browser: &BrowserTurn,
    tool_name: &str,
    ctx: &dyn ToolContext,
    fresh: bool,
    action: impl AsyncFnOnce(SiteDecisions) -> Result<T, ToolError>,
) -> Result<T, ToolError> {
    let policy = ctx
        .as_any()
        .downcast_ref::<GatewayToolContext>()
        .and_then(GatewayToolContext::call_policy);
    let Some(policy) = policy else {
        return action(SiteDecisions::Open).await;
    };
    let (asker, mut requests) =
        tokio::sync::mpsc::unbounded_channel::<crate::browser::SiteRequest>();
    let decisions =
        async {
            while let Some(request) = requests.recv().await {
                let question =
                    match reach_site(browser, tool_name, &request.url, &request.reported_url, ctx)
                        .await
                    {
                        Ok(SiteReach::Decided) => {
                            request.answer(Ok(()));
                            continue;
                        }
                        Err(error) => {
                            request.answer(Err(refusal_reason(error)));
                            continue;
                        }
                        Ok(SiteReach::Ask(question)) => question,
                    };
                let Some(person) = ctx.questions() else {
                    request.answer(Err(QuestionError::Unavailable.to_string()));
                    continue;
                };
                // The answer is awaited apart from this call: a question whose
                // timer ends the turn, and with it this call, still tells the
                // page that nobody answered, where a dropped request would read
                // as cancelled.
                let answering = tokio::spawn(async move {
                    match person.ask(*question).await {
                        Ok(_) => request.answer(Ok(())),
                        Err(QuestionError::Expired) => request.unanswered(),
                        // Nothing is left to answer: the turn was stopped.
                        Err(QuestionError::Unavailable) => drop(request),
                        Err(error) => request.answer(Err(error.to_string())),
                    }
                });
                let _ = answering.await;
            }
            std::future::pending::<std::convert::Infallible>().await
        };
    tokio::select! {
        biased;
        result = action(SiteDecisions::Ask { asker, fresh, policy }) => result,
        finished = decisions => match finished {},
    }
}

struct BrowserSnapshotTool {
    browser: Option<Arc<BrowserTurn>>,
}

impl BrowserSnapshotTool {
    fn new(browser: Option<Arc<BrowserTurn>>) -> Self {
        Self { browser }
    }
}

#[async_trait]
impl Tool for BrowserSnapshotTool {
    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        "browser_snapshot"
    }

    fn description(&self) -> &str {
        "Return a new snapshot of the page this session's browser is on, without acting on \
         it: the text outline `browser_navigate` describes, with new refs. It shows what a \
         page has become when it changed by itself, as when content arrives late. It fails \
         until `browser_navigate` has opened a page in this session."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, _params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let browser = bound_browser(&self.browser)?.for_call(ctx.session_id(), ctx.turn_id());
        let observation = with_site_decisions(&browser, self.name(), ctx, false, async |sites| {
            browser.snapshot_with_sites(sites).await
        })
        .await?;
        finish_read_call(self.name(), ctx, observation, BrowserActionKind::Read).await
    }
}

struct BrowserActTool {
    browser: Option<Arc<BrowserTurn>>,
}

#[async_trait]
impl Tool for BrowserActTool {
    fn name(&self) -> &str {
        act_definition::NAME
    }

    fn description(&self) -> &str {
        act_definition::DESCRIPTION
    }

    fn parameters(&self) -> Value {
        act_definition::parameters()
    }

    fn normalise_call(&self, params: Value) -> Value {
        without_ignored_arguments(params, "action", act_definition::IGNORED)
    }

    fn approval_action_argument(&self) -> Option<&'static str> {
        Some("action")
    }

    fn effect(&self, params: &Value) -> CallEffect {
        if params.get("action").and_then(Value::as_str) == Some("scroll") {
            CallEffect::Observe
        } else {
            CallEffect::Act
        }
    }

    fn device_secret_keys(&self) -> &[&str] {
        TEXT_SECRET_KEYS
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let action = string_param(&params, "action", self.name())?;
        let reference = params.get("ref").and_then(Value::as_str);
        if action == "scroll" && reference.is_some_and(|text| text.trim().is_empty()) {
            return Err(ToolError::InvalidParameters {
                name: self.name().into(),
                message: "ref must be a non-empty string".into(),
            });
        }
        let browser = bound_browser(&self.browser)?.for_call(ctx.session_id(), ctx.turn_id());
        let (observation, audit) = with_site_decisions(
            &browser,
            self.name(),
            ctx,
            false,
            async |sites| match action {
                "click" => {
                    let reference = string_param(&params, "ref", self.name())?;
                    browser.click_with_sites(reference, sites).await
                }
                "type" => {
                    let reference = string_param(&params, "ref", self.name())?;
                    let text = string_param(&params, "text", self.name())?;
                    let replace = params
                        .get("replace")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let submit = params
                        .get("submit")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let typed = if ctx
                        .as_any()
                        .downcast_ref::<GatewayToolContext>()
                        .is_some_and(|gateway| gateway.is_resolved_secret(text))
                    {
                        TypedText::Secret(text)
                    } else {
                        TypedText::Plain(text)
                    };
                    browser
                        .type_text_with_sites(reference, typed, replace, submit, sites)
                        .await
                }
                "select" => {
                    let reference = string_param(&params, "ref", self.name())?;
                    let option = string_param(&params, "option", self.name())?;
                    browser.select_with_sites(reference, option, sites).await
                }
                "scroll" => {
                    let direction = params.get("direction").and_then(Value::as_str);
                    browser.scroll_with_sites(direction, reference, sites).await
                }
                _ => Err(ToolError::InvalidParameters {
                    name: self.name().into(),
                    message: "action must be click, type, select or scroll".into(),
                }),
            },
        )
        .await?;
        let full_snapshot = write_full_snapshot(ctx, observation.full_snapshot.as_deref()).await?;
        // The typed value can appear in pixels that text masking cannot redact.
        let screenshot = if action == "type" {
            None
        } else {
            write_screenshot(ctx, &browser).await?
        };
        write_audit_event(
            self.name(),
            Some(action),
            ctx,
            audit,
            full_snapshot.clone(),
            screenshot.clone(),
        )
        .await?;
        Ok(observation_json(
            observation,
            full_snapshot,
            screenshot,
            BrowserActionKind::Action,
        ))
    }
}

async fn finish_read_call(
    tool_name: &str,
    ctx: &dyn ToolContext,
    observation: BrowserObservation,
    kind: BrowserActionKind,
) -> Result<Value, ToolError> {
    let full_snapshot = write_full_snapshot(ctx, observation.full_snapshot.as_deref()).await?;
    write_audit_event(
        tool_name,
        None,
        ctx,
        BrowserActionAudit {
            url_before: None,
            url_after: observation.url.clone(),
            title_after: observation.title.clone(),
            target: None,
            navigated: false,
        },
        full_snapshot.clone(),
        None,
    )
    .await?;
    Ok(observation_json(observation, full_snapshot, None, kind))
}

async fn write_full_snapshot(
    ctx: &dyn ToolContext,
    full: Option<&str>,
) -> Result<Option<String>, ToolError> {
    let Some(full) = full else {
        return Ok(None);
    };
    let path = tool_output_artifact_path(ctx, "snapshot.txt");
    let mut file = create_tool_output_artifact(ctx, &path.absolute)
        .await
        .map_err(|error| artifact_error("snapshot", error))?;
    file.write_all(full.as_bytes())
        .await
        .map_err(|error| artifact_error("snapshot", error))?;
    file.flush()
        .await
        .map_err(|error| artifact_error("snapshot", error))?;
    Ok(Some(path.reported))
}

async fn write_screenshot(
    ctx: &dyn ToolContext,
    browser: &BrowserTurn,
) -> Result<Option<String>, ToolError> {
    let Some(bytes) = browser.screenshot_after_action().await? else {
        return Ok(None);
    };
    let path = tool_output_artifact_path(ctx, "screenshot.jpg");
    let mut file = create_tool_output_artifact(ctx, &path.absolute)
        .await
        .map_err(|error| artifact_error("screenshot", error))?;
    file.write_all(&bytes)
        .await
        .map_err(|error| artifact_error("screenshot", error))?;
    file.flush()
        .await
        .map_err(|error| artifact_error("screenshot", error))?;
    Ok(Some(path.reported))
}

async fn write_audit_event(
    tool_name: &str,
    action: Option<&str>,
    ctx: &dyn ToolContext,
    audit: BrowserActionAudit,
    full_snapshot: Option<String>,
    screenshot: Option<String>,
) -> Result<(), ToolError> {
    let Some(gateway_ctx) = ctx.as_any().downcast_ref::<GatewayToolContext>() else {
        return Ok(());
    };
    let event_kind = match action {
        Some(action) => format!("browser_{action}"),
        None => tool_name.to_owned(),
    };
    let mut summary = match &audit.target {
        Some(target) => format!(
            "{} \"{}\" — {}",
            event_kind.trim_start_matches("browser_"),
            target.name,
            host_for_summary(&audit.url_after)
        ),
        None => format!("opened {}", audit.url_after),
    };
    let session_id = uuid::Uuid::parse_str(ctx.session_id()).ok();
    let mut metadata = json!({
        "call_id": ctx.call_id(),
        "turn_id": ctx.turn_id(),
        "url_before": audit.url_before,
        "url_after": audit.url_after,
        "title_after": audit.title_after,
        "ref": audit.target.as_ref().map(|target| target.reference.clone()),
        "target_role": audit.target.as_ref().map(|target| target.role.clone()),
        "target_name": audit.target.as_ref().map(|target| target.name.clone()),
        "navigated": audit.navigated,
        "artifacts": {
            "screenshot": screenshot,
            "full_snapshot": full_snapshot,
        }
    });
    let secrets = gateway_ctx.storage().registered_secret_values().current();
    mask_record_text(&mut summary, &secrets);
    mask_json_strings(&mut metadata, &secrets);
    gateway_ctx
        .storage()
        .create_audit_event(NewAuditEvent {
            id: uuid::Uuid::new_v4().to_string(),
            session_id,
            entity_kind: "browser".to_string(),
            entity_id: "default".to_string(),
            event_kind,
            summary,
            metadata,
        })
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: tool_name.to_string(),
            message: format!("failed to record browser audit event: {error}"),
        })?;
    Ok(())
}

fn observation_json(
    observation: BrowserObservation,
    full_snapshot: Option<String>,
    screenshot: Option<String>,
    _kind: BrowserActionKind,
) -> Value {
    let mut result = json!({
        "output": observation.output,
        "url": observation.url,
        "title": observation.title,
        "snapshot": observation.snapshot_seq,
        "full_snapshot": full_snapshot,
    });
    // The screenshot travels as the result's image, which a model that
    // reads images is shown (`swage_tool::result_images`).
    if let Some(path) = screenshot {
        result[swage_tool::result_images::RESULT_IMAGES_FIELD] = json!([{ "path": path }]);
    }
    result
}

fn string_param<'a>(params: &'a Value, key: &str, tool_name: &str) -> Result<&'a str, ToolError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidParameters {
            name: tool_name.to_string(),
            message: format!("missing required argument: {key}"),
        })
}

fn artifact_error(kind: &str, error: std::io::Error) -> ToolError {
    ToolError::ExecutionFailed {
        name: "browser".to_string(),
        message: format!("failed to write browser {kind} artifact: {error}"),
    }
}

fn host_for_summary(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_else(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use swage_protocol::client::permission::PermissionPreset;
    use swage_protocol::client::question::{
        AnswerScope, QuestionPlace, QuestionSubject, RememberedAnswer,
    };
    use swage_storage::store::ApprovalStore;
    use swage_storage::{AuditStore, SessionStore, SqliteStorage, Storage, TopicStore};
    use swage_tool::context::MockToolContext;
    use swage_tool::question::{AskQuestion, QuestionError, ToolQuestion};
    use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};

    use super::*;
    use crate::tool_executor::GatewayToolContext;

    /// A screenshot taken after an action travels as the result's image,
    /// named by the file it is saved in, so a model that reads images is
    /// shown it; a result with none lists no images.
    #[test]
    fn a_screenshot_is_returned_as_the_results_image() {
        let observation = || BrowserObservation {
            output: "page".into(),
            url: "https://example.test/".into(),
            title: "Example".into(),
            snapshot_seq: 1,
            full_snapshot: None,
            refs: Default::default(),
        };
        let shot = observation_json(
            observation(),
            None,
            Some("/out/shot.png".into()),
            BrowserActionKind::Action,
        );
        assert_eq!(
            shot[swage_tool::result_images::RESULT_IMAGES_FIELD],
            json!([{"path": "/out/shot.png"}])
        );
        assert!(shot.get("screenshot").is_none(), "{shot}");
        let none = observation_json(observation(), None, None, BrowserActionKind::Action);
        assert!(
            none.get(swage_tool::result_images::RESULT_IMAGES_FIELD)
                .is_none()
        );
    }

    #[test]
    fn browser_advertises_one_action_tool_with_action_specific_arguments_and_effects() {
        let dispatcher = swage_tool::dispatch::ToolDispatcher::allow_all(browser_tools(None));
        let definitions = dispatcher.tool_definitions();
        let mut names = definitions
            .iter()
            .map(|definition| definition["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        names.sort_unstable();
        assert_eq!(
            names,
            ["browser_act", "browser_navigate", "browser_snapshot"]
        );

        let tool = super::BrowserActTool { browser: None };
        let schema = tool.parameters();
        let validate = |args: &Value| {
            swage_tool::validation::validate_tool_schema(
                tool.name(),
                &schema,
                &tool.normalise_call(args.clone()),
            )
        };
        for args in [
            json!({"action": "click", "ref": "button", "text": 42}),
            json!({"action": "type", "ref": "field", "text": "content"}),
            json!({"action": "select", "ref": "menu", "option": "First"}),
        ] {
            assert!(validate(&args).is_ok(), "{args}");
            assert_eq!(tool.effect(&args), super::CallEffect::Act);
        }
        for args in [
            json!({"action": "scroll", "direction": "up"}),
            json!({"action": "scroll", "ref": "field", "direction": "down"}),
        ] {
            assert!(validate(&args).is_ok(), "{args}");
            assert_eq!(tool.effect(&args), super::CallEffect::Observe);
        }
        for args in [
            json!({"action": "click"}),
            json!({"action": "type", "ref": "field", "text": 42}),
            json!({"action": "select", "ref": "menu", "value": "First"}),
            json!({"action": "scroll"}),
        ] {
            assert!(validate(&args).is_err(), "{args}");
        }
    }

    #[test]
    fn remembered_browser_approvals_cover_only_the_same_action() {
        use swage_tool::permission::{
            PermissionCheckResult, PermissionConfig, RequireApprovalEntry,
        };

        let tool = BrowserActTool { browser: None };
        let place = QuestionPlace {
            session_id: uuid::Uuid::new_v4(),
            topic_id: Some(uuid::Uuid::new_v4()),
        };
        let next_session = QuestionPlace {
            session_id: uuid::Uuid::new_v4(),
            topic_id: place.topic_id,
        };
        let next_topic = QuestionPlace {
            session_id: uuid::Uuid::new_v4(),
            topic_id: Some(uuid::Uuid::new_v4()),
        };
        let policy = SessionPolicy {
            preset: PermissionPreset::Workspace,
            sandbox_enabled: true,
            skip_questions: false,
            allow_unanswered_unattended: false,
        };
        let dispatcher = swage_tool::dispatch::ToolDispatcher::allow_all(browser_tools(None));
        let actions = [
            json!({"action": "click", "ref": "button"}),
            json!({"action": "type", "ref": "field", "text": "secret://fixture", "submit": true}),
            json!({"action": "select", "ref": "menu", "option": "First"}),
            json!({"action": "scroll", "direction": "down"}),
        ];

        for explicitly_reviewed in [true, false] {
            let grants = PermissionConfig {
                allow: vec![tool.name().into()],
                require_approval: if explicitly_reviewed {
                    vec![RequireApprovalEntry {
                        tool_name: tool.name().into(),
                        ..Default::default()
                    }]
                } else {
                    vec![]
                },
                ..Default::default()
            };
            for (scope, included_place, outside_place) in [
                (AnswerScope::Session, &place, Some(&next_session)),
                (AnswerScope::Topic, &next_session, Some(&next_topic)),
                (AnswerScope::Everywhere, &next_topic, None),
            ] {
                for approved in &actions {
                    let subject = dispatcher.approval_subject(tool.name(), approved);
                    let answer = RememberedAnswer::given(subject, scope, &place).unwrap();
                    for args in &actions {
                        let mut args = args.clone();
                        if args.get("ref").is_some() {
                            args["ref"] = json!("new-ref");
                        }
                        let permits = |at| {
                            policy
                                .check_call(
                                    &grants,
                                    &tool,
                                    &args,
                                    TurnAttendance::Attended,
                                    explicitly_reviewed,
                                    |asked| answer.covers(asked, at),
                                )
                                .unwrap()
                                == PermissionCheckResult::Allowed
                        };
                        let scroll_without_review =
                            !explicitly_reviewed && args["action"] == "scroll";
                        assert_eq!(
                            permits(included_place),
                            args["action"] == approved["action"] || scroll_without_review,
                            "approved {approved}, checking {args} at {scope:?}, explicit={explicitly_reviewed}"
                        );
                        if let Some(outside_place) = outside_place {
                            assert_eq!(permits(outside_place), scroll_without_review);
                        }
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn scroll_with_an_empty_ref_is_refused_before_browser_work() {
        let context = MockToolContext::new("agent", "session");
        let error = super::BrowserActTool { browser: None }
            .execute(
                serde_json::json!({"action": "scroll", "direction": "down", "ref": ""}),
                &context,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("ref must be a non-empty string"));
        assert_eq!(
            error.execution_uncertain().execution(),
            swage_protocol::client::conversation::ToolExecution::refused()
        );
    }

    #[tokio::test]
    async fn a_turn_without_a_browser_refuses_the_call_before_work() {
        let dispatcher = swage_tool::dispatch::ToolDispatcher::allow_all(browser_tools(None));
        let context = MockToolContext::new("agent", "session");
        let error = dispatcher
            .dispatch(
                "browser_act",
                json!({"action": "scroll", "direction": "down"}),
                &context,
                "agent",
            )
            .await
            .unwrap_err();
        assert_eq!(
            error.execution(),
            swage_protocol::client::conversation::ToolExecution::refused()
        );
        let rendered = swage_agent::agent::format_tool_error_for_model(&error);
        assert!(
            rendered.starts_with("Tool error: `browser` failed: the turn has no browser session")
        );
    }

    /// Answers every question with `answer`, keeping what it was asked.
    struct Person {
        answer: Result<AnswerScope, ()>,
        asked: Mutex<Vec<QuestionSubject>>,
    }

    #[async_trait]
    impl AskQuestion for Person {
        async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
            self.asked.lock().unwrap().push(question.subject);
            self.answer.map_err(|()| QuestionError::Rejected)
        }
    }

    struct Fixture {
        state: crate::state::AppState,
        storage: Arc<SqliteStorage>,
        session_id: uuid::Uuid,
        tool: BrowserNavigateTool,
        _root: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        let state = crate::state::AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let host = state.browser_runtime.host().await.unwrap();
        let browser = BrowserTurn::new(
            host,
            session.id.to_string(),
            &swage_config::BrowserToolConfig {
                allow_hosts: vec!["configured.example".into()],
                ..Default::default()
            },
        );
        Fixture {
            state,
            storage,
            session_id: session.id,
            tool: BrowserNavigateTool::new(Some(Arc::new(browser))),
            _root: root,
        }
    }

    impl Fixture {
        /// The context of a turn's call under `preset`, whose questions
        /// `person` answers.
        fn call_context(
            &self,
            person: Arc<dyn AskQuestion>,
            preset: PermissionPreset,
            attendance: TurnAttendance,
        ) -> GatewayToolContext {
            let mut base = MockToolContext::new("agent", self.session_id.to_string());
            base.turn_id = Some(uuid::Uuid::new_v4());
            let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
            GatewayToolContext::new(&base, ws_tx, Arc::clone(&self.storage) as Arc<dyn Storage>)
                .with_app_state(Some(self.state.clone()))
                .with_questions(Some(person))
                .with_call_policy(Some(TurnCallPolicy {
                    session: SessionPolicy {
                        preset,
                        sandbox_enabled: true,
                        skip_questions: false,
                        allow_unanswered_unattended: false,
                    },
                    attendance,
                    sandboxed: true,
                }))
        }

        /// Decide `url` for a call of a turn under `preset`, answering any
        /// question with `answer`; what the person was asked comes back too.
        async fn decide(
            &self,
            url: &str,
            preset: PermissionPreset,
            attendance: TurnAttendance,
            answer: Result<AnswerScope, ()>,
        ) -> (Result<(), ToolError>, Vec<QuestionSubject>) {
            let person = Arc::new(Person {
                answer,
                asked: Mutex::new(Vec::new()),
            });
            let ctx = self.call_context(
                Arc::clone(&person) as Arc<dyn AskQuestion>,
                preset,
                attendance,
            );
            let result = decide_site(
                self.tool.browser.as_deref().unwrap(),
                "browser_navigate",
                url,
                &ctx,
            )
            .await;
            let asked = person.asked.lock().unwrap().clone();
            (result, asked)
        }
    }

    fn site(host: &str) -> QuestionSubject {
        QuestionSubject::Site { host: host.into() }
    }

    /// Lets a question's timer run out after `after`, as a turn's does.
    struct NobodyAnswers {
        after: std::time::Duration,
    }

    #[async_trait]
    impl AskQuestion for NobodyAnswers {
        async fn ask(&self, _: ToolQuestion) -> Result<AnswerScope, QuestionError> {
            tokio::time::sleep(self.after).await;
            Err(QuestionError::Expired)
        }
    }

    /// A site question whose timer ends the turn, and with it the call that
    /// asked, still tells the page that nobody answered: its held request
    /// is not left to read as cancelled.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_site_question_that_outlives_its_call_is_told_as_unanswered() {
        let fixture = fixture().await;
        let ctx = fixture.call_context(
            Arc::new(NobodyAnswers {
                after: std::time::Duration::from_millis(200),
            }),
            PermissionPreset::Workspace,
            TurnAttendance::Attended,
        );
        let browser = fixture.tool.browser.as_deref().unwrap();
        let (request, answered) =
            crate::browser::SiteRequest::for_tests("https://news.example/today", "news.example");
        with_site_decisions(browser, "browser_navigate", &ctx, false, async |sites| {
            let SiteDecisions::Ask { asker, .. } = sites else {
                panic!("a turn's call asks about sites");
            };
            asker.send(request).unwrap();
            // The call ends while its question is still open.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            answered.await.expect("the held request is answered"),
            crate::browser::SiteAnswer::Unanswered
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_site_is_asked_about_once_and_an_allowed_one_opens() {
        let fixture = fixture().await;
        let attended = TurnAttendance::Attended;
        let workspace = PermissionPreset::Workspace;

        let (result, asked) = fixture
            .decide(
                "https://News.example/today",
                workspace,
                attended,
                Ok(AnswerScope::Session),
            )
            .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(asked, vec![site("news.example")]);

        let (result, asked) = fixture
            .decide("https://news.example/", workspace, attended, Err(()))
            .await;
        assert!(result.is_err(), "a refused site does not open");
        assert_eq!(asked, vec![site("news.example")]);

        let (result, asked) = fixture
            .decide("https://configured.example/", workspace, attended, Err(()))
            .await;
        assert!(
            result.is_ok() && asked.is_empty(),
            "a configured site never asks"
        );

        let place = QuestionPlace {
            session_id: fixture.session_id,
            topic_id: None,
        };
        fixture
            .storage
            .remember_answer(
                RememberedAnswer::given(site("kept.example"), AnswerScope::Everywhere, &place)
                    .unwrap(),
                None,
            )
            .await
            .unwrap();
        let (result, asked) = fixture
            .decide("https://kept.example/a/b", workspace, attended, Err(()))
            .await;
        assert!(
            result.is_ok() && asked.is_empty(),
            "a kept answer opens the site"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_site_follows_the_preset_where_nobody_is_asked() {
        let fixture = fixture().await;
        let (result, asked) = fixture
            .decide(
                "https://news.example/",
                PermissionPreset::Workspace,
                TurnAttendance::Unattended,
                Ok(AnswerScope::Once),
            )
            .await;
        assert!(result.is_err() && asked.is_empty(), "unattended refuses");

        let (result, asked) = fixture
            .decide(
                "https://news.example/",
                PermissionPreset::ReadOnly,
                TurnAttendance::Attended,
                Ok(AnswerScope::Once),
            )
            .await;
        assert!(result.is_err() && asked.is_empty(), "read-only refuses");

        let (result, asked) = fixture
            .decide(
                "https://news.example/",
                PermissionPreset::Unrestricted,
                TurnAttendance::Attended,
                Err(()),
            )
            .await;
        assert!(
            result.is_ok() && asked.is_empty(),
            "unrestricted opens unasked"
        );
        let recorded = fixture
            .storage
            .list_audit_events_by_session(fixture.session_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "reach_allowed_unanswered")
            .collect::<Vec<_>>();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].metadata["subject"]["host"], "news.example");
    }
}
