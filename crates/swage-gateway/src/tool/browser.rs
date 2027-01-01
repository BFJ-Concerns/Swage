//! Semantic browser tools backed by the gateway-owned browser host.

use std::io::Write;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_core::secret_masking::{REDACTED_SECRET, mask_record_text};
use swage_protocol::client::question::QuestionSubject;
use swage_protocol::client::resource::{
    RefusedBecause, Resource, ResourceItem, Standing, site_host,
};
use swage_storage::Decision;
use swage_tool::context::ToolContext;
use swage_tool::question::{AskQuestion, QuestionError, ToolQuestion};
use swage_tool::session_policy::{CallEffect, TurnAttendance, TurnCallPolicy};
use swage_tool::tool::{AboutOtherTools, SecretDestination};

use crate::browser::{
    BrowserActionKind, BrowserObservation, BrowserTurn, CapturedScreenshot, SiteDecisions,
    TypedText, new_secret_values,
};
use crate::tool::Tool;
use crate::tool::workspace::{
    PendingToolOutput, create_pending_tool_output_artifact, tool_output_artifact_path,
};
use crate::tool_executor::GatewayToolContext;
use crate::turn::{RecordedCall, TurnAccess, answered};

mod act_definition;
mod audit;
pub(crate) mod hand_over_definition;
pub(crate) mod message_box_definition;
pub(crate) mod result_definition;

pub(crate) use audit::store_browser_audit;
use audit::{BrowserAudit, finish_audit};

const TEXT_SECRET_KEYS: &[&str] = &["text"];

/// All four tools share one current page. Even a snapshot replaces the
/// references that the next action uses. Keep them in order from the
/// point of dispatch, before a question can delay access to the page.
pub fn browser_tools(browser: Option<Arc<BrowserTurn>>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(BrowserNavigateTool::new(browser.clone())),
        Arc::new(BrowserSnapshotTool::new(browser.clone())),
        Arc::new(BrowserActTool {
            browser: browser.clone(),
        }),
        Arc::new(BrowserHandOverTool { browser }),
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

/// Whether there is a browser to open. A tool not yet given its turn's browser
/// goes by the machine's own.
fn has_a_browser(browser: &Option<Arc<BrowserTurn>>) -> bool {
    browser.as_deref().map_or_else(
        || crate::browser::is_installed(None),
        BrowserTurn::is_installed,
    )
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
    fn fixed_concurrency(&self) -> swage_tool::session_policy::CallConcurrency {
        swage_tool::session_policy::CallConcurrency::Serial
    }

    /// Browsing is reading: the site itself is decided by its allowance.
    fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        "browser_navigate"
    }

    fn cannot_work_here(&self) -> Option<String> {
        (!has_a_browser(&self.browser)).then(|| crate::browser::NONE_FOUND.to_owned())
    }

    fn description(&self) -> &str {
        "Open a web page in the platform's browser and return a snapshot of it. A snapshot \
         is a text outline of what the page shows: its elements with their roles, names and \
         states, each one that can be acted on carrying a ref, which `browser_act` takes to \
         act on it. The result also gives the page's `url` and `title`. An outline too long \
         to return whole is cut, and `full_snapshot` then names a file holding all of it, \
         which `file_read` opens. The browser keeps its logins from one session to the next, \
         so a site the operator has signed in to opens signed in. Opening an address asks for its \
         site: a page on this machine or the person's network, such as a development server, is \
         opened like any other, and where a site waits for the person's yes, the call asks them \
         and waits. Swage's own address is never opened. A snapshot says only what \
         an outline can: what an image shows, and anything drawn on a canvas, is not in it. \
         `browser_act` can also return a screenshot of the page under `images`, naming the \
         file it is saved in. For a page that needs no login, script or \
         interaction, `url_fetch` is lighter.\n\n\
         If a website opens a message box, the call returns a snapshot of the box in place \
         of the page, with an empty `title`, and the page waits until you answer it with \
         `browser_act`. When the current page asks whether to leave, the new address opens \
         only if you choose to leave; staying keeps the page and what was entered in it."
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        &[crate::tool::FILE_READ_OPENS_IT]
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
        let mut record = BrowserAudit::new(self.name(), None, ctx);
        let observation = with_site_decisions(&browser, self.name(), ctx, true, async |sites| {
            browser
                .navigate_with_sites(url, sites, &mut record.receipt)
                .await
        })
        .await
        .map_err(|error| record.fail(error))?;
        finish_read_call(record, ctx, &browser, observation).await
    }
}

/// Decide whether the run opens the site `url` is on. Opening an address is
/// naming its site, so a run that can take the site has it now, and one that
/// has to ask puts the question through the running call. Outside a turn
/// nothing says what may be opened, and only the address's own checks apply.
/// A refusal is an error; a question to ask is returned for the caller to
/// put, and nothing says yet that it was.
async fn reach_site(
    tool_name: &str,
    parsed: &reqwest::Url,
    reported_url: &str,
    reported_host: Option<&str>,
    browser: &BrowserTurn,
    ctx: &dyn ToolContext,
) -> Result<SiteReach, ToolError> {
    let Some(host) = parsed.host_str().map(site_host) else {
        return Ok(SiteReach::Decided);
    };
    let Some((access, policy)) = turn_access(ctx) else {
        return Ok(SiteReach::Decided);
    };
    let secrets = browser.registered_values();
    let mut reported_host = reported_host.unwrap_or(&host).to_owned();
    let mut reported_url = reported_url.to_owned();
    mask_record_text(&mut reported_host, &secrets);
    mask_record_text(&mut reported_url, &secrets);
    let call = RecordedCall::new(tool_name, ctx);
    // Commands can be given every name beneath one. A browser carries what the
    // person signed in to, so it opens only a site named in full.
    let account = access.now().await.without_site_patterns();
    let standing = account.standing(&Resource::site(&host));
    let reported = Resource::here(ResourceItem::Site {
        host: reported_host.clone(),
    });
    let refuse = async |because, reason: &str| {
        access
            .record(&reported, standing, &Decision::Refused(because), &call)
            .await?;
        Err(ToolError::ExecutionFailed {
            name: tool_name.into(),
            message: format!("the browser may not open {reported_host}: {reason}"),
        })
    };
    match standing {
        Standing::Has => {
            access.note_had(&account, &reported, &call).await?;
            Ok(SiteReach::Decided)
        }
        Standing::MustAsk if !policy.session.skip_questions => {
            if reported_host != host {
                return Err(ToolError::ExecutionFailed {
                    name: tool_name.into(),
                    message: "The site address contains a secret and cannot be shown for approval"
                        .into(),
                });
            }
            Ok(SiteReach::Ask(Box::new(ToolQuestion {
                subject: QuestionSubject::Site { host: host.clone() },
                tool_name: tool_name.into(),
                arguments: json!({ "url": reported_url }),
                prompt: format!("Allow the browser to open {host}?"),
                context: swage_storage::model::with_tool_call_id(None, ctx.call_id()),
                timeout_secs: None,
                timeout_policy: None,
                hook_name: None,
                under_way: None,
                gone: None,
            })))
        }
        Standing::CanTake | Standing::MustAsk => {
            access
                .record(&reported, standing, &Decision::Taken, &call)
                .await?;
            access.keep(Resource::site(&host), &Decision::Taken).await;
            Ok(SiteReach::Decided)
        }
        Standing::CannotHave => {
            refuse(
                None,
                "the person's settings keep this site from you, and no call opens it",
            )
            .await
        }
    }
}

/// What the turn that makes a call may use, and the policy its calls are
/// decided under.
fn turn_access(ctx: &dyn ToolContext) -> Option<(Arc<TurnAccess>, TurnCallPolicy)> {
    let gateway = ctx.as_any().downcast_ref::<GatewayToolContext>()?;
    Some((gateway.access.clone()?, gateway.call_policy()?))
}

/// Put `question` about a site to the person, and keep that it was asked and
/// what they said: the record of it, and the site for the rest of the turn
/// where they allowed it.
async fn ask_for_site(
    question: ToolQuestion,
    person: Arc<dyn AskQuestion>,
    access: Arc<TurnAccess>,
    call: RecordedCall,
) -> Result<(), QuestionError> {
    let site = question.subject.resource();
    if let Some(site) = &site
        && let Err(error) = access
            .record(site, Standing::MustAsk, &Decision::Asked, &call)
            .await
    {
        tracing::warn!(%error, "a question about a site could not be recorded, so it was not asked");
        return Err(QuestionError::Unavailable);
    }
    let answer = person.ask(question).await;
    // The turn ended with the question open, which is what the record says.
    if matches!(answer, Err(QuestionError::Unavailable)) {
        return answer.map(drop);
    }
    let decision = answered(&answer);
    if let Some(site) = site {
        let recorded = access
            .record(&site, Standing::MustAsk, &decision, &call)
            .await;
        if let Err(error) = recorded {
            tracing::warn!(%error, "an answer about a site could not be recorded, so it opens nothing");
            return Err(QuestionError::Unavailable);
        }
        if answer.is_ok() {
            access.keep(site, &decision).await;
        }
    }
    answer.map(drop)
}

/// Record that the site `subject` would have asked about was refused with
/// nobody asked.
async fn refuse_site_unasked(
    subject: &QuestionSubject,
    standing: Standing,
    because: Option<RefusedBecause>,
    access: &TurnAccess,
    call: &RecordedCall,
) {
    let Some(site) = subject.resource() else {
        return;
    };
    let refused = Decision::Refused(because);
    // The site stays shut either way.
    if let Err(error) = access.record(&site, standing, &refused, call).await {
        tracing::warn!(%error, "a site refused with nobody asked is missing from the record");
    }
}

/// Have `host`, whose page the person just handed back, for the rest of the
/// turn. Their own work in the conversation has it already, by having been
/// handed the page; work another agent sent there has it because the page was
/// handed to that work.
async fn have_site_handed_back(
    browser: &BrowserTurn,
    host: &str,
    tool_name: &str,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    let Some((access, _)) = turn_access(ctx) else {
        return Ok(());
    };
    let standing = access.now().await.standing(&Resource::site(host));
    if matches!(standing, Standing::Has | Standing::CannotHave) {
        return Ok(());
    }
    let mut reported = host.to_owned();
    mask_record_text(&mut reported, &browser.registered_values());
    let reported = Resource::here(ResourceItem::Site { host: reported });
    let decision = Decision::Allowed(swage_protocol::client::question::AnswerScope::Once);
    access
        .record(
            &reported,
            standing,
            &decision,
            &RecordedCall::new(tool_name, ctx),
        )
        .await?;
    access.keep(Resource::site(host), &decision).await;
    Ok(())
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
    let parsed = crate::browser::parse_browser_url(url)?;
    match reach_site(tool_name, &parsed, url, None, browser, ctx).await? {
        SiteReach::Decided => Ok(()),
        SiteReach::Ask(question) => {
            let (access, _) = turn_access(ctx).expect("a question is a turn's");
            let person = ctx.questions().expect("somebody to ask");
            ask_for_site(*question, person, access, RecordedCall::new(tool_name, ctx))
                .await
                .map_err(|error| ToolError::ExecutionFailed {
                    name: tool_name.into(),
                    message: error.to_string(),
                })
        }
    }
}

/// A site that opens without asking, or the question to put to the person
/// before it opens.
enum SiteReach {
    Decided,
    Ask(Box<ToolQuestion>),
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
    let Some((access, policy)) = turn_access(ctx) else {
        return action(SiteDecisions::Open).await;
    };
    let waiting = access.now().await.waiting_sites();
    let (asker, mut requests) =
        tokio::sync::mpsc::unbounded_channel::<crate::browser::SiteRequest>();
    let decisions = async {
        while let Some(request) = requests.recv().await {
            let target = match crate::browser::parse_browser_url(&request.url) {
                Ok(url) => url,
                Err(error) => {
                    request.answer(Err(refusal_reason(error)));
                    continue;
                }
            };
            let question = match reach_site(
                tool_name,
                &target,
                &request.reported_url,
                Some(&request.reported_host),
                browser,
                ctx,
            )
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
            // A yes only grants permission for the site. Keep the check
            // immediately before the request goes out too, since the
            // address can change while the question is open. A site that
            // would open unasked but for the person's list opens on their
            // yes wherever it leads.
            let only_listed = match target.host_str() {
                Some(host) => {
                    access.settings_open_site(host)
                        || (access.now().await)
                            .waits_only_as_listed(&Resource::site(&site_host(host)))
                }
                None => false,
            };
            if !only_listed
                && let Err(error) = crate::browser::check_destination(&target, tool_name).await
            {
                let call = RecordedCall::new(tool_name, ctx);
                refuse_site_unasked(
                    &question.subject,
                    Standing::CannotHave,
                    None,
                    &access,
                    &call,
                )
                .await;
                request.answer(Err(refusal_reason(error)));
                continue;
            }
            let Some(person) = ctx.questions() else {
                let call = RecordedCall::new(tool_name, ctx);
                let because = Some(RefusedBecause::NobodyToAsk);
                refuse_site_unasked(
                    &question.subject,
                    Standing::MustAsk,
                    because,
                    &access,
                    &call,
                )
                .await;
                request.answer(Err(QuestionError::Unavailable.to_string()));
                continue;
            };
            // The answer is awaited apart from this call: a question whose
            // timer ends the turn, and with it this call, still tells the
            // page that nobody answered, where a dropped request would read
            // as cancelled.
            let asked = ask_for_site(
                *question,
                person,
                Arc::clone(&access),
                RecordedCall::new(tool_name, ctx),
            );
            let answering = tokio::spawn(async move {
                match asked.await {
                    Ok(()) => request.answer(Ok(())),
                    Err(QuestionError::Expired | QuestionError::Gone) => request.unanswered(),
                    Err(waiting @ QuestionError::Waiting) => {
                        request.left_waiting(waiting.to_string());
                    }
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
        result = action(SiteDecisions::Ask { asker, fresh, policy, waiting }) => result,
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
    fn fixed_concurrency(&self) -> swage_tool::session_policy::CallConcurrency {
        swage_tool::session_policy::CallConcurrency::Serial
    }

    fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        "browser_snapshot"
    }

    fn cannot_work_here(&self) -> Option<String> {
        (!has_a_browser(&self.browser)).then(|| crate::browser::NONE_FOUND.to_owned())
    }

    fn description(&self) -> &str {
        "Return a new snapshot of the page this session's browser is on, without acting on \
         it: the text outline `browser_navigate` describes, with new refs. It shows what a \
         page has become when it changed by itself, as when content arrives late. While the \
         website has a message box open, it returns the box and its refs in place of the \
         page. It fails until `browser_navigate` has opened a page in this session."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, _params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let browser = bound_browser(&self.browser)?.for_call(ctx.session_id(), ctx.turn_id());
        let mut record = BrowserAudit::new(self.name(), None, ctx);
        let observation = with_site_decisions(&browser, self.name(), ctx, false, async |sites| {
            browser
                .snapshot_with_sites(sites, &mut record.receipt)
                .await
        })
        .await
        .map_err(|error| record.fail(error))?;
        finish_read_call(record, ctx, &browser, observation).await
    }
}

struct BrowserActTool {
    browser: Option<Arc<BrowserTurn>>,
}

#[async_trait]
impl Tool for BrowserActTool {
    fn concurrency(&self, _params: &Value) -> swage_tool::session_policy::CallConcurrency {
        swage_tool::session_policy::CallConcurrency::Serial
    }

    fn name(&self) -> &str {
        act_definition::NAME
    }

    fn cannot_work_here(&self) -> Option<String> {
        (!has_a_browser(&self.browser)).then(|| crate::browser::NONE_FOUND.to_owned())
    }

    fn description(&self) -> &str {
        act_definition::DESCRIPTION
    }

    fn parameters(&self) -> Value {
        act_definition::parameters()
    }

    fn ignored_arguments(&self) -> &[swage_tool::normalisation::IgnoredArguments] {
        act_definition::IGNORED
    }

    fn approval_action_argument(&self) -> Option<&str> {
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

    async fn secret_destination(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<SecretDestination, ToolError> {
        let field = string_param(params, "ref", self.name())?;
        bound_browser(&self.browser)?
            .for_call(ctx.session_id(), ctx.turn_id())
            .field_destination(self.name(), field)
            .await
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
        let mut record = BrowserAudit::new(self.name(), Some(action), ctx);
        let (mut observation, audit) = with_site_decisions(
            &browser,
            self.name(),
            ctx,
            false,
            async |sites| match action {
                "click" => {
                    let reference = string_param(&params, "ref", self.name())?;
                    browser
                        .click_with_sites(reference, sites, &mut record.receipt)
                        .await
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
                    let typed = match ctx
                        .as_any()
                        .downcast_ref::<GatewayToolContext>()
                        .and_then(|gateway| gateway.resolved_secret(text))
                    {
                        Some(secret) => TypedText::Secret {
                            value: text,
                            site: &secret.site,
                        },
                        None => TypedText::Plain(text),
                    };
                    browser
                        .type_text_with_sites(
                            reference,
                            typed,
                            replace,
                            submit,
                            sites,
                            &mut record.receipt,
                        )
                        .await
                }
                "select" => {
                    let reference = string_param(&params, "ref", self.name())?;
                    let option = string_param(&params, "option", self.name())?;
                    browser
                        .select_with_sites(reference, option, sites, &mut record.receipt)
                        .await
                }
                "scroll" => {
                    let direction = params.get("direction").and_then(Value::as_str);
                    browser
                        .scroll_with_sites(direction, reference, sites, &mut record.receipt)
                        .await
                }
                _ => Err(ToolError::InvalidParameters {
                    name: self.name().into(),
                    message: "action must be click, type, select or scroll".into(),
                }),
            },
        )
        .await
        .map_err(|error| record.fail(error))?;
        let full_snapshot = write_full_snapshot(ctx, &browser, &observation)
            .await
            .map_err(|error| record.fail(error.after_execution()))?;
        let screenshot = write_screenshot(ctx, &browser, audit.screenshot)
            .await
            .map_err(|error| record.fail(error.after_execution()))?;
        // The arguments name the target by a reference only the snapshot
        // it came from resolves; the result names it.
        if let Some(acted_on) = record.acted_on() {
            observation.output = format!("{acted_on}\n{}", observation.output);
        }
        finish_audit(record, full_snapshot, screenshot)
            .await
            .map(|(full_snapshot, screenshot)| {
                protect_observation(&browser, &mut observation);
                observation_json(
                    observation,
                    full_snapshot,
                    screenshot,
                    BrowserActionKind::Action,
                )
            })
            .map_err(ToolError::after_execution)
    }
}

/// Asks the person to use the page themselves, waits until they hand it back,
/// and returns what it then shows.
struct BrowserHandOverTool {
    browser: Option<Arc<BrowserTurn>>,
}

#[async_trait]
impl Tool for BrowserHandOverTool {
    fn fixed_concurrency(&self) -> swage_tool::session_policy::CallConcurrency {
        swage_tool::session_policy::CallConcurrency::Serial
    }

    /// The agent reads the page. What is done on it is done by the person.
    fn fixed_effect(&self) -> CallEffect {
        CallEffect::Observe
    }

    fn name(&self) -> &str {
        hand_over_definition::NAME
    }

    fn cannot_work_here(&self) -> Option<String> {
        (!has_a_browser(&self.browser)).then(|| crate::browser::NONE_FOUND.to_owned())
    }

    fn description(&self) -> &str {
        hand_over_definition::DESCRIPTION
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        &[hand_over_definition::ABOUT_LOGIN]
    }

    fn parameters(&self) -> Value {
        hand_over_definition::parameters()
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let refused = |message: &str| {
            ToolError::ExecutionFailed {
                name: self.name().into(),
                message: message.into(),
            }
            .before_execution()
        };
        let reason = string_param(&params, "reason", self.name())?.trim();
        if reason.is_empty() {
            return Err(ToolError::InvalidParameters {
                name: self.name().into(),
                message: "reason must be a non-empty string".into(),
            });
        }
        let browser = bound_browser(&self.browser)?.for_call(ctx.session_id(), ctx.turn_id());
        let attended = ctx
            .as_any()
            .downcast_ref::<GatewayToolContext>()
            .and_then(GatewayToolContext::call_policy)
            .is_some_and(|policy| policy.attendance == TurnAttendance::Attended);
        let (person, session_id) = ctx
            .questions()
            .filter(|_| attended)
            .zip(uuid::Uuid::parse_str(ctx.session_id()).ok())
            .ok_or_else(|| refused(hand_over_definition::NOBODY_THERE))?;
        // Kept while the question waits, so that the page is still there to
        // be shown however long the person takes to come to it.
        let page = browser.page_for_person(self.name()).await?;
        let warning = if page.unknown_message_site {
            "Swage could not identify the site that opened the message box on this page.\n\n"
        } else {
            ""
        };
        // Whatever the session may do unasked, this is asked: nobody but the
        // person can do it.
        let question = ToolQuestion {
            subject: QuestionSubject::SignIn {
                site: page.site.clone(),
                session_id,
            },
            tool_name: self.name().into(),
            arguments: json!({ "reason": reason }),
            prompt: format!(
                "The agent asks you to do something yourself in its browser, on {}: {reason}\n\n{warning}{}",
                page.site,
                hand_over_definition::BEFORE_HANDING_BACK
            ),
            context: swage_storage::model::with_tool_call_id(
                Some(json!({"browser_page_id": page.id})),
                ctx.call_id(),
            ),
            timeout_secs: None,
            timeout_policy: None,
            hook_name: None,
            under_way: Some(page.with_person.clone()),
            gone: Some(page.gone()),
        };
        person.ask(question).await.map_err(|error| {
            refused(match error {
                QuestionError::Rejected => hand_over_definition::NOT_DONE,
                QuestionError::Expired | QuestionError::Waiting => hand_over_definition::UNANSWERED,
                QuestionError::Gone => hand_over_definition::PAGE_GONE,
                QuestionError::Unavailable | QuestionError::UnsupportedSubject => {
                    hand_over_definition::NOBODY_THERE
                }
            })
        })?;
        drop(page);
        if let Some(host) = browser.site_handed_back().await {
            have_site_handed_back(&browser, &host, self.name(), ctx).await?;
        }
        let mut record = BrowserAudit::new(self.name(), None, ctx);
        let observation = with_site_decisions(&browser, self.name(), ctx, false, async |sites| {
            browser
                .snapshot_with_sites(sites, &mut record.receipt)
                .await
        })
        .await
        .map_err(|error| {
            record.fail(
                ToolError::ExecutionFailed {
                    name: self.name().into(),
                    message: format!(
                        "The person finished the step, but the page could not be read. {error}"
                    ),
                }
                .after_execution(),
            )
        })?;
        finish_read_call(record, ctx, &browser, observation).await
    }
}

async fn finish_read_call(
    mut record: BrowserAudit,
    ctx: &dyn ToolContext,
    browser: &BrowserTurn,
    mut observation: BrowserObservation,
) -> Result<Value, ToolError> {
    let full_snapshot = write_full_snapshot(ctx, browser, &observation)
        .await
        .map_err(|error| record.fail(error))?;
    let (full_snapshot, _) = finish_audit(record, full_snapshot, None).await?;
    protect_observation(browser, &mut observation);
    Ok(observation_json(
        observation,
        full_snapshot,
        None,
        BrowserActionKind::Read,
    ))
}

fn protect_observation(browser: &BrowserTurn, observation: &mut BrowserObservation) {
    let current = browser.registered_values();
    if new_secret_values(&observation.registered_values, &current) {
        // The outline may have trimmed or truncated a value before it was
        // known to be secret. Only a new observation can safely render it.
        observation.output = REDACTED_SECRET.to_owned();
        mask_record_text(&mut observation.url, &current);
        mask_record_text(&mut observation.title, &current);
    }
}

struct BrowserArtifact {
    path: String,
    pending: PendingToolOutput,
}

async fn write_full_snapshot(
    ctx: &dyn ToolContext,
    browser: &BrowserTurn,
    observation: &BrowserObservation,
) -> Result<Option<BrowserArtifact>, ToolError> {
    let Some(full) = &observation.full_snapshot else {
        return Ok(None);
    };
    write_browser_artifact(
        ctx,
        browser,
        Arc::clone(&observation.registered_values),
        BrowserArtifactContents::Snapshot(full.clone()),
    )
    .await
}

async fn write_screenshot(
    ctx: &dyn ToolContext,
    browser: &BrowserTurn,
    capture: Option<CapturedScreenshot>,
) -> Result<Option<BrowserArtifact>, ToolError> {
    let Some(CapturedScreenshot {
        bytes,
        registered_values,
    }) = capture
    else {
        return Ok(None);
    };
    write_browser_artifact(
        ctx,
        browser,
        registered_values,
        BrowserArtifactContents::Screenshot(bytes),
    )
    .await
}

enum BrowserArtifactContents {
    Snapshot(String),
    Screenshot(Vec<u8>),
}

async fn write_browser_artifact(
    ctx: &dyn ToolContext,
    browser: &BrowserTurn,
    checked: Arc<Vec<String>>,
    contents: BrowserArtifactContents,
) -> Result<Option<BrowserArtifact>, ToolError> {
    let (filename, kind) = match &contents {
        BrowserArtifactContents::Snapshot(_) => ("snapshot.txt", "snapshot"),
        BrowserArtifactContents::Screenshot(_) => ("screenshot.jpg", "screenshot"),
    };
    let path = tool_output_artifact_path(ctx, filename);
    let (file, pending) = create_pending_tool_output_artifact(ctx, &path.absolute)
        .await
        .map_err(|error| artifact_error(kind, error))?;
    let mut file = file.into_std().await;
    let registered = browser.registered_secrets().clone();
    tokio::task::spawn_blocking(move || {
        registered.with_current(move |current| {
            if new_secret_values(&checked, current) {
                // The earlier page read might already have shortened a new
                // secret, or captured it in pixels. A fresh read is needed.
                return Ok(None);
            }
            let bytes = match contents {
                BrowserArtifactContents::Snapshot(mut text) => {
                    mask_record_text(&mut text, current);
                    text.into_bytes()
                }
                BrowserArtifactContents::Screenshot(bytes) => bytes,
            };
            file.write_all(&bytes)
                .map_err(|error| artifact_error(kind, error))?;
            Ok(Some(BrowserArtifact {
                path: path.reported,
                pending,
            }))
        })
    })
    .await
    .map_err(|error| artifact_error(kind, std::io::Error::other(error)))?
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use swage_protocol::client::permission::PermissionPreset;
    use swage_protocol::client::question::{
        AnswerScope, QuestionPlace, QuestionSubject, RememberedAnswer,
    };
    use swage_storage::store::ApprovalStore;
    use swage_storage::{
        AuditStore, SecretStore, SessionStore, SqliteStorage, Storage, TopicStore,
    };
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
            registered_values: Default::default(),
            message_box: None,
            pictures_withheld: false,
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
    fn browser_reads_keep_page_order_even_before_their_arguments_arrive() {
        let dispatcher = swage_tool::dispatch::ToolDispatcher::allow_all(browser_tools(None));
        for (name, arguments) in [
            ("browser_navigate", json!({"url":"https://example.org/"})),
            ("browser_snapshot", json!({})),
            ("browser_act", json!({"action":"scroll","direction":"down"})),
            ("browser_hand_over", json!({"reason":"Sign in"})),
        ] {
            let tool = dispatcher.registry().get(name).unwrap();
            assert_eq!(tool.effect(&arguments), CallEffect::Observe, "{name}");
            assert!(!dispatcher.always_concurrent(name), "{name}");
            let call = swage_core::ToolCall {
                call_id: "page".into(),
                name: name.into(),
                arguments,
            };
            assert!(dispatcher.call_concurrency(&call).is_serial(), "{name}");
        }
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
            [
                "browser_act",
                "browser_hand_over",
                "browser_navigate",
                "browser_snapshot"
            ]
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
            ..Default::default()
        };
        let next_session = QuestionPlace {
            session_id: uuid::Uuid::new_v4(),
            topic_id: place.topic_id,
            ..Default::default()
        };
        let next_topic = QuestionPlace {
            session_id: uuid::Uuid::new_v4(),
            topic_id: Some(uuid::Uuid::new_v4()),
            ..Default::default()
        };
        let policy = SessionPolicy {
            preset: PermissionPreset::Workspace,
            ask_before_changes: false,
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
                                .check_call(&grants, &tool, &args, explicitly_reviewed, |asked| {
                                    answer.covers(
                                        asked,
                                        at,
                                        swage_protocol::client::question::AskingWork::Unread,
                                    )
                                })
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
        root: tempfile::TempDir,
    }

    async fn fixture() -> Fixture {
        fixture_with(&["configured.example"], &[]).await
    }

    /// The settings open the sites of `allow_hosts`, and `listed` waits for
    /// the person's yes besides what does as shipped.
    async fn fixture_with(allow_hosts: &[&str], listed: &[&str]) -> Fixture {
        fixture_reaching(allow_hosts, &[], listed).await
    }

    /// As [`fixture_with`], where commands reach `egress_hosts`.
    async fn fixture_reaching(
        allow_hosts: &[&str],
        egress_hosts: &[&str],
        listed: &[&str],
    ) -> Fixture {
        let allow_hosts: Vec<String> = allow_hosts.iter().map(|&host| host.into()).collect();
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.browser.allow_hosts = allow_hosts.clone();
        config.sandbox.egress_hosts = egress_hosts.iter().map(|&host| host.into()).collect();
        config
            .waits_for_yes
            .0
            .extend(listed.iter().map(|name| name.parse().unwrap()));
        let state = crate::state::AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![]))
                as Arc<dyn swage_provider::LlmProvider>,
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let host = state.browser_runtime.host().await.unwrap();
        let browser = BrowserTurn::new(
            host,
            session.id.to_string(),
            &swage_config::BrowserToolConfig {
                allow_hosts,
                ..Default::default()
            },
        );
        Fixture {
            state,
            storage,
            session_id: session.id,
            tool: BrowserNavigateTool::new(Some(Arc::new(browser))),
            root,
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
            let mut context = GatewayToolContext::new(
                &base,
                ws_tx,
                Arc::clone(&self.storage) as Arc<dyn Storage>,
            )
            .with_app_state(Some(self.state.clone()))
            .with_questions(Some(person))
            .with_call_policy(Some(TurnCallPolicy {
                session: SessionPolicy {
                    preset,
                    ask_before_changes: false,
                    sandbox_enabled: true,
                    skip_questions: false,
                    allow_unanswered_unattended: false,
                },
                attendance,
                sandboxed: true,
            }));
            context.access = Some(Arc::new(TurnAccess::for_tests(
                &self.state,
                self.session_id,
                preset,
            )));
            context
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

    /// Nobody is asked to use a page where there is none, or where nobody is
    /// there to use it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_person_is_asked_to_use_a_page_only_where_there_is_one_and_they_are_there() {
        let fixture = fixture().await;
        let tool = BrowserHandOverTool {
            browser: fixture.tool.browser.clone(),
        };
        for (attendance, refusal) in [
            (TurnAttendance::Attended, hand_over_definition::NO_PAGE),
            (
                TurnAttendance::Unattended,
                hand_over_definition::NOBODY_THERE,
            ),
        ] {
            let person = Arc::new(Person {
                answer: Ok(AnswerScope::Once),
                asked: Mutex::new(Vec::new()),
            });
            let ctx = fixture.call_context(
                Arc::clone(&person) as Arc<dyn AskQuestion>,
                PermissionPreset::Unrestricted,
                attendance,
            );
            let error = tool
                .execute(json!({"reason": "Sign in"}), &ctx)
                .await
                .unwrap_err();
            let ToolError::BeforeExecution { source } = error else {
                panic!("{attendance:?}: {error}");
            };
            assert!(
                matches!(*source, ToolError::ExecutionFailed { ref message, .. } if message == refusal),
                "{attendance:?}: {source}"
            );
            assert!(person.asked.lock().unwrap().is_empty(), "{attendance:?}");
        }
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
            crate::browser::SiteRequest::for_tests("https://1.1.1.1/today", "1.1.1.1");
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

    /// A site on the person's own network that would open unasked, and that
    /// the person lists to wait for their yes, opens on that yes. One the run
    /// could not open anyway stays shut, and nobody is asked.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listed_site_on_a_private_address_is_asked_about_where_it_would_have_opened() {
        const HERE: &[&str] = &["127.0.0.1"];
        const NONE: &[&str] = &[];
        for (allowed, commands, preset, asks) in [
            (HERE, NONE, PermissionPreset::Workspace, true),
            (HERE, NONE, PermissionPreset::UnrestrictedButAsks, true),
            // A site named in full for commands opens in the browser too.
            (NONE, HERE, PermissionPreset::Workspace, true),
            (NONE, NONE, PermissionPreset::UnrestrictedButAsks, true),
            (NONE, NONE, PermissionPreset::TakesWhatItNeeds, true),
            (NONE, NONE, PermissionPreset::Workspace, false),
        ] {
            let fixture = fixture_reaching(allowed, commands, &["site:127.0.0.1"]).await;
            let person = Arc::new(Person {
                answer: Ok(AnswerScope::Once),
                asked: Mutex::new(Vec::new()),
            });
            let ctx = fixture.call_context(
                Arc::clone(&person) as Arc<dyn AskQuestion>,
                preset,
                TurnAttendance::Attended,
            );
            let browser = fixture.tool.browser.as_deref().unwrap();
            let (request, answered) =
                crate::browser::SiteRequest::for_tests("http://127.0.0.1/today", "127.0.0.1");
            let answer =
                with_site_decisions(browser, "browser_navigate", &ctx, false, async |sites| {
                    let SiteDecisions::Ask { asker, .. } = sites else {
                        panic!("a turn's call asks about sites");
                    };
                    asker.send(request).unwrap();
                    Ok(answered.await.expect("the held request is answered"))
                })
                .await
                .unwrap();
            assert_eq!(
                answer == crate::browser::SiteAnswer::Go,
                asks,
                "{preset:?}, allowed {allowed:?}: {answer:?}"
            );
            let expected = if asks {
                vec![site("127.0.0.1")]
            } else {
                vec![]
            };
            assert_eq!(*person.asked.lock().unwrap(), expected);
            // Activity says that the person was asked only where they were.
            let decided: Vec<_> = fixture
                .storage
                .list_audit_events()
                .await
                .unwrap()
                .into_iter()
                .rev()
                .filter(|event| event.event_kind == "resource_decided")
                .map(|event| event.metadata["decision"].as_str().unwrap().to_owned())
                .collect();
            let said: &[&str] = if asks {
                &["asked", "allowed"]
            } else {
                &["refused"]
            };
            assert_eq!(decided, said, "{preset:?}, allowed {allowed:?}");
        }
    }

    /// Commands may be given every name beneath one. The browser, with what
    /// the person signed in to, asks about each.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pattern_of_sites_for_commands_opens_none_in_the_browser() {
        let fixture = fixture_reaching(&[], &["*.example.org", "news.example"], &[]).await;
        for (url, asks) in [
            ("https://mail.example.org/", true),
            ("https://news.example/", false),
        ] {
            let (_, asked) = fixture
                .decide(
                    url,
                    PermissionPreset::Workspace,
                    TurnAttendance::Attended,
                    Err(()),
                )
                .await;
            assert_eq!(!asked.is_empty(), asks, "{url}");
        }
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
            ..Default::default()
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

    /// Handing the agent a page allows the conversation the site it is on, for
    /// the person's own work there, whatever the preset. Work another agent
    /// sent there is asked about it, unless the page was handed to that work.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_site_handed_back_opens_unasked_for_the_work_it_was_handed_to() {
        let fixture = fixture().await;
        let browser = fixture.tool.browser.as_deref().unwrap();
        let strict = PermissionPreset::Workspace;
        let page = fixture.session_id.to_string();
        let pages = fixture.state.browser_runtime.host().await.unwrap();
        // The second is on the person's own network.
        let handed_back = ["example.org", "192.168.1.1"];
        pages.give_site("elsewhere", handed_back[0].into());
        let ask = |host: &'static str, limits: crate::turn::Limits| {
            let person = Arc::new(Person {
                answer: Err(()),
                asked: Mutex::new(Vec::new()),
            });
            let mut ctx = fixture.call_context(
                Arc::clone(&person) as Arc<dyn AskQuestion>,
                strict,
                TurnAttendance::Attended,
            );
            ctx.access = Some(Arc::new(
                TurnAccess::for_tests(&fixture.state, fixture.session_id, strict).under(limits),
            ));
            (ctx, person, format!("https://{host}/a"), host)
        };
        let opens = async |(ctx, person, url, host): &(
            GatewayToolContext,
            Arc<Person>,
            String,
            &'static str,
        )| {
            let result = decide_site(browser, "browser_navigate", url, ctx).await;
            let asked = std::mem::take(&mut *person.asked.lock().unwrap());
            assert_eq!(
                asked,
                if result.is_ok() {
                    vec![]
                } else {
                    vec![site(host)]
                }
            );
            result.is_ok()
        };
        let sender = || {
            crate::turn::Limits::of(swage_tool::run_access::RunAccess {
                preset: PermissionPreset::Workspace,
                ..Default::default()
            })
        };
        for host in handed_back {
            let own = ask(host, crate::turn::Limits::NONE);
            assert!(!opens(&own).await, "only another conversation has {host}");
            pages.give_site(&page, host.into());
            assert!(opens(&own).await, "{host} is the conversation's");

            let sent = ask(host, sender());
            assert!(!opens(&sent).await, "{host} is not the sender's");
            have_site_handed_back(browser, host, "browser_hand_over", &sent.0)
                .await
                .unwrap();
            assert!(opens(&sent).await, "{host} was handed to this work");
            let handed = sent.0.access.as_ref().unwrap().hand_on().await;
            let stored = handed.stored_for_later();
            let later = crate::turn::Limits::from_stored(stored.as_ref()).unwrap();
            assert!(
                !opens(&ask(host, later)).await,
                "{host} was not given to later runs"
            );
            assert!(!opens(&ask(host, sender())).await, "and to no other");

            pages.forget_site(host, Some(&page));
            assert!(!opens(&own).await, "{host} was forgotten");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_secret_host_is_shown_only_to_site_policy() {
        let fixture = fixture().await;
        let place = QuestionPlace {
            session_id: fixture.session_id,
            topic_id: None,
            ..Default::default()
        };
        fixture
            .storage
            .remember_answer(
                RememberedAnswer::given(site("private-kept.example"), AnswerScope::Session, &place)
                    .unwrap(),
                None,
            )
            .await
            .unwrap();
        fixture
            .storage
            .registered_secret_values()
            .replace(vec!["private".into()]);
        let attended = TurnAttendance::Attended;
        let workspace = PermissionPreset::Workspace;

        for (url, preset) in [
            ("https://private-kept.example/", workspace),
            (
                "https://private-new.example/",
                PermissionPreset::Unrestricted,
            ),
        ] {
            let (result, asked) = fixture.decide(url, preset, attended, Err(())).await;
            assert!(result.is_ok() && asked.is_empty(), "{result:?}, {asked:?}");
        }

        let (result, asked) = fixture
            .decide(
                "https://private-new.example/",
                workspace,
                attended,
                Ok(AnswerScope::Once),
            )
            .await;
        assert!(asked.is_empty());
        let error = result.unwrap_err().to_string();
        assert!(error.contains("cannot be shown for approval"), "{error}");
        assert!(!error.contains("private-new"), "{error}");

        let records = fixture
            .storage
            .list_audit_events_by_session(fixture.session_id)
            .await
            .unwrap();
        let event = records
            .iter()
            .find(|event| event.event_kind == "resource_decided")
            .unwrap();
        let recorded = serde_json::to_string(&event.metadata).unwrap();
        assert!(recorded.contains(REDACTED_SECRET), "{recorded}");
        assert!(!recorded.contains("private"), "{recorded}");
        assert!(!event.summary.contains("private"), "{}", event.summary);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_snapshot_file_is_checked_against_the_current_registered_values() {
        let fixture = fixture().await;
        let browser = fixture.tool.browser.as_deref().unwrap();
        let mut ctx = MockToolContext::new("agent", fixture.session_id.to_string());
        ctx.working_directory = fixture.root.path().to_owned();
        ctx.call_id = Some("save-snapshot".into());
        let registered = fixture.storage.registered_secret_values();
        registered.replace(vec!["fixture password".into()]);
        let mut observation = BrowserObservation {
            output: String::new(),
            url: "https://example.test/".into(),
            title: "Example".into(),
            snapshot_seq: 1,
            full_snapshot: Some("page shows fixture+password".into()),
            refs: Default::default(),
            registered_values: browser.registered_values(),
            message_box: None,
            pictures_withheld: false,
        };
        let absolute = tool_output_artifact_path(&ctx, "snapshot.txt").absolute;
        let artifact = write_full_snapshot(&ctx, browser, &observation)
            .await
            .unwrap()
            .unwrap();
        let saved = tokio::fs::read_to_string(&absolute).await.unwrap();
        assert_eq!(saved, REDACTED_SECRET);
        drop(artifact);
        assert!(!absolute.exists(), "an unpublished file was left behind");

        // A registration after rendering can match a value already shortened
        // by the renderer, so the old snapshot cannot safely be published.
        observation.full_snapshot = Some("page shows rotated-secret".into());
        registered.replace(vec!["rotated-secret ".into()]);
        assert!(
            write_full_snapshot(&ctx, browser, &observation)
                .await
                .unwrap()
                .is_none()
        );
        assert!(!absolute.exists(), "an obsolete snapshot was written");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_new_site_follows_the_preset() {
        let fixture = fixture().await;
        let (result, asked) = fixture
            .decide(
                "https://news.example/",
                PermissionPreset::Workspace,
                TurnAttendance::Unattended,
                Err(()),
            )
            .await;
        assert!(
            result.is_err() && asked.len() == 1,
            "with nobody there the question is still the person's"
        );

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
            .filter(|event| event.metadata["decision"] == "had")
            .collect::<Vec<_>>();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].metadata["resource"], "site:news.example");
    }
}
